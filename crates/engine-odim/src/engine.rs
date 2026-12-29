//! `MapEngine` impl backed by an ODIM_H5 composite catalog.
//!
//! At construction time, [`OdimEngine::new`] scans the configured
//! source — a local directory or an S3/HTTP object-store prefix — for
//! ODIM files matching the `filename_template` pattern and pre-loads
//! the most recent one so `raster_info()` can answer with non-empty
//! `spatial_extent` and `times`. After that, every `get_raster_tile`
//! call:
//!
//! 1. Picks the catalog entry matching the requested time (or the
//!    most recent if `time` is `None`).
//! 2. Loads the composite from a process-global path-keyed LRU cache
//!    (decoded once per file and shared across collections and concurrent
//!    requests; subsequent same-file reads avoid disk + HDF5 reparse).
//! 3. Walks the output grid pixel-by-pixel, projecting the WGS84
//!    or Web-Mercator output coords into the composite's native
//!    CRS, and samples via nearest-neighbour.
//!
//! Scope is still narrowed from the format's full capabilities:
//! - Single-dataset COMP composites (no PVOL polar volumes yet)
//! - Single-parameter (one composite quantity per collection)
//! - STAC sources land in a later phase
//!
//! A background `poll_loop` re-scans the source every
//! `poll_interval_secs` and atomically swaps the catalog
//! (`ArcSwap<CompositeCatalog>`: the entries and the `RasterInfo` built
//! from them) when the file set changes, so new ODIM files appear in the
//! temporal extent without needing an admin reload.
//!
//! See [[project_odim_engine_plan]] for the full multi-phase plan.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_core::error::DataServerError;
use ds_core::geo::Crs;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile};
use ds_core::model::{ParameterDescription, ParameterDescriptions};
use ds_core::native_grid::NativeGrid;
use ds_core::resample::ProjectionGrid;
use ds_poll::{FirstTick, Shutdown};

use ds_storage::bytes::Bytes;
use ds_storage::discovery::{
    expand_prefix_for_range, expand_prefix_pattern, validate_prefix_pattern, FilenameMatcher,
    Schedule, Settling, TemplateProber, TemplateSpec, TimeWindow, MAX_TEMPLATE_SLOTS,
};

use crate::catalog::{scan_local_directory, scan_remote, CatalogEntry, CatalogError, Location};
use crate::edr::FrameAdmission;
use crate::reader::{read_composite, OdimComposite};

/// Days of date-partitioned prefixes to scan when an S3 source has no
/// `time_window`. Two days covers the just-after-midnight case where
/// the recent tail still straddles yesterday's partition.
const DEFAULT_SCAN_DAYS: u32 = 2;

/// Default decoded-composite cache size (MB) when `MC_ODIM_COMPOSITE_CACHE_MB`
/// is unset. A decoded `OdimComposite` is essentially its raw pixel array:
/// national COMP grids are a few MB, but the OPERA pan-European composite is a
/// 67 MB array (4400×3800 stored as `f32` — #464 halved it from the on-disk
/// `f64`'s 134 MB) whose HDF5 decode is ~111 ms (measured). 2048 MB holds
/// ≈30 OPERA-class grids resident — a full 13-frame ("latest hour" at 5-min
/// cadence) concurrent full-viewport WMS animation working set is ≈0.87 GB,
/// so it fits with headroom for a second OPERA-class collection animating at
/// the same time. Each of the N distinct-time render tasks fires ~40
/// [`OdimEngine::load_composite`] calls through the meta-tile loop; a
/// single-slot cache ping-pongs across those N tasks and re-decodes the same
/// file many times (#212), and an undersized LRU still pays eviction
/// re-decodes mid-burst (~10 observed for 13 frames at the old 1024 MB f64
/// sizing — the 2026-07 audit finding behind #464). `0` disables the cache,
/// so every load decodes (same convention as the PVOL pixel / voxel-grid
/// caches in `volume_engine.rs`).
const DEFAULT_COMPOSITE_CACHE_MB: u64 = 2048;

/// Byte-weights each cached composite by its decoded pixel array (plus the
/// key string and `Arc`/control overhead). Mirrors the PVOL pixel / voxel-grid
/// weighters.
fn weigh_composite(key: &Arc<str>, val: &Arc<OdimComposite>) -> u64 {
    val.size_bytes() as u64 + key.len() as u64 + 64
}

/// Process-global byte-bounded LRU of decoded ODIM composites, shared across
/// every COMP collection. Keyed by the composite's location id
/// ([`Location::id`] — a globally-unique local path or S3 object key), which
/// fully determines the immutable decode, so the key carries no data-version
/// (same as the PVOL pixel / voxel-grid caches). Sized once from the
/// environment on first use; `0` disables retention, so every load decodes.
/// Item slots are estimated at one OPERA-class (67 MB, f32 — #464) grid each.
static COMPOSITE_CACHE: std::sync::LazyLock<
    ds_cache::ByteBoundedCache<Arc<str>, Arc<OdimComposite>>,
> = std::sync::LazyLock::new(|| {
    let (bytes, source) =
        ds_cache::plan::env_bytes("MC_ODIM_COMPOSITE_CACHE_MB", DEFAULT_COMPOSITE_CACHE_MB);
    ds_cache::ByteBoundedCache::new(bytes, 67 * 1024 * 1024, weigh_composite)
        .with_ghosts()
        .registered(
            "odim_composite_cache",
            ds_cache::plan::Scope::Engine("odim"),
            source,
        )
});

/// Hold [`COMPOSITE_CACHE`] for a test that reads back a composite it just
/// put in it, or that puts many in it at once (#1495). Only tests that take
/// the hold exclude each other: one that does not can still run beside
/// them. Once other entries fill the hot share, a fresh composite waits in
/// the small cold share, and an insert past the capacity, another test's
/// included, evicts it unread.
#[cfg(test)]
pub(crate) fn hold_composite_cache_for_test() -> std::sync::MutexGuard<'static, ()> {
    static HELD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Snapshot of the process-global composite cache for `/metrics`. Mirrors
/// `volume_engine::voxel_grid_cache_metrics`.
pub fn composite_cache_metrics() -> ds_cache::CacheMetrics {
    COMPOSITE_CACHE.metrics()
}

/// Resize the composite cache to `bytes` in place, keeping the composites
/// that fit (#1311). Its size comes from the environment, which cannot
/// change without a restart: nothing calls this on reload yet.
///
/// Returns the capacity applied: a shrink stops where the cache's shards
/// still hold 32 entries each, and a growth from 0 takes `quick_cache`'s
/// default hot share ([`ds_cache::ByteBoundedCache::set_capacity`]).
pub fn resize_composite_cache(bytes: u64) -> u64 {
    COMPOSITE_CACHE.set_capacity(bytes)
}

/// Where an [`OdimEngine`] reads ODIM files from.
#[derive(Clone)]
enum Source {
    /// A local filesystem directory, scanned with `read_dir`.
    /// `time_window`, when set, bounds which timesteps are retained
    /// (relative to now at each scan) — the local analogue of the remote
    /// arm's timestamp filter (#465).
    Local {
        data_dir: PathBuf,
        time_window: Option<TimeWindow>,
    },
    /// An S3 or HTTP(S) object store. `prefix_pattern` may carry
    /// strftime codes (e.g. `%Y/%m/%d/OPERA/COMP/`); it is expanded
    /// per UTC date on every scan so the listing stays current across
    /// day boundaries. `time_window`, when set, bounds both the dates
    /// expanded and the timestamps kept. `origin` is retained purely
    /// for diagnostics (the `store` already targets it) so log and
    /// error messages can name the store.
    Remote {
        store: ds_storage::DataStore,
        origin: RemoteOrigin,
        prefix_pattern: String,
        time_window: Option<TimeWindow>,
    },
    /// A non-listable HTTP(S) directory discovered by **template probe**
    /// (#287): instead of `list`, the shared
    /// [`ds_storage::discovery::TemplateProber`] builds candidate filenames
    /// from the strftime `filename_template` for timestamps walked back
    /// from now over `cadence_secs`, and HEADs them. For autoindex servers
    /// (DWD opendata) where `list` (WebDAV `PROPFIND`) returns nothing. The
    /// prober keeps what it found between polls; `base_url` is diagnostics
    /// only.
    TemplateHttp {
        store: ds_storage::DataStore,
        base_url: String,
        prober: Arc<Mutex<TemplateProber>>,
    },
}

/// Diagnostic descriptor for a [`Source::Remote`] store — names the
/// backend in logs and error messages. The `store` does the real work;
/// this only carries enough to identify *which* store an operator is
/// looking at.
#[derive(Clone)]
enum RemoteOrigin {
    /// An S3 bucket reached via `endpoint` + `bucket`.
    S3 { endpoint: String, bucket: String },
    /// A plain HTTP(S) directory reached via an `http(s)://` `data_path`.
    Http { base_url: String },
}

/// Optional per-file scaling overrides (`physical = raw * gain + offset`,
/// plus a nodata sentinel). Each takes precedence over the value read
/// from the composite. Grouped so the engine constructors don't carry
/// three loose `Option<f64>` arguments.
#[derive(Clone, Copy, Default)]
struct Overrides {
    gain: Option<f64>,
    offset: Option<f64>,
    nodata: Option<f64>,
}

/// Scan `source` for ODIM files, returning catalog entries sorted by
/// timestamp ascending. `held` is the catalog it replaces, whose entries
/// below a prefix that fails to list stay. Blocking — remote scans bridge
/// async object-store I/O internally (see [`ds_storage::DataStore`]).
fn scan_source(
    source: &Source,
    matcher: &FilenameMatcher,
    max_files: Option<usize>,
    held: &[CatalogEntry],
) -> Result<Vec<CatalogEntry>, EngineError> {
    match source {
        Source::Local {
            data_dir,
            time_window,
        } => {
            let time_filter = time_window.as_ref().map(|tw| tw.to_range(Utc::now()));
            Ok(scan_local_directory(
                data_dir,
                matcher,
                time_filter,
                max_files,
            )?)
        }
        Source::Remote {
            store,
            prefix_pattern,
            time_window,
            ..
        } => {
            let now = Utc::now();
            let (prefixes, time_filter) = match time_window {
                Some(tw) => {
                    let (start, end) = tw.to_range(now);
                    (
                        expand_prefix_for_range(prefix_pattern, start, end)?,
                        Some((start, end)),
                    )
                }
                None => (
                    expand_prefix_pattern(prefix_pattern, DEFAULT_SCAN_DAYS)?,
                    None,
                ),
            };
            Ok(scan_remote(
                store,
                &prefixes,
                matcher,
                time_filter,
                max_files,
                held,
            )?)
        }
        Source::TemplateHttp { store, prober, .. } => {
            let mut prober = prober.lock().unwrap_or_else(PoisonError::into_inner);
            prober.poll(store, Utc::now())?;
            Ok(template_catalog(store, &prober))
        }
    }
}

/// The catalog of a template-probe source: the files its prober published,
/// oldest first. Radar composites are one file per timestamp, without leads.
fn template_catalog(store: &ds_storage::DataStore, prober: &TemplateProber) -> Vec<CatalogEntry> {
    prober
        .files()
        .into_iter()
        .map(|file| CatalogEntry {
            time: file.time,
            location: Location::Remote {
                store: store.clone(),
                key: file.key,
            },
        })
        .collect()
}

/// The probe a `discovery = "template"` source runs (#287): one composite
/// per `cadence_secs` step back from now over `time_window`, at most
/// `max_files` steps and [`MAX_TEMPLATE_SLOTS`], each HEADed under
/// `base_prefix` until found. A file found is catalogued at once and never
/// HEADed again: radar composites are renamed into place complete and are
/// immutable once published, so only the newest step and still-missing
/// steps cost a HEAD on each poll. Objects over
/// [`crate::catalog::MAX_REMOTE_FILE_SIZE`] are skipped.
fn template_prober(
    collection_id: &str,
    base_prefix: String,
    template: String,
    cadence_secs: u64,
    time_window: Option<TimeWindow>,
    max_files: Option<usize>,
) -> Result<TemplateProber, EngineError> {
    let cadence = chrono::Duration::seconds(i64::try_from(cadence_secs).unwrap_or(i64::MAX));
    Ok(TemplateProber::new(TemplateSpec {
        time_window,
        max_slots: max_files,
        max_heads_per_poll: MAX_TEMPLATE_SLOTS,
        settling: Settling::OnSight,
        immutable: true,
        max_size: Some(crate::catalog::MAX_REMOTE_FILE_SIZE),
        ..TemplateSpec::new(
            base_prefix,
            template,
            Schedule::Cadence(cadence),
            collection_id,
        )
    })?)
}

/// Why [`fetch_bytes`] has no bytes for an ODIM file.
#[derive(Debug, thiserror::Error)]
enum FetchError {
    /// Gone since the scan listed it: a 404, or a local file that no
    /// longer exists. Unusable, as bytes that do not decode are; the next
    /// scan drops it from the catalog.
    #[error("ODIM file `{0}` is gone")]
    Gone(String),
    /// Grown past [`crate::catalog::MAX_REMOTE_FILE_SIZE`] since it was
    /// listed.
    #[error(
        "ODIM object `{key}` is {size} bytes — exceeds the {}-byte limit",
        crate::catalog::MAX_REMOTE_FILE_SIZE
    )]
    TooLarge { key: String, size: u64 },
    /// The read failed: the store's own error, the request deadline and an
    /// `Unavailable` store included, or a refusal the data is not at fault
    /// for (401/403, a local file the server may not read, #1046).
    #[error("failed to read ODIM file `{location}`: {source}")]
    Failed {
        location: String,
        source: DataServerError,
    },
}

impl FetchError {
    /// What a request answers for a composite read that found no bytes
    /// (#1496), as root CLAUDE.md has a `MapEngine` answer a failed read:
    /// the deadline stays `DeadlineExceeded`; a store that kept answering
    /// 429, 502, 503 or 504 through its retries stays `Unavailable` (503
    /// with `Retry-After: 10`, #1355), naming the file; any other failed
    /// read is `ResourceExhausted` (503), its detail logged at WARN here.
    /// A file gone or grown too large is [`LoadError::Withdrawn`], which
    /// each caller answers its own way.
    fn into_load_error(self, collection_id: &str) -> LoadError {
        LoadError::Request(match self {
            FetchError::Failed {
                source: DataServerError::DeadlineExceeded,
                ..
            } => DataServerError::DeadlineExceeded,
            FetchError::Failed {
                location,
                source: source @ DataServerError::Unavailable(_),
            } => source.with_storage_context(format!("[{collection_id}] ODIM file `{location}`")),
            FetchError::Failed { location, source } => {
                tracing::warn!("[{collection_id}] failed to read ODIM file `{location}`: {source}");
                DataServerError::ResourceExhausted
            }
            withdrawn => return LoadError::Withdrawn(format!("[{collection_id}] {withdrawn}")),
        })
    }
}

/// Why [`OdimEngine::load`] has no composite.
#[derive(Debug)]
pub(crate) enum LoadError {
    /// The file the catalog names is gone since the scan, or grown past
    /// [`crate::catalog::MAX_REMOTE_FILE_SIZE`] since it was listed: no
    /// fault of the request, and the next scan drops the entry, after which
    /// the same time draws its nearest file. Told apart by type, never by
    /// error text. Carries the detail.
    Withdrawn(String),
    /// Anything else: the deadline, a failed read, bytes that do not decode.
    Request(DataServerError),
}

impl LoadError {
    /// An EDR query's answer: a withdrawn file is an `Engine` error, which
    /// the query answers as a null timestep, as GeoTIFF's EDR answers a gone
    /// object, and as a file whose bytes do not decode.
    pub(crate) fn for_query(self) -> DataServerError {
        match self {
            LoadError::Withdrawn(detail) => DataServerError::Engine(detail),
            LoadError::Request(e) => e,
        }
    }

    /// A map's answer: a withdrawn file is `ResourceExhausted` (503 with
    /// `Retry-After`), its detail logged at WARN here, as GeoTIFF answers an
    /// object it cannot read and as a failed read above (#1506). Never the
    /// WMS error tile or Maps' and Tiles' opaque 500, which name a server
    /// fault, nor an `Ok` tile of nodata, which the no-TTL rendered caches
    /// would keep after the next scan dropped the entry (root CLAUDE.md,
    /// adding a new engine, #993).
    fn for_map(self) -> DataServerError {
        match self {
            LoadError::Withdrawn(detail) => {
                tracing::warn!("{detail}; a map of it is a 503 until the next scan drops it");
                DataServerError::ResourceExhausted
            }
            LoadError::Request(e) => e,
        }
    }
}

impl From<FetchError> for EngineError {
    /// The seed composite's read at construction, with its detail.
    fn from(err: FetchError) -> Self {
        match err {
            FetchError::Failed { location, source } => EngineError::Storage(
                source.with_storage_context(format!("failed to read ODIM file `{location}`")),
            ),
            unusable => EngineError::Storage(DataServerError::Engine(unusable.to_string())),
        }
    }
}

/// A refusal of a read that no retry changes: a missing object is gone,
/// and one these credentials may not read is a failed read, never the
/// data's fault (#1046).
fn refused(key: &str, refusal: ds_storage::RangeRefusal) -> FetchError {
    match refusal {
        ds_storage::RangeRefusal::NotFound => FetchError::Gone(key.to_owned()),
        refusal => FetchError::Failed {
            location: key.to_owned(),
            source: DataServerError::Storage(format!("the store refused the read: {refusal}")),
        },
    }
}

/// Fetch the raw bytes of one ODIM file from its catalog location.
///
/// Remote fetches re-check the object size against
/// [`crate::catalog::MAX_REMOTE_FILE_SIZE`] via `head` before `get`.
/// `scan_remote` already filters by size at list time, but an object
/// can grow between listing and fetching — the `head` closes that gap
/// so a runaway object can't be pulled unbounded into memory.
///
/// A file gone since the scan is told apart from a failed read by type
/// (a local `NotFound`, a store's 404 refusal), never by error text.
fn fetch_bytes(location: &Location) -> Result<Bytes, FetchError> {
    if let Location::Remote { .. } = location {
        file_size(location)?;
    }
    read_bytes(location)
}

/// The size of the ODIM file at `location`: a remote object's `head`,
/// refused past [`crate::catalog::MAX_REMOTE_FILE_SIZE`], or a local
/// file's metadata. Gone or failed as [`fetch_bytes`] is.
fn file_size(location: &Location) -> Result<u64, FetchError> {
    use ds_storage::ReadAnswer;
    match location {
        Location::Local(path) => std::fs::metadata(path)
            .map(|meta| meta.len())
            .map_err(|e| local_read_error(path, e)),
        Location::Remote { store, key } => {
            let object = ds_storage::object_store::path::Path::from(key.as_str());
            let failed = |source| FetchError::Failed {
                location: key.clone(),
                source,
            };
            let meta = match store.head_or_refusal(&object).map_err(failed)? {
                ReadAnswer::Read(meta) => meta,
                ReadAnswer::Refused(refusal) => return Err(refused(key, refusal)),
            };
            if meta.size > crate::catalog::MAX_REMOTE_FILE_SIZE {
                return Err(FetchError::TooLarge {
                    key: key.clone(),
                    size: meta.size,
                });
            }
            Ok(meta.size)
        }
    }
}

/// The bytes of the ODIM file at `location`, without the `head` of
/// [`fetch_bytes`]: for a caller that took the size with [`file_size`]. A
/// remote GET advertising more than
/// [`crate::catalog::MAX_REMOTE_FILE_SIZE`] is refused before its body is
/// read, whatever the `head` said.
fn read_bytes(location: &Location) -> Result<Bytes, FetchError> {
    use ds_storage::ReadAnswer;
    match location {
        Location::Local(path) => std::fs::read(path)
            .map(Bytes::from)
            .map_err(|e| local_read_error(path, e)),
        Location::Remote { store, key } => {
            let object = ds_storage::object_store::path::Path::from(key.as_str());
            match store.get_or_refusal(&object, Some(crate::catalog::MAX_REMOTE_FILE_SIZE)) {
                Ok(ReadAnswer::Read(bytes)) => Ok(bytes),
                Ok(ReadAnswer::Refused(refusal)) => Err(refused(key, refusal)),
                Err(source) => Err(FetchError::Failed {
                    location: key.clone(),
                    source,
                }),
            }
        }
    }
}

/// The catalog entries a scan found, time-ascending, with the map metadata
/// built from them when the catalog is published (#1485), so `raster_info`
/// is a snapshot read, never a build per request (Critical Rule 10). Both
/// are swapped in one `ArcSwap` store, so a reader never sees new entries
/// with old metadata. Derefs to the entries.
pub(crate) struct CompositeCatalog {
    entries: Vec<CatalogEntry>,
    raster_info: Arc<RasterInfo>,
}

impl CompositeCatalog {
    /// `entries` with `info` advertising their times. Every other field of a
    /// composite's metadata is fixed for the engine's lifetime: the seed
    /// composite's grid and the configured parameter and unit. So the poll
    /// passes the snapshot it replaces, and nothing in it depends on the
    /// clock: a `time_window` is applied by the scan that found `entries`.
    fn new(entries: Vec<CatalogEntry>, info: &RasterInfo) -> Self {
        // Every field named, so the old `times` are never cloned only to be
        // dropped, and a new field is carried over here too.
        let RasterInfo {
            native_crs,
            spatial_extent,
            times: _,
            parameter,
            unit,
            parameters,
            vertical,
            grid_size,
            native_grid,
            layer_subtitle,
            reference_times,
        } = info;
        let raster_info = Arc::new(RasterInfo {
            native_crs: native_crs.clone(),
            spatial_extent: *spatial_extent,
            times: entries.iter().map(|e| e.time).collect(),
            parameter: parameter.clone(),
            unit: unit.clone(),
            parameters: parameters.clone(),
            vertical: vertical.clone(),
            grid_size: *grid_size,
            native_grid: native_grid.clone(),
            layer_subtitle: layer_subtitle.clone(),
            reference_times: reference_times.clone(),
        });
        Self {
            entries,
            raster_info,
        }
    }
}

impl std::ops::Deref for CompositeCatalog {
    type Target = [CatalogEntry];

    fn deref(&self) -> &[CatalogEntry] {
        &self.entries
    }
}

/// A local file's read error: gone for `NotFound`, else a failed read.
fn local_read_error(path: &std::path::Path, e: std::io::Error) -> FetchError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FetchError::Gone(path.display().to_string()),
        _ => FetchError::Failed {
            location: path.display().to_string(),
            source: DataServerError::Io(e),
        },
    }
}

/// `MapEngine` implementation backed by an ODIM_H5 composite catalog.
///
/// Holds an [`ArcSwap`]-protected catalog so the async poll loop can
/// publish refreshed entries (new files, removed files) without
/// disturbing in-flight reads.
pub struct OdimEngine {
    // Fields used by both the `MapEngine` impl (this file) and the
    // `EdrEngine` impl (`edr.rs`) are `pub(crate)`.
    pub(crate) catalog: Arc<ArcSwap<CompositeCatalog>>,
    pub(crate) collection_id: String,
    pub(crate) parameter: String,
    /// The one quantity's EDR description, with the configured unit, built
    /// at construction: collection metadata reads it per request (#1500).
    pub(crate) descriptions: Arc<ParameterDescriptions>,
    pub(crate) gain_override: Option<f64>,
    pub(crate) offset_override: Option<f64>,
    pub(crate) nodata_override: Option<f64>,
    /// WGS84 corner envelope and grid dimensions captured from the seed
    /// composite at construction. Every timestep of a given ODIM
    /// collection shares the same grid, so these are stable for the
    /// engine's lifetime. Holding them as plain fields lets the EDR
    /// metadata / area-grid-sizing paths answer without touching the
    /// process-global composite cache — and, crucially, without
    /// depending on whether a `get_raster_tile` call has warmed that
    /// cache yet (an `apis = ["edr"]`-only collection never issues one).
    /// The catalog's `RasterInfo` carries them, with the native CRS
    /// label and grid, from the same seed.
    pub(crate) seed_spatial_extent: [f64; 4],
    pub(crate) seed_xsize: u32,
    pub(crate) seed_ysize: u32,
    /// What decoding one of the collection's composites holds beside its
    /// file's bytes, as the seed's did: at most 1.25 × the decoded array
    /// (`tests/decode_memory.rs`). Every timestep shares the seed's grid.
    /// An EDR query's composite read past its first reserves it with the
    /// file's size (`edr::FrameAdmission`, #1495).
    pub(crate) seed_decode_bytes: u64,
    /// Local directory or S3/HTTP object store the poll loop re-scans.
    source: Source,
    matcher: FilenameMatcher,
    max_files: Option<usize>,
    poll_interval: Duration,
    /// Edge-triggered stop signal for `poll_loop`. The shared
    /// [`ds_poll::Shutdown`] (#481) is the `AtomicBool` + `Notify`
    /// design this engine pioneered: a `watch`-channel signal fired
    /// before the loop subscribes is silently lost, a set-once flag
    /// is observed regardless of timing.
    shutdown: Shutdown,
}

/// Errors from [`OdimEngine::new`]. Per-tile errors are mapped to
/// [`DataServerError`] inside the `MapEngine` impl.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("either `filename_template` or `filename_pattern`+`timestamp_format` must be set")]
    NoFilenamePattern,
    #[error("filename pattern build failed: {0}")]
    BadPattern(#[from] CatalogError),
    #[error(
        "ODIM collection has no source — set a local `data_path`, an \
         `http(s)://` `data_path`, or an S3 `endpoint` + `bucket`"
    )]
    NoSource,
    #[error(
        "ODIM S3 config is incomplete — `endpoint` and `bucket` must both be \
         set (or both omitted for a local `data_path` source)"
    )]
    IncompleteS3Config,
    #[error(
        "ODIM S3 source is missing `prefix_pattern` — set it to the bucket's \
         date-partitioned key prefix (e.g. `%Y/%m/%d/OPERA/COMP/`), or to an \
         empty string to scan the bucket root"
    )]
    MissingPrefixPattern,
    #[error(
        "no ODIM files found at `{location}` matching the configured filename \
         pattern (and `time_window`, if set) — verify the source exists, the \
         template matches the producer's layout, and the window covers the \
         available timesteps"
    )]
    NoFiles { location: String },
    #[error("ODIM source error: {0}")]
    Storage(#[from] DataServerError),
    #[error("failed to parse seed composite `{location}`: {source}")]
    SeedParseFailed {
        location: String,
        #[source]
        source: crate::reader::ReadError,
    },
    #[error(
        "ODIM COMP collection is missing `[odim].{field}` — single-parameter \
         `engine_type = \"odim\"` collections must set both `parameter` and \
         `unit` (only `engine_type = \"odim-volume\"` may omit them)"
    )]
    MissingCompField { field: &'static str },
    #[error(
        "ODIM `discovery = \"{value}\"` is not a known mode — use `\"list\"` \
         (default, WebDAV PROPFIND) or `\"template\"` (HEAD-probe candidate \
         filenames for non-listable autoindex servers)"
    )]
    UnknownDiscovery { value: String },
    #[error(
        "ODIM `discovery = \"template\"` requires `filename_template` — the \
         `filename_pattern` + `timestamp_format` form can't be inverted to a \
         candidate filename to probe"
    )]
    TemplateNeedsFilenameTemplate,
    #[error(
        "ODIM `discovery = \"template\"` requires `cadence_secs` > 0 — the \
         spacing of candidate timestamps to probe (e.g. 300 for a 5-min feed)"
    )]
    TemplateNeedsCadence,
    #[error("ODIM `discovery = \"template\"` only applies to an `http(s)://` `data_path` source")]
    TemplateNeedsHttp,
    #[error(
        "ODIM `prewarm_quantities` holds an empty quantity name — list ODIM \
         quantity codes such as \"DBZH\", or set `prewarm_sweeps = 0` to disable \
         the pre-warm"
    )]
    EmptyPrewarmQuantity,
    #[error("ODIM `max_sites` must be at least 1, or the source registers no radar site")]
    ZeroMaxSites,
    #[error(
        "ODIM `nod_key_pattern = \"{pattern}\"` must hold `{{nod}}` exactly once, \
         in the last `/`-separated segments of a key, none of them empty, with `*` \
         for any other text (e.g. \"{{nod}}/*\" for files in their radar's folder)"
    )]
    BadNodKeyPattern { pattern: String },
    #[error(
        "ODIM `forget_sites_after = \"{value}\"` must be an ISO 8601 duration of at \
         least a day (e.g. \"P7D\"), so that no ordinary outage drops a radar site"
    )]
    BadForgetSitesAfter { value: String },
}

impl OdimEngine {
    /// Build an engine by scanning its configured source for files
    /// matching the filename pattern. The source is a local directory
    /// (`data_path`), an S3 bucket (`endpoint`/`bucket`/`prefix_pattern`),
    /// or an HTTP(S) directory (`http(s)://` `data_path`). Loads the most
    /// recent file synchronously to populate metadata; raises
    /// [`EngineError`] when the source yields no files.
    pub fn new(
        collection_id: &str,
        data_path: Option<&str>,
        config: &ds_core::config::OdimConfig,
    ) -> Result<Self, EngineError> {
        // COMP is single-parameter — `parameter`/`unit` are mandatory.
        // (The shared `OdimConfig` makes both `Option` so the
        // multi-parameter `odim-volume` engine can omit them.)
        let parameter = config
            .parameter
            .clone()
            .ok_or(EngineError::MissingCompField { field: "parameter" })?;
        let unit = config
            .unit
            .clone()
            .ok_or(EngineError::MissingCompField { field: "unit" })?;

        let matcher = build_matcher(config)?;
        let source = build_source(collection_id, data_path, config)?;

        // An unbounded local source catalogs every matching file in the
        // directory forever (well, for as long as whatever writes the
        // directory retains them) — warn so the operator makes retention
        // an explicit choice (#465). Remote sources are already bounded
        // by the scanned date prefixes (`DEFAULT_SCAN_DAYS`).
        if config.max_files.is_none()
            && matches!(
                source,
                Source::Local {
                    time_window: None,
                    ..
                }
            )
        {
            tracing::warn!(
                "[{collection_id}] local ODIM source has neither `max_files` nor \
                 `time_window` — every matching file in the directory is cataloged; \
                 set one to bound retention"
            );
        }

        // `resampling` only applies to the PVOL (`odim-volume`) Cartesian
        // render. The COMP composite render is always nearest-neighbour, so a
        // non-default value here is silently ignored — warn rather than swallow.
        if config.resampling != ds_core::config::ResamplingMethod::default() {
            tracing::warn!(
                "[{collection_id}] `resampling` is set but has no effect on an \
                 `odim` (COMP) collection — it only applies to the `odim-volume` \
                 (PVOL) render; the composite render is always nearest-neighbour"
            );
        }

        // `prewarm_sweeps` only drives the PVOL (`odim-volume`) engine's
        // poll-time pixel pre-warm — COMP has no per-moment lazy pixel cache to
        // warm, so a non-default value here is silently ignored (#461). `0` is a
        // deliberate "disable" that's already a no-op on COMP, so don't warn on
        // it (it would be misleading in a base config shared across engine
        // types — #462 review); only warn for a value set expecting an effect.
        if config.prewarm_sweeps != ds_core::config::DEFAULT_PREWARM_SWEEPS
            && config.prewarm_sweeps != 0
        {
            tracing::warn!(
                "[{collection_id}] `prewarm_sweeps` is set but has no effect on an \
                 `odim` (COMP) collection — it only applies to the `odim-volume` \
                 (PVOL) engine's poll-time pixel pre-warm"
            );
        }
        if config.prewarm_quantities.is_some() {
            tracing::warn!(
                "[{collection_id}] `prewarm_quantities` is set but has no effect on an \
                 `odim` (COMP) collection — it only applies to the `odim-volume` \
                 (PVOL) engine's poll-time pixel pre-warm"
            );
        }

        if config.max_sites != ds_core::config::DEFAULT_MAX_SITES
            || config.nod_key_pattern.is_some()
            || config.forget_sites_after.is_some()
        {
            tracing::warn!(
                "[{collection_id}] `max_sites`, `nod_key_pattern` and `forget_sites_after` \
                 have no effect on an `odim` (COMP) collection — they only apply to the \
                 `odim-volume` (PVOL) engine's radar sites"
            );
        }

        Self::assemble(
            collection_id,
            parameter,
            unit,
            Overrides {
                gain: config.gain,
                offset: config.offset,
                nodata: config.nodata,
            },
            source,
            matcher,
            config.max_files,
            config.poll_interval_secs,
        )
    }

    /// Scan `source`, pre-load the most recent file to seed metadata,
    /// and assemble the engine. Shared by [`OdimEngine::new`] and the
    /// test-only remote constructor — everything past source resolution
    /// is identical regardless of how the source was obtained.
    #[allow(clippy::too_many_arguments)]
    fn assemble(
        collection_id: &str,
        parameter: String,
        unit: String,
        overrides: Overrides,
        source: Source,
        matcher: FilenameMatcher,
        max_files: Option<usize>,
        poll_interval_secs: u64,
    ) -> Result<Self, EngineError> {
        // Construction: the template probe's prober has found nothing yet,
        // so it probes the whole window.
        let catalog = scan_source(&source, &matcher, max_files, &[])?;
        if catalog.is_empty() {
            return Err(EngineError::NoFiles {
                location: source_label(&source),
            });
        }

        // Pre-load the most recent file so `raster_info()` can
        // populate `spatial_extent` and `times` immediately, and so a
        // misconfigured filename pattern surfaces at engine
        // construction rather than at first request.
        let seed_location = catalog.last().expect("catalog non-empty").location.clone();
        let bytes = fetch_bytes(&seed_location)?;
        let composite =
            Arc::new(
                read_composite(&bytes).map_err(|e| EngineError::SeedParseFailed {
                    location: seed_location.id(),
                    source: e,
                })?,
            );

        let seed_spatial_extent = composite.wgs84_bbox;
        let seed_xsize = composite.xsize;
        let seed_ysize = composite.ysize;
        // `native_crs` / `spatial_extent` / `native_grid` come from the seed
        // composite: every timestep shares the same grid, so the metadata
        // needs neither the render cache nor a warmed one.
        let info = RasterInfo {
            native_crs: crs_label(&composite.crs),
            spatial_extent: Some(seed_spatial_extent),
            times: Vec::new(),
            parameter: parameter.clone(),
            unit: unit.clone(),
            parameters: vec![],
            vertical: None, // 2-D composite, no vertical dimension
            grid_size: Some([seed_xsize, seed_ysize]),
            layer_subtitle: None,
            reference_times: Vec::new(),
            // The seed composite's grid in its own CRS (#1237): its outer
            // pixel edges, and the EPSG code its projdef states.
            native_grid: NativeGrid::from_edges(
                composite.crs.clone(),
                composite.crs_epsg,
                [seed_xsize, seed_ysize],
                composite.bbox,
            ),
        };
        let catalog = CompositeCatalog::new(catalog, &info);
        let decoded = composite.size_bytes() as u64;
        let seed_decode_bytes = decoded + decoded / 4;

        // Seed the process-global composite cache so the first render of the
        // most recent file is a hit (we just decoded it for the metadata
        // seed). `insert` rather than the old per-engine slot — every COMP
        // collection shares the one byte-bounded LRU (#212).
        COMPOSITE_CACHE.insert(Arc::from(seed_location.id().as_str()), composite);

        let descriptions = Arc::new(ParameterDescriptions::from([(
            parameter.clone(),
            ParameterDescription {
                label: parameter.replace('_', " "),
                unit,
                observed_property: parameter.clone(),
                standard_name: None,
            },
        )]));
        Ok(Self {
            catalog: Arc::new(ArcSwap::from_pointee(catalog)),
            collection_id: collection_id.to_string(),
            parameter,
            descriptions,
            gain_override: overrides.gain,
            offset_override: overrides.offset,
            nodata_override: overrides.nodata,
            seed_spatial_extent,
            seed_xsize,
            seed_ysize,
            seed_decode_bytes,
            source,
            matcher,
            max_files,
            poll_interval: Duration::from_secs(poll_interval_secs.max(1)),
            shutdown: Shutdown::new(),
        })
    }

    /// Build an engine over a pre-constructed remote [`ds_storage::DataStore`]
    /// — the `LocalFileSystem`-as-remote test trick (PR #182) used to drive
    /// the S3/HTTP `scan_remote` → render path without a live endpoint.
    /// `prefix` is the (already date-expanded or flat) key prefix to list.
    #[doc(hidden)]
    pub fn new_remote_for_test(
        collection_id: &str,
        store: ds_storage::DataStore,
        prefix: &str,
        parameter: &str,
        unit: &str,
        config: &ds_core::config::OdimConfig,
    ) -> Result<Self, EngineError> {
        let matcher = build_matcher(config)?;
        let source = Source::Remote {
            store,
            origin: RemoteOrigin::Http {
                base_url: "test://remote".to_string(),
            },
            prefix_pattern: prefix.to_string(),
            time_window: None,
        };
        Self::assemble(
            collection_id,
            parameter.to_string(),
            unit.to_string(),
            Overrides {
                gain: config.gain,
                offset: config.offset,
                nodata: config.nodata,
            },
            source,
            matcher,
            config.max_files,
            config.poll_interval_secs,
        )
    }

    /// The #287 template-discovery prober a `discovery = "template"`
    /// source runs — the seam the integration suite uses to drive the
    /// listing-free HTTP discovery against a controlled clock
    /// (`TemplateProber::poll` takes `now`), over a `LocalFileSystem`-backed
    /// `DataStore`, whose `head` returns `NotFound` for absent candidates.
    /// `time_window` is an ISO 8601 duration string (e.g. `"-PT1H"`).
    #[doc(hidden)]
    pub fn template_prober_for_test(
        base_prefix: &str,
        template: &str,
        cadence_secs: u64,
        time_window: Option<&str>,
        max_files: Option<usize>,
    ) -> Result<TemplateProber, EngineError> {
        let time_window = match time_window {
            Some(s) => Some(TimeWindow::parse(s)?),
            None => None,
        };
        template_prober(
            "test",
            base_prefix.to_string(),
            template.to_string(),
            cadence_secs,
            time_window,
            max_files,
        )
    }

    /// Run the source poll loop. Exits when [`OdimEngine::shutdown`]
    /// is called. Each tick re-scans the source, atomically swaps the
    /// catalog `ArcSwap` if the file set changed, and logs at INFO
    /// when new files appear so operators can confirm the polling is
    /// alive.
    ///
    /// The scan runs **directly on the background poll runtime worker**,
    /// NOT via `spawn_blocking`: a remote scan reaches `ds-storage`, whose
    /// `block_in_place` is valid on a multi-thread-runtime worker but
    /// *panics* on a `spawn_blocking` pool thread. Wrapping it in
    /// `spawn_blocking` silently fails every remote (S3 / HTTP / template)
    /// refresh — the `JoinError` is caught, but the catalog never updates.
    /// Mirrors the GRIB / GeoTIFF / QueryData / PVOL poll loops, which also
    /// call their blocking scan directly on the poll runtime.
    ///
    /// Errors from the scan (source temporarily unavailable, S3
    /// timeout) are logged at WARN and otherwise ignored — the
    /// previous catalog stays in place so live requests keep working.
    pub async fn poll_loop(&self) {
        let mut ticker = self.shutdown.ticker(self.poll_interval, FirstTick::Skip);
        while ticker.tick().await {
            self.poll_once();
        }
        tracing::info!("[{}] ODIM poll loop shutting down", self.collection_id);
    }

    /// Signal the polling loop to stop. Idempotent; safe to call before
    /// `poll_loop()` has started — the flag persists and the loop exits
    /// on its first tick.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// The collection id, for `/metrics` labels.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// The bytes read from the remote store since the engine was built: the
    /// seed composite, the composites decoded on a cache miss (#193). 0 for
    /// a local source. The catalog entries' locations share the source's
    /// store, and with it its byte counter.
    pub fn storage_bytes_read(&self) -> u64 {
        match &self.source {
            Source::Remote { store, .. } | Source::TemplateHttp { store, .. } => store.bytes_read(),
            Source::Local { .. } => 0,
        }
    }

    fn poll_once(&self) {
        let prev = self.catalog.load_full();
        // Direct (not `spawn_blocking`) so a remote scan's `ds-storage`
        // `block_in_place` runs on the multi-thread poll-runtime worker —
        // valid there, panics on a `spawn_blocking` thread. See `poll_loop`.
        let scan = match scan_source(&self.source, &self.matcher, self.max_files, &prev) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    "[{}] ODIM catalog refresh failed: {}",
                    self.collection_id,
                    e
                );
                return;
            }
        };
        // Diff against the previous catalog using count + most-recent
        // timestamp. Producing-side renames are rare; this is cheap
        // and accurate for the append-only / rolling-window case ODIM
        // producers actually use.
        let prev_count = prev.len();
        let prev_latest = prev.last().map(|e| e.time);
        let new_latest = scan.last().map(|e| e.time);
        if prev_count != scan.len() || prev_latest != new_latest {
            tracing::info!(
                "[{}] ODIM catalog refreshed: {} → {} files, latest {} → {}",
                self.collection_id,
                prev_count,
                scan.len(),
                prev_latest
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "<none>".into()),
                new_latest
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "<none>".into()),
            );
            let catalog = CompositeCatalog::new(scan, &prev.raster_info);
            self.catalog.store(Arc::new(catalog));
        }
    }

    /// Pick the catalog entry whose timestamp is closest to `time`
    /// (exact match preferred). If `time` is `None`, return the most
    /// recent entry. Returns an owned `CatalogEntry` clone because
    /// the catalog lives behind `ArcSwap` and the snapshot guard
    /// must drop before the per-request work proceeds.
    ///
    /// Logs a WARN when the nearest match is more than 2× the poll
    /// interval from the requested time — operators should treat
    /// this as a signal that the data feed has stalled or that the
    /// client is querying outside the available window.
    fn select_entry(&self, time: Option<DateTime<Utc>>) -> Option<CatalogEntry> {
        let snapshot = self.catalog.load();
        if let Some(target) = time {
            // The catalog is sorted by time ascending — pick the
            // smallest-abs-difference entry. With only ~24 entries in
            // practice (24h * 5-min ODIM cadence is the upper end
            // before `max_files` trims), a linear scan is faster than
            // a binary search through the noise of branch prediction.
            let pick = snapshot
                .iter()
                .min_by_key(|e| (e.time - target).num_seconds().abs())?;
            let gap = (pick.time - target).num_seconds().abs();
            // Stale-match threshold: 2× the poll interval, with a 600s
            // floor. The floor accommodates real radar feeds which
            // typically arrive at 5-minute cadence — without it, the
            // default 30-second poll_interval would trip the warning
            // on healthy feeds whenever the requested time happened
            // to fall in the middle of a 5-min window. 600s is a
            // conservative envelope around the 5-min cadence + clock
            // skew + late arrivals.
            let stale_threshold = (self.poll_interval.as_secs() * 2).max(600) as i64;
            if gap > stale_threshold {
                tracing::warn!(
                    "[{}] ODIM request at {} matched stale entry {} (gap {}s > {}s threshold)",
                    self.collection_id,
                    target.to_rfc3339(),
                    pick.time.to_rfc3339(),
                    gap,
                    stale_threshold
                );
            }
            Some(pick.clone())
        } else {
            snapshot.last().cloned()
        }
    }

    /// Read + parse the ODIM file at `location` and return a shared
    /// `Arc<OdimComposite>` snapshot, served from the process-global
    /// byte-bounded composite LRU ([`COMPOSITE_CACHE`]) keyed by
    /// [`Location::id`]: the map path's read.
    ///
    /// **Blocking call** — reads the file (local or remote) and parses HDF5.
    /// Map handlers run this on their blocking pool. EDR position/area queries
    /// run on `api_edr::executor`'s dedicated multi-thread runtime (#178),
    /// where the storage `block_in_place` bridge is valid, and read their
    /// frames as field jobs on it ([`CompositeReader::load`], #1495), each
    /// inside `block_in_place`: a wait for another request's fill of the
    /// same file holds no worker of the runtime that fill may need (#1200).
    /// Do not move them back onto HTTP workers or use a blocking pool
    /// without adapting remote I/O to an explicit runtime handle.
    ///
    /// A read that failed is a transient error (`ErrorClass::is_transient`):
    /// the deadline, `Unavailable` for a store that kept answering 429, 502,
    /// 503 or 504, else `ResourceExhausted` (#1496). A file gone since the
    /// scan or grown too large is [`LoadError::Withdrawn`], which a map
    /// answers with a 503 ([`LoadError::for_map`], #1506) and EDR with a null
    /// timestep ([`LoadError::for_query`]), as bytes that do not decode. A
    /// withdrawn file of a template-probe source is rechecked on the next
    /// poll ([`recheck_withdrawn`]), on either path. Nothing failed is
    /// cached, so the next request reads the file again.
    pub(crate) fn load(&self, location: &Location) -> Result<Arc<OdimComposite>, LoadError> {
        fill_composite(&self.collection_id, location, || fetch_bytes(location))
            .inspect_err(|e| recheck_withdrawn(self.template_prober(), e, location))
    }

    /// [`Self::load`] as EDR answers it, for tests.
    #[cfg(test)]
    pub(crate) fn load_composite(
        &self,
        location: &Location,
    ) -> Result<Arc<OdimComposite>, DataServerError> {
        self.load(location).map_err(LoadError::for_query)
    }

    /// A template-probe source's prober, `None` for a listing source.
    fn template_prober(&self) -> Option<&Arc<Mutex<TemplateProber>>> {
        match &self.source {
            Source::TemplateHttp { prober, .. } => Some(prober),
            _ => None,
        }
    }

    /// What an EDR query's composite reads need of the engine, owned, for
    /// reads that are tasks of their own (#1495).
    pub(crate) fn composite_reader(&self) -> CompositeReader {
        CompositeReader {
            collection_id: Arc::from(self.collection_id.as_str()),
            prober: self.template_prober().cloned(),
        }
    }
}

impl ds_poll::PollLoop for OdimEngine {
    fn collection_id(&self) -> &str {
        &self.collection_id
    }

    fn lifecycle(&self) -> &ds_poll::Shutdown {
        &self.shutdown
    }

    fn poll_interval(&self) -> std::time::Duration {
        self.poll_interval
    }

    async fn run_poll_loop(&self) {
        self.poll_loop().await;
    }
}

/// Have a template probe HEAD a withdrawn file again on its next poll,
/// which then drops it (#1506), whichever path's read found it withdrawn.
/// The probe never re-HEADs a file it found (`immutable`), so a file gone
/// since would otherwise stay catalogued, and a map of its time a 503,
/// until its slot left the window; a listing source's next scan drops it
/// by itself (`prober` is `None`). The poll holds the prober's lock across
/// its HEADs, so a request takes it only if it is free (root CLAUDE.md,
/// Critical Rule 7), and a later one asks again.
fn recheck_withdrawn(
    prober: Option<&Arc<Mutex<TemplateProber>>>,
    error: &LoadError,
    location: &Location,
) {
    let (Some(prober), LoadError::Withdrawn(_), Location::Remote { key, .. }) =
        (prober, error, location)
    else {
        return;
    };
    let mut prober = match prober.try_lock() {
        Ok(prober) => prober,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    prober.recheck(key);
}

/// The composite reads of an EDR query, each a task of its own (#1495):
/// its engine's collection id, and a template-probe source's prober, which
/// a withdrawn file asks to recheck as a map read's does (#1506).
#[derive(Clone)]
pub(crate) struct CompositeReader {
    collection_id: Arc<str>,
    prober: Option<Arc<Mutex<TemplateProber>>>,
}

impl CompositeReader {
    /// [`OdimEngine::load`] for an EDR query, a fetch of its own admitted by
    /// the query's `admission` ([`load_admitted`]). A file gone or grown too
    /// large is [`LoadError::Withdrawn`], which the query answers with
    /// [`LoadError::for_query`]: a null timestep.
    pub(crate) fn load(
        &self,
        location: &Location,
        admission: &Arc<FrameAdmission>,
    ) -> Result<Arc<OdimComposite>, LoadError> {
        load_admitted(&self.collection_id, location, admission)
            .inspect_err(|e| recheck_withdrawn(self.prober.as_ref(), e, location))
    }
}

/// [`OdimEngine::load`] of collection `collection_id`, for an EDR query's
/// frame reads (#1495), a fetch of its own admitted by the query's
/// `admission`.
///
/// - A resident composite, or the one another request's fill in progress
///   gives, is returned without a HEAD or an admission: the read waits for
///   that fill holding nothing, until its deadline.
/// - Otherwise the read claims the fill, takes the file's size
///   ([`file_size`]) and tries an admission that never waits
///   ([`FrameAdmission::try_admit`]). Admitted, it reads and decodes the
///   file under its claim, as any fill does.
/// - Without room, it gives the claim back and waits for its query's
///   unbudgeted read holding nothing ([`FrameAdmission::admit`]), then
///   fills, or takes the composite another request filled meanwhile and
///   releases its admission at once.
///
/// So no read waits for an admission while it holds a fill claim, and a map
/// render or another query that wants the composite is never held behind
/// a query's admission wait.
fn load_admitted(
    collection_id: &str,
    location: &Location,
    admission: &Arc<FrameAdmission>,
) -> Result<Arc<OdimComposite>, LoadError> {
    let key: Arc<str> = Arc::from(location.id().as_str());
    let deadline = ds_core::deadline::current();
    let wait = deadline.map_or(JOIN_WITHOUT_DEADLINE, |deadline| {
        deadline.saturating_duration_since(std::time::Instant::now())
    });
    let claim = match COMPOSITE_CACHE.get_value_or_guard_untracked(&key, wait) {
        ds_cache::CacheEntry::Value(composite) => {
            COMPOSITE_CACHE.record_hit();
            return Ok(composite);
        }
        ds_cache::CacheEntry::Timeout => {
            return Err(LoadError::Request(DataServerError::DeadlineExceeded))
        }
        ds_cache::CacheEntry::Vacant(claim) => claim,
    };
    // As `get_or_insert_with_until`: no fill is claimed at the deadline.
    ds_core::deadline::check().map_err(LoadError::Request)?;
    let size = file_size(location).map_err(|e| {
        // A failed read counts as a miss, as in a fill.
        COMPOSITE_CACHE.record_claimed_miss(&claim);
        e.into_load_error(collection_id)
    })?;
    let Some(admitted) = admission.try_admit(size) else {
        // No room: the claim goes back before the wait, to whoever waits
        // for it, and this read is counted where it fills or joins.
        drop(claim);
        let admitted = admission.admit(size).map_err(LoadError::Request)?;
        let composite = fill_composite(collection_id, location, || read_bytes(location));
        drop(admitted);
        return composite;
    };
    COMPOSITE_CACHE.record_claimed_miss(&claim);
    let bytes = read_bytes(location).map_err(|e| e.into_load_error(collection_id))?;
    let composite = Arc::new(parse_composite(collection_id, &key, &bytes)?);
    let _ = claim.insert(Arc::clone(&composite));
    // Held through the decode, until the cache counts the composite.
    drop(admitted);
    Ok(composite)
}

/// How long a read without a deadline waits for another request's fill of
/// a composite: a test's; every request has a deadline.
const JOIN_WITHOUT_DEADLINE: Duration = Duration::from_secs(3600);

/// Decode the ODIM file `key` of collection `collection_id`: bytes that do
/// not decode are an `Engine` error, a null timestep in EDR and the error a
/// map answers with.
fn parse_composite(
    collection_id: &str,
    key: &str,
    bytes: &Bytes,
) -> Result<OdimComposite, LoadError> {
    read_composite(bytes).map_err(|e| {
        LoadError::Request(DataServerError::Engine(format!(
            "[{collection_id}] failed to parse ODIM file `{key}`: {e}"
        )))
    })
}

/// The composite at `location` from the process-global composite LRU
/// ([`COMPOSITE_CACHE`]), filled from the bytes `fetch` reads on a miss.
fn fill_composite(
    collection_id: &str,
    location: &Location,
    fetch: impl FnOnce() -> Result<Bytes, FetchError>,
) -> Result<Arc<OdimComposite>, LoadError> {
    // Composites are immutable, so the location id (local path or S3 key)
    // fully determines the decode — no data-version in the key (same as
    // the PVOL pixel / voxel-grid caches). `get_or_insert_with_until` is the
    // single-flight: quick_cache's placeholder guard runs the fetch+decode
    // closure for exactly one caller per key and blocks concurrent callers
    // for the SAME key until it finishes, so a burst of cold misses on one
    // file decodes once. Crucially, distinct timesteps stay resident
    // side-by-side, so a concurrent full-viewport WMS animation — N
    // distinct-time render tasks, each firing ~40 `load_composite` calls
    // through the meta-tile loop — no longer ping-pongs a single slot and
    // re-decodes the same 67 MB (f32-stored, #464) OPERA grid many
    // times (#212).
    let key: Arc<str> = Arc::from(location.id().as_str());
    // The fallible form returns a fetch/decode error to *this* caller
    // without inserting (the placeholder is dropped), so a transient read
    // failure does NOT poison the key — the next request retries it.
    // Hit/miss accounting (including counting a failed read as a miss)
    // lives in the shared cache.
    //
    // A request waits for another's fill no longer than its deadline
    // (#1399): `DeadlineExceeded`, and the fill lands for the requests
    // after it. Past the deadline it starts no fetch of its own.
    let composite = COMPOSITE_CACHE.get_or_insert_with_until(
        &key,
        ds_core::deadline::current(),
        || {
            let bytes = fetch().map_err(|e| e.into_load_error(collection_id))?;
            Ok::<_, LoadError>(Arc::new(parse_composite(collection_id, &key, &bytes)?))
        },
        || LoadError::Request(DataServerError::DeadlineExceeded),
    )?;
    Ok(composite)
}

/// Resolve the engine's shared [`FilenameMatcher`] from config: prefer
/// `filename_template` (strftime), fall back to the explicit
/// `filename_pattern` + `timestamp_format` pair.
fn build_matcher(config: &ds_core::config::OdimConfig) -> Result<FilenameMatcher, EngineError> {
    if let Some(template) = &config.filename_template {
        return Ok(FilenameMatcher::from_template(template).map_err(CatalogError::from)?);
    }
    if let (Some(pattern), Some(format)) = (&config.filename_pattern, &config.timestamp_format) {
        return Ok(FilenameMatcher::from_pattern(pattern, format).map_err(CatalogError::from)?);
    }
    Err(EngineError::NoFilenamePattern)
}

/// Resolve the engine's [`Source`] from config:
///
/// - `endpoint` + `bucket` → an **S3** source (date-partitioned via
///   `prefix_pattern`). Setting exactly one is a configuration error.
/// - an `http(s)://` `data_path` → an **HTTP(S)** object store, built
///   with [`ds_storage::build_store`] (the same dispatch the GeoTIFF
///   engine uses, so an `amazonaws.com`/`cloudferro.com` URL still
///   resolves to S3). The URL path becomes the base prefix; any
///   `prefix_pattern` is appended under it. `discovery = "template"`
///   switches it to the listing-free [`Source::TemplateHttp`] probe
///   (#287, for non-listable autoindex servers); otherwise it lists.
/// - a plain `data_path` → a **local** directory.
fn build_source(
    collection_id: &str,
    data_path: Option<&str>,
    config: &ds_core::config::OdimConfig,
) -> Result<Source, EngineError> {
    // Validate `discovery` up front (catches an unknown value for any
    // source type); template mode is only valid on HTTP, rejected here for S3.
    if discovery_mode(config)? == DiscoveryMode::Template && config.endpoint.is_some() {
        return Err(EngineError::TemplateNeedsHttp);
    }

    match (config.endpoint.as_deref(), config.bucket.as_deref()) {
        (Some(endpoint), Some(bucket)) => {
            // A missing `prefix_pattern` is almost always a config
            // mistake: it would list the whole bucket on every poll.
            // An explicit empty string is a deliberate flat-bucket
            // opt-in and is allowed.
            let prefix_pattern = config
                .prefix_pattern
                .clone()
                .ok_or(EngineError::MissingPrefixPattern)?;
            let store = ds_storage::build_s3_store_from_parts(endpoint, bucket)?
                .for_collection(collection_id);
            let time_window = match &config.time_window {
                Some(s) => Some(TimeWindow::parse(s)?),
                None => None,
            };
            validate_prefix_pattern(&prefix_pattern, time_window.as_ref())?;
            tracing::info!(
                "[{}] ODIM S3 source: endpoint={} bucket={bucket} prefix='{prefix_pattern}'",
                collection_id,
                ds_core::redact::url(endpoint)
            );
            Ok(Source::Remote {
                store,
                origin: RemoteOrigin::S3 {
                    endpoint: endpoint.to_string(),
                    bucket: bucket.to_string(),
                },
                prefix_pattern,
                time_window,
            })
        }
        (None, None) => {
            let data_path = data_path.ok_or(EngineError::NoSource)?;
            let is_http = ds_storage::has_scheme(data_path, "http://")
                || ds_storage::has_scheme(data_path, "https://");

            // `discovery = "template"` only makes sense for an HTTP source —
            // reject it on a local `data_path` so a misconfig fails loudly.
            if discovery_mode(config)? == DiscoveryMode::Template && !is_http {
                return Err(EngineError::TemplateNeedsHttp);
            }

            if is_http {
                // `build_store` dispatches the URL (plain HTTP → `HttpStore`;
                // amazonaws/cloudferro → S3). The returned base path is the
                // directory; any `prefix_pattern` is appended under it.
                let (store, base) = ds_storage::build_store(data_path)?;
                let store = store.for_collection(collection_id);
                let base_prefix =
                    combine_http_prefix(base.as_ref(), config.prefix_pattern.as_deref());
                let time_window = match &config.time_window {
                    Some(s) => Some(TimeWindow::parse(s)?),
                    None => None,
                };

                match discovery_mode(config)? {
                    // Template probe — for non-listable autoindex servers
                    // (DWD opendata): no `list`, HEAD candidate filenames
                    // built from `filename_template` + `cadence_secs`.
                    DiscoveryMode::Template => {
                        let template = config
                            .filename_template
                            .clone()
                            .ok_or(EngineError::TemplateNeedsFilenameTemplate)?;
                        let cadence_secs = config
                            .cadence_secs
                            .filter(|c| *c > 0)
                            .ok_or(EngineError::TemplateNeedsCadence)?;
                        tracing::info!(
                            "[{}] ODIM HTTP template source: url={} prefix='{base_prefix}' \
                             cadence={cadence_secs}s",
                            collection_id,
                            ds_core::redact::url(data_path)
                        );
                        let prober = template_prober(
                            collection_id,
                            base_prefix,
                            template,
                            cadence_secs,
                            time_window,
                            config.max_files,
                        )?;
                        Ok(Source::TemplateHttp {
                            store,
                            base_url: data_path.to_string(),
                            prober: Arc::new(Mutex::new(prober)),
                        })
                    }
                    // List mode (default) — WebDAV `PROPFIND`. NOTE: a plain
                    // Apache/nginx autoindex is *not* listable; use
                    // `discovery = "template"` for those.
                    DiscoveryMode::List => {
                        validate_prefix_pattern(&base_prefix, time_window.as_ref())?;
                        tracing::info!(
                            "[{}] ODIM HTTP source: url={} prefix='{base_prefix}'",
                            collection_id,
                            ds_core::redact::url(data_path)
                        );
                        Ok(Source::Remote {
                            store,
                            origin: RemoteOrigin::Http {
                                base_url: data_path.to_string(),
                            },
                            prefix_pattern: base_prefix,
                            time_window,
                        })
                    }
                }
            } else {
                let time_window = match &config.time_window {
                    Some(s) => Some(TimeWindow::parse(s)?),
                    None => None,
                };
                Ok(Source::Local {
                    data_dir: PathBuf::from(data_path),
                    time_window,
                })
            }
        }
        _ => Err(EngineError::IncompleteS3Config),
    }
}

/// Parsed `[odim].discovery` mode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DiscoveryMode {
    List,
    Template,
}

/// Resolve the discovery mode from config: absent / `"list"` → list,
/// `"template"` → template, anything else → an explicit error.
fn discovery_mode(config: &ds_core::config::OdimConfig) -> Result<DiscoveryMode, EngineError> {
    match config.discovery.as_deref() {
        None | Some("list") => Ok(DiscoveryMode::List),
        Some("template") => Ok(DiscoveryMode::Template),
        Some(other) => Err(EngineError::UnknownDiscovery {
            value: other.to_string(),
        }),
    }
}

/// Join an HTTP store's base path (the URL path from
/// [`ds_storage::build_store`]) with an optional `prefix_pattern`.
///
/// The base is a literal directory (no strftime codes); the pattern,
/// when present, is appended so its `%Y/%m/%d/…` codes still expand
/// per UTC date during the scan. An empty/absent pattern leaves the
/// base alone; an empty base (URL pointing at the store root) yields
/// the pattern by itself.
fn combine_http_prefix(base_path: &str, prefix_pattern: Option<&str>) -> String {
    let base = base_path.trim_matches('/');
    // `trim()` first so a whitespace-only pattern counts as absent, then
    // strip surrounding slashes so the join produces exactly one
    // separator and no trailing slash (a lone `/` pattern → empty → base).
    let pattern = prefix_pattern
        .map(|p| p.trim().trim_matches('/'))
        .filter(|p| !p.is_empty());
    match pattern {
        Some(pattern) if base.is_empty() => pattern.to_string(),
        Some(pattern) => format!("{base}/{pattern}"),
        None => base.to_string(),
    }
}

/// Human-readable description of a [`Source`] for error messages —
/// names the local directory, the S3 endpoint/bucket/prefix, or the
/// HTTP base URL/prefix, so an operator reading a log entry knows
/// exactly which store to check.
fn source_label(source: &Source) -> String {
    match source {
        Source::Local { data_dir, .. } => data_dir.display().to_string(),
        Source::Remote {
            origin,
            prefix_pattern,
            ..
        } => match origin {
            RemoteOrigin::S3 { endpoint, bucket } => {
                let endpoint = ds_core::redact::url(endpoint);
                format!("s3 {endpoint}/{bucket}/{prefix_pattern}")
            }
            RemoteOrigin::Http { base_url } => {
                let base_url = ds_core::redact::url(base_url);
                format!("http {base_url} (prefix '{prefix_pattern}')")
            }
        },
        Source::TemplateHttp {
            base_url, prober, ..
        } => {
            let prober = prober.lock().unwrap_or_else(PoisonError::into_inner);
            let base_url = ds_core::redact::url(base_url);
            format!(
                "http {base_url} (template-probe, prefix '{}')",
                prober.spec().base
            )
        }
    }
}

/// The source footprint handed to the #449 ghost guard,
/// [`OutputCrs::footprint_pixel_window`], whose perimeter walk assumes
/// `west <= east`.
///
/// Fed an antimeridian-crossing extent (`west > east`, #180) directly,
/// the walk covers the complement and clips real data on one side of
/// the seam. So a crossing footprint is passed unwrapped across both
/// sides of the seam, `[west - 360, south, east + 360, north]`: inside
/// ±180° that spans every longitude, as the old near-global extent did,
/// and in a viewport crossing ±180° it still contains the footprint.
/// A footprint of every longitude (a composite containing a pole,
/// `[-180, s, 180, n]`) is widened the same way: fed as is, the walk
/// clipped a viewport past ±180° (OGC API Maps sends a bbox crossing the
/// antimeridian unwrapped, #828) a few degrees past the seam.
/// The latitude bound is kept either way.
pub(crate) fn footprint_guard_envelope(extent: [f64; 4]) -> [f64; 4] {
    match extent {
        [w, s, e, n] if w > e || e - w >= 360.0 => [w - 360.0, s, e + 360.0, n],
        extent => extent,
    }
}

impl MapEngine for OdimEngine {
    #[allow(clippy::too_many_arguments)]
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let entry = self.select_entry(time).ok_or_else(|| {
            DataServerError::Engine(format!(
                "[{}] empty ODIM catalog — no files available",
                self.collection_id
            ))
        })?;
        let composite = self.load(&entry.location).map_err(LoadError::for_map)?;

        let gain = self.gain_override.unwrap_or(composite.gain);
        let offset = self.offset_override.unwrap_or(composite.offset);
        let nodata = self.nodata_override.unwrap_or(composite.nodata);
        let undetect = composite.undetect;

        let [src_w, src_s, src_e, src_n] = composite.bbox;
        let src_dx = (src_e - src_w) / composite.xsize as f64;
        let src_dy = (src_n - src_s) / composite.ysize as f64;
        let (rows, cols) = composite.pixels.shape();

        // Map output pixels to source pixels through a coarse projection grid
        // instead of forward-projecting every pixel: `crs.forward` is a full
        // CRS transform (≈ a dozen transcendental ops for TM/LAEA/LCC/Stereo)
        // and per-pixel it dominates render CPU on large viewports (#236/#203).
        // The output→world axis mapping (linear lon/lat, Mercator Y, or a
        // projected output CRS such as EPSG:3067/3035) is the shared
        // `OutputCrs::project_node` (#160).
        //
        // World (lon/lat) → fractional source pixel. ODIM rows go north→south,
        // so the row index counts from the north edge — that orientation lives
        // here, not in the sampling loop.
        let world_to_src_px = |lon: f64, lat: f64| {
            let (x, y) = composite.crs.forward(lon, lat);
            ((x - src_w) / src_dx, (src_n - y) / src_dy)
        };
        let grid = ProjectionGrid::build_2d(
            width,
            height,
            cols as u32,
            rows as u32,
            |fx, fy| output_crs.project_node(bbox, fx, fy),
            world_to_src_px,
        );

        // Domain guard against "ghost" echoes: at low zoom / extreme viewports
        // the coarse grid (and the projection's out-of-domain forward) can map a
        // far-away output pixel onto a valid source pixel, painting the composite
        // far from its coverage. Bound the output window to the source footprint
        // (WGS84 `seed_spatial_extent`); everything outside is nodata (#449).
        let (px_lo, px_hi, py_lo, py_hi) = output_crs.footprint_pixel_window(
            bbox,
            footprint_guard_envelope(self.seed_spatial_extent),
            width,
            height,
        );

        // Resample source grid to output dimensions using nearest-neighbour.
        // The grid interpolates only the output→source coordinate map; the data
        // values are still sampled nearest-neighbour (radar dBZ must not be
        // blended across nodata/undetect edges).
        let total = width as usize * height as usize;
        let mut values: Vec<Option<f64>> = Vec::with_capacity(total);
        // The columns of the footprint, empty when it lies off the image.
        let lo = px_lo.min(width);
        let hi = px_hi.saturating_add(1).clamp(lo, width);
        let mut positions = vec![(0.0, 0.0); (hi - lo) as usize];
        for oy in 0..height {
            let row_end = values.len() + width as usize;
            if oy >= py_lo && oy <= py_hi {
                values.resize(values.len() + lo as usize, None);
                grid.sample_row(oy, lo, &mut positions);
                values.extend(positions.iter().map(|&(col, row)| {
                    // A non-finite position compares inside no grid; inside
                    // it, truncating is the floor.
                    if !(col >= 0.0 && col < cols as f64 && row >= 0.0 && row < rows as f64) {
                        return None;
                    }
                    composite.pixels.sample(
                        row as usize,
                        col as usize,
                        gain,
                        offset,
                        nodata,
                        undetect,
                    )
                }));
            }
            values.resize(row_end, None);
        }

        Ok(RasterTile {
            width,
            height,
            values: values.into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    /// The metadata built when the catalog was published (#1485): one
    /// `Arc` per catalog, from the lock-free `ArcSwap` snapshot.
    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.catalog.load().raster_info.clone()
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The cache-key authority (#507): the exact entry timestamp
        // `get_raster_tile` will render, via the SAME `select_entry`
        // (nearest-by-abs-difference) the render path uses. An empty
        // catalog falls back to the requested time — the render will
        // error and cache nothing, so the key value is moot.
        self.select_entry(time).map(|e| e.time).or(time)
    }
}

/// Human-readable identifier for a `Crs`. Used by the catalog's `RasterInfo` —
/// approximate, not an authoritative EPSG mapping. ODIM composites in the wild
/// use spheres, so EPSG codes don't strictly apply; this engine deliberately
/// never claims one (unlike engine-geotiff, which upgrades TM35FIN/ETRS89-LAEA
/// ellipsoidal grids to their EPSG codes).
///
/// The generic (non-EPSG) labels must match engine-geotiff's vocabulary so
/// that `ds_core::geo::native_crs_uri` — the single source of truth for
/// `storageCrs` — maps both engines' output consistently.
fn crs_label(crs: &Crs) -> String {
    match crs {
        Crs::Wgs84 => "CRS:84".into(),
        Crs::TransverseMercator { .. } => "TM".into(),
        Crs::LambertAzimuthalEqualArea { .. } => "LAEA".into(),
        Crs::LambertConformalConic { .. } => "LCC".into(),
        Crs::Stereographic { .. } => "stere".into(),
        Crs::RotatedLatLon { .. } => "rotated_ll".into(),
        Crs::Geostationary { .. } => "geos".into(),
        Crs::WebMercator => "EPSG:3857".into(),
    }
}

#[cfg(test)]
#[path = "composite_read_failure_tests.rs"]
mod composite_read_failure_tests;

#[cfg(test)]
#[path = "composite_frame_read_tests.rs"]
mod composite_frame_read_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crs_label_covers_every_variant() {
        // If a new `Crs` variant lands without a label, this test
        // forces the addition by triggering an unhandled-match
        // compile error first, not a silent "unknown" at runtime.
        assert_eq!(crs_label(&Crs::Wgs84), "CRS:84");
        let stere = Crs::Stereographic {
            lat0: 0.0,
            lon0: 0.0,
            k0: 1.0,
            false_e: 0.0,
            false_n: 0.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        // Generic labels must match engine-geotiff's vocabulary (no EPSG claim
        // for spherical composites) so native_crs_uri maps both consistently.
        assert_eq!(crs_label(&stere), "stere");
        let rot = Crs::RotatedLatLon {
            south_pole_lat: 0.0,
            south_pole_lon: 0.0,
        };
        assert_eq!(crs_label(&rot), "rotated_ll");
        // None of the generic projected labels resolve to a storageCrs URI.
        assert!(ds_core::geo::native_crs_uri("stere").is_none());
        assert!(ds_core::geo::native_crs_uri("rotated_ll").is_none());
    }

    /// #180: the ghost guard keeps an antimeridian-crossing footprint
    /// (160°E..170°W) on either side of the seam, in viewports crossing
    /// it, and whole-world. Fed the raw `west > east` extent, the walk
    /// clipped most of these. The latitude bound still applies.
    #[test]
    fn footprint_guard_keeps_both_sides_of_the_antimeridian() {
        let guard = footprint_guard_envelope([160.0, -25.0, -170.0, -10.0]);
        let (width, height) = (256, 256);
        for (view, lon) in [
            ([150.0, -30.0, 180.0, -5.0], 179.0),
            ([-180.0, -30.0, -150.0, -5.0], -179.0),
            ([150.0, -30.0, 210.0, -5.0], 189.0),
            ([-210.0, -30.0, -150.0, -5.0], -171.0),
            ([-180.0, -30.0, 180.0, -5.0], 179.0),
            ([-180.0, -30.0, 180.0, -5.0], -179.0),
        ] {
            for output in [OutputCrs::Wgs84, OutputCrs::WebMercator] {
                let (x_lo, x_hi, y_lo, y_hi) =
                    output.footprint_pixel_window(view, guard, width, height);
                let (fx, fy) = output.world_to_fraction(view, lon, -15.0);
                let (col, row) = ((fx * width as f64) as u32, (fy * height as f64) as u32);
                assert!(
                    (x_lo..=x_hi).contains(&col) && (y_lo..=y_hi).contains(&row),
                    "{output:?} {view:?}: ({lon}, -15) at ({col}, {row}) is outside \
                     {x_lo}..={x_hi}, {y_lo}..={y_hi}"
                );
                let (_, fy) = output.world_to_fraction(view, lon, -29.0);
                assert!(
                    (fy * height as f64) as u32 > y_hi,
                    "{output:?} {view:?}: south of the footprint must stay guarded"
                );
            }
        }
        let clear_of_the_seam = [10.0, 50.0, 30.0, 70.0];
        assert_eq!(
            footprint_guard_envelope(clear_of_the_seam),
            clear_of_the_seam
        );
    }

    /// #828: a footprint of every longitude (a composite containing the
    /// pole) keeps the whole seam test viewport 170°..190°, the box
    /// 170,10,-170,20 unwrapped, including its columns past 187.2°, where
    /// the raw extent's perimeter walk used to clip it.
    #[test]
    fn footprint_guard_keeps_a_polar_footprint_across_the_seam() {
        let guard = footprint_guard_envelope([-180.0, 50.0, 180.0, 90.0]);
        let (width, height) = (256, 256);
        for view in [[170.0, 55.0, 190.0, 80.0], [-190.0, 55.0, -170.0, 80.0]] {
            for output in [OutputCrs::Wgs84, OutputCrs::WebMercator] {
                let (x_lo, x_hi, _, _) = output.footprint_pixel_window(view, guard, width, height);
                assert_eq!((x_lo, x_hi), (0, width - 1), "{output:?} {view:?}");
            }
        }
    }

    /// Minimal `OdimConfig` for `build_source` routing tests — only the
    /// fields the source resolver reads are meaningful; the rest are
    /// zero/`None`.
    pub(super) fn config_with(
        endpoint: Option<&str>,
        bucket: Option<&str>,
        prefix_pattern: Option<&str>,
        time_window: Option<&str>,
    ) -> ds_core::config::OdimConfig {
        ds_core::config::OdimConfig {
            filename_template: Some("%Y%m%dT%H%M_radar.h5".into()),
            filename_pattern: None,
            timestamp_format: None,
            parameter: Some("reflectivity".into()),
            unit: Some("dBZ".into()),
            nodata: None,
            gain: None,
            offset: None,
            poll_interval_secs: 30,
            max_files: None,
            endpoint: endpoint.map(Into::into),
            bucket: bucket.map(str::to_string),
            prefix_pattern: prefix_pattern.map(str::to_string),
            time_window: time_window.map(str::to_string),
            discovery: None,
            cadence_secs: None,
            resampling: Default::default(),
            prewarm_sweeps: 1,
            prewarm_quantities: None,
            max_sites: ds_core::config::DEFAULT_MAX_SITES,
            nod_key_pattern: None,
            forget_sites_after: None,
        }
    }

    /// The composite cache is **multi-entry**, not single-slot (#212):
    /// loading composite A, then B, then A again must serve A from the cache
    /// — the load of B must NOT evict A (and A's reload must not evict B).
    ///
    /// Proved by pointer identity: the global [`COMPOSITE_CACHE`] hands back
    /// the same `Arc` for a hit, so `Arc::ptr_eq` of the first and second load
    /// of the same key is true iff the entry survived the intervening load of
    /// the *other* key. The old single-slot cache would have re-decoded
    /// (yielding a fresh `Arc`, `!ptr_eq`) because B's load overwrote the one
    /// slot. Two distinct local paths (two copies of the committed DMI
    /// fixture under timestamped names) give two distinct cache keys; the
    /// unique tempdir path keeps them from colliding with any other test's
    /// global-cache entries.
    #[test]
    fn composite_cache_keeps_distinct_timesteps_resident() {
        let _held = hold_composite_cache_for_test();
        let dir = tempfile::tempdir().expect("create tempdir");
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/odim-dmi-fixture.h5")
            .canonicalize()
            .expect("fixture path canonicalises");
        // Two timesteps matching the template `%Y%m%dT%H%M_radar.h5`.
        let path_a = dir.path().join("20260120T1125_radar.h5");
        let path_b = dir.path().join("20260120T1130_radar.h5");
        std::fs::copy(&src, &path_a).expect("copy fixture A");
        std::fs::copy(&src, &path_b).expect("copy fixture B");

        let config = config_with(None, None, None, None);
        let engine = OdimEngine::new(
            "composite-cache-test",
            Some(dir.path().to_str().expect("utf8 fixture path")),
            &config,
        )
        .expect("OdimEngine::new succeeds over the two-timestep dir");

        let loc_a = Location::Local(path_a);
        let loc_b = Location::Local(path_b);

        let hits_before = composite_cache_metrics().hits;

        // A → B → A → B. With a multi-entry LRU both stay resident, so the
        // second load of each key is a hit returning the identical `Arc`.
        let a1 = engine.load_composite(&loc_a).expect("load A (1)");
        let b1 = engine.load_composite(&loc_b).expect("load B (1)");
        let a2 = engine.load_composite(&loc_a).expect("load A (2)");
        let b2 = engine.load_composite(&loc_b).expect("load B (2)");

        assert!(
            Arc::ptr_eq(&a1, &a2),
            "loading B must not evict A — A should be served from the cache"
        );
        assert!(
            Arc::ptr_eq(&b1, &b2),
            "reloading A must not evict B — B should be served from the cache"
        );
        // Same fixture ⇒ identical grid dims (sanity that both decoded).
        assert_eq!((a1.xsize, a1.ysize), (b1.xsize, b1.ysize));

        // Global hit counter only grows, so a `>=` delta is race-free under
        // parallel tests: our own reloads of A and B are at least two hits.
        let m = composite_cache_metrics();
        let (hits_after, bytes, cap) = (m.hits, m.bytes, m.capacity_bytes);
        assert!(
            hits_after >= hits_before + 2,
            "expected ≥2 composite-cache hits from the two reloads (before={hits_before}, after={hits_after})"
        );
        // Default cap is 1 GiB; both small DMI composites fit, so bytes > 0.
        assert!(cap > 0, "composite cache should report a positive capacity");
        assert!(
            bytes > 0,
            "two resident composites should report a positive resident weight"
        );
    }

    /// #1399: a request waiting for another's fetch of a composite waits no
    /// longer than its deadline, and an EDR position query answers that
    /// deadline rather than a gap for the timestep. The fetch still lands
    /// for the next request; without a deadline the waiter gets it.
    #[test]
    fn a_wait_for_another_composite_fetch_ends_at_the_deadline() {
        let _held = hold_composite_cache_for_test();
        use ds_core::edr_engine::EdrEngine;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().expect("create tempdir");
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/odim-dmi-fixture.h5");
        // The older of the two: the newer is the engine's seed composite.
        let older = dir.path().join("20260120T1125_radar.h5");
        std::fs::copy(&src, &older).expect("copy fixture");
        std::fs::copy(&src, dir.path().join("20260120T1130_radar.h5")).expect("copy fixture");
        let config = config_with(None, None, None, None);
        let engine = OdimEngine::new("composite-join-deadline", dir.path().to_str(), &config)
            .expect("OdimEngine::new");
        let location = Location::Local(older);
        let composite = engine.load_composite(&location).expect("loads");
        let key: Arc<str> = Arc::from(location.id().as_str());
        let [w, s, e, n] = engine.seed_spatial_extent;
        let point = format!("POINT({} {})", (w + e) / 2.0, (s + n) / 2.0);
        let time: DateTime<Utc> = "2026-01-20T11:25:00Z".parse().unwrap();
        // Another request's fetch of the composite, held until released.
        let fetch = |release: mpsc::Receiver<()>, started: mpsc::Sender<()>| {
            COMPOSITE_CACHE.get_or_insert_with(&key, || {
                started.send(()).unwrap();
                release.recv().unwrap();
                Ok::<_, DataServerError>(composite.clone())
            })
        };
        let within = |budget: Duration| {
            let start = Instant::now();
            (start, ds_core::deadline::enter(Some(start + budget)))
        };

        COMPOSITE_CACHE.remove(&key).expect("resident");
        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::channel();
            let (started_tx, started_rx) = mpsc::channel();
            let filler = scope.spawn(|| fetch(release_rx, started_tx));
            started_rx.recv().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            let (engine, location, point) = (&engine, &location, &point);
            scope.spawn(move || {
                let (start, deadline) = within(Duration::from_millis(200));
                let load = engine.load_composite(location).map(|_| ());
                let load_waited = start.elapsed();
                drop(deadline);
                let (start, _deadline) = within(Duration::from_millis(200));
                let query = engine
                    .query_position(point, Some((time, time)), None, None, None)
                    .map(|_| ());
                done_tx
                    .send((load, load_waited, query, start.elapsed()))
                    .unwrap();
            });
            let waited = done_rx.recv_timeout(Duration::from_secs(4));
            release_tx.send(()).unwrap();
            let (load, load_waited, query, query_waited) =
                waited.expect("a waiter waited past its deadline");
            assert!(
                matches!(load, Err(DataServerError::DeadlineExceeded)),
                "{load:?}"
            );
            assert!(
                matches!(query, Err(DataServerError::DeadlineExceeded)),
                "{query:?}"
            );
            for waited in [load_waited, query_waited] {
                assert!(waited >= Duration::from_millis(200), "{waited:?}");
            }
            assert!(filler.join().unwrap().is_ok());
        });
        let landed = engine.load_composite(&location).expect("the fetch landed");
        assert!(Arc::ptr_eq(&landed, &composite));

        COMPOSITE_CACHE.remove(&key).expect("resident");
        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::channel();
            let (started_tx, started_rx) = mpsc::channel();
            let filler = scope.spawn(|| fetch(release_rx, started_tx));
            started_rx.recv().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            let (engine, location) = (&engine, &location);
            scope.spawn(move || done_tx.send(engine.load_composite(location)).unwrap());
            assert!(
                done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "without a deadline the request waits for the fetch"
            );
            release_tx.send(()).unwrap();
            let waited = done_rx.recv().unwrap().expect("the fetched composite");
            assert!(Arc::ptr_eq(&waited, &composite));
            assert!(filler.join().unwrap().is_ok());
        });
    }

    #[test]
    fn combine_http_prefix_joins_base_and_pattern() {
        // URL path only (DWD-style flat directory) — no date pattern.
        assert_eq!(
            combine_http_prefix("weather/radar/composite/hx", None),
            "weather/radar/composite/hx"
        );
        // Base + date pattern: the strftime codes survive for per-date
        // expansion during the scan.
        assert_eq!(
            combine_http_prefix("radar", Some("%Y/%m/%d/COMP/")),
            "radar/%Y/%m/%d/COMP"
        );
        // Surrounding slashes on either side collapse to a single join.
        assert_eq!(
            combine_http_prefix("/radar/", Some("/%Y/%m/%d/")),
            "radar/%Y/%m/%d"
        );
        // Store-root URL (empty path) with a pattern yields the pattern alone.
        assert_eq!(combine_http_prefix("", Some("%Y/%m/%d/")), "%Y/%m/%d");
        // Store-root URL with no pattern is the empty (root) prefix.
        assert_eq!(combine_http_prefix("", None), "");
        // A whitespace-only / empty pattern is treated as absent.
        assert_eq!(combine_http_prefix("radar", Some("")), "radar");
    }

    /// An `http(s)://` `data_path` (no `endpoint`/`bucket`) resolves to a
    /// remote HTTP source, not a local directory — the core of #286.
    /// Building the store is lazy (no network), so this runs offline.
    #[test]
    fn build_source_routes_http_data_path_to_remote() {
        let config = config_with(None, None, None, None);
        let source = build_source(
            "http-test",
            Some("https://opendata.example.org/weather/radar/composite/hx/"),
            &config,
        )
        .expect("http data_path builds a remote source");

        match &source {
            Source::Remote {
                origin,
                prefix_pattern,
                ..
            } => {
                assert!(
                    matches!(origin, RemoteOrigin::Http { .. }),
                    "http data_path must select an HTTP origin"
                );
                // The URL path becomes the (flat) list prefix.
                assert_eq!(prefix_pattern, "weather/radar/composite/hx");
            }
            _ => panic!("http data_path (list mode) must be a Source::Remote"),
        }

        // The label names the HTTP URL, not an S3 bucket.
        let label = source_label(&source);
        assert!(
            label.starts_with("http https://opendata.example.org/"),
            "source_label should name the HTTP base URL, got `{label}`"
        );
    }

    /// URL schemes are case-insensitive (RFC 3986) — an uppercase
    /// `HTTPS://` `data_path` must still route to a remote source, not
    /// fall through to a `Source::Local` that errors as a missing
    /// directory.
    #[test]
    fn build_source_http_scheme_is_case_insensitive() {
        let config = config_with(None, None, None, None);
        let source = build_source("http-test", Some("HTTPS://host.example/radar/"), &config)
            .expect("uppercase https data_path builds a remote source");
        assert!(
            matches!(source, Source::Remote { .. }),
            "an HTTPS:// data_path must select a remote source"
        );
    }

    /// A `prefix_pattern` alongside an HTTP `data_path` is appended under
    /// the URL path so date partitioning still works on a listable store.
    #[test]
    fn build_source_http_appends_prefix_pattern() {
        let config = config_with(None, None, Some("%Y/%m/%d/"), Some("-PT2H"));
        let source = build_source("http-test", Some("https://host.example/radar/"), &config)
            .expect("http data_path with prefix_pattern builds a remote source");
        match source {
            Source::Remote {
                prefix_pattern,
                time_window,
                ..
            } => {
                assert_eq!(prefix_pattern, "radar/%Y/%m/%d");
                assert!(
                    time_window.is_some(),
                    "time_window must apply to an HTTP source"
                );
            }
            _ => panic!("expected a remote HTTP source"),
        }
    }

    /// `discovery = "template"` on an `http(s)://` source with a
    /// `filename_template` + `cadence_secs` builds a `TemplateHttp` source
    /// (the #287 listing-free probe), carrying the URL path as the base
    /// prefix and the template + cadence verbatim.
    #[test]
    fn build_source_template_mode_builds_template_http() {
        let mut config = config_with(None, None, None, Some("-PT2H"));
        config.filename_template = Some("composite_hx_%Y%m%d_%H%M-hd5".into());
        config.discovery = Some("template".into());
        config.cadence_secs = Some(300);

        let source = build_source(
            "dwd",
            Some("https://opendata.dwd.de/weather/radar/composite/hx/"),
            &config,
        )
        .expect("template-mode http source builds");
        match &source {
            Source::TemplateHttp { prober, .. } => {
                let prober = prober.lock().unwrap();
                let spec = prober.spec();
                assert_eq!(spec.base, "weather/radar/composite/hx");
                assert_eq!(spec.filename_template, "composite_hx_%Y%m%d_%H%M-hd5");
                assert_eq!(
                    spec.schedule,
                    Schedule::Cadence(chrono::Duration::seconds(300))
                );
                assert!(spec.time_window.is_some());
                // Radar composites are immutable once found.
                assert!(spec.immutable);
                assert_eq!(spec.settling, Settling::OnSight);
            }
            _ => panic!("discovery=template must build a TemplateHttp source"),
        }
        // The label flags the listing-free probe mode.
        assert!(
            source_label(&source).contains("template-probe"),
            "source_label should mark template-probe mode, got `{}`",
            source_label(&source)
        );
    }

    /// Template mode requires `cadence_secs` (> 0) and `filename_template`,
    /// only applies to HTTP, and rejects an unknown `discovery` value.
    #[test]
    fn build_source_template_mode_validation() {
        let http = "https://h.example/radar/";

        // Missing cadence.
        let mut c = config_with(None, None, None, None);
        c.filename_template = Some("c_%Y%m%d_%H%M.h5".into());
        c.discovery = Some("template".into());
        assert!(matches!(
            build_source("t", Some(http), &c),
            Err(EngineError::TemplateNeedsCadence)
        ));
        // cadence = 0 is also rejected.
        c.cadence_secs = Some(0);
        assert!(matches!(
            build_source("t", Some(http), &c),
            Err(EngineError::TemplateNeedsCadence)
        ));

        // Template form required — the `filename_pattern` form can't be inverted.
        let mut c = config_with(None, None, None, None);
        c.filename_template = None;
        c.filename_pattern = Some(r"^c-(?P<timestamp>\d{12})\.h5$".into());
        c.timestamp_format = Some("%Y%m%d%H%M".into());
        c.discovery = Some("template".into());
        c.cadence_secs = Some(300);
        assert!(matches!(
            build_source("t", Some(http), &c),
            Err(EngineError::TemplateNeedsFilenameTemplate)
        ));

        // Template mode only applies to HTTP — rejected on a local data_path.
        let mut c = config_with(None, None, None, None);
        c.filename_template = Some("c_%Y%m%d_%H%M.h5".into());
        c.discovery = Some("template".into());
        c.cadence_secs = Some(300);
        assert!(matches!(
            build_source("t", Some("/var/lib/radar"), &c),
            Err(EngineError::TemplateNeedsHttp)
        ));

        // Unknown discovery value is an explicit error.
        let mut c = config_with(None, None, None, None);
        c.discovery = Some("bogus".into());
        assert!(matches!(
            build_source("t", Some(http), &c),
            Err(EngineError::UnknownDiscovery { value }) if value == "bogus"
        ));
    }

    /// A plain (non-URL) `data_path` is still a local directory source.
    #[test]
    fn build_source_routes_plain_data_path_to_local() {
        let config = config_with(None, None, None, None);
        let source =
            build_source("local-test", Some("/var/lib/radar"), &config).expect("local source");
        assert!(matches!(source, Source::Local { .. }));
    }

    /// #193: a remote composite source counts the bytes it reads, the seed
    /// composite at construction and each composite a cache miss decodes,
    /// for `storage_bytes_read_total`; a cache hit reads nothing, and a
    /// local source reports none.
    #[test]
    fn remote_composites_count_the_bytes_they_read() {
        let _held = hold_composite_cache_for_test();
        let fixture = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/odim-dmi-fixture.h5"),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        // A prefix of its own: the composite cache is process-wide and keyed
        // by the object key, which another test's key must not match.
        let prefix = dir.path().join("storage-bytes-193");
        std::fs::create_dir(&prefix).unwrap();
        for name in ["20260120T1125_radar.h5", "20260120T1130_radar.h5"] {
            std::fs::write(prefix.join(name), &fixture).unwrap();
        }
        let (store, _) =
            ds_storage::build_store(dir.path().canonicalize().unwrap().to_str().unwrap()).unwrap();
        let config = config_with(None, None, None, None);
        let engine = OdimEngine::new_remote_for_test(
            "comp-bytes",
            store,
            "storage-bytes-193/",
            "reflectivity",
            "dBZ",
            &config,
        )
        .unwrap();
        assert_eq!(engine.collection_id(), "comp-bytes");
        let len = fixture.len() as u64;
        assert_eq!(engine.storage_bytes_read(), len, "the seed composite");

        let older = engine.catalog.load().first().unwrap().location.clone();
        engine.load_composite(&older).unwrap();
        assert_eq!(engine.storage_bytes_read(), 2 * len, "a cache miss");
        engine.load_composite(&older).unwrap();
        assert_eq!(engine.storage_bytes_read(), 2 * len, "a cache hit");

        let local = OdimEngine::new("comp-local", prefix.to_str(), &config).unwrap();
        assert_eq!(local.storage_bytes_read(), 0);
    }

    /// #1485: `raster_info_shared` is the catalog's snapshot: one `Arc`
    /// until a poll publishes a changed catalog, then a new one advertising
    /// its times, every other field the seed composite's and the config's.
    #[test]
    fn raster_info_is_the_catalogs_snapshot() {
        let fixture = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/odim-dmi-fixture.h5"),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str| std::fs::write(dir.path().join(name), &fixture).unwrap();
        write("20260120T1125_radar.h5");
        write("20260120T1130_radar.h5");
        let at = |hhmm: &str| -> DateTime<Utc> {
            format!("2026-01-20T{}:{}:00Z", &hhmm[..2], &hhmm[2..])
                .parse()
                .unwrap()
        };
        let config = config_with(None, None, None, None);
        let engine = OdimEngine::new("comp-snapshot-1485", dir.path().to_str(), &config).unwrap();

        let first = engine.raster_info_shared();
        assert!(Arc::ptr_eq(&first, &engine.raster_info_shared()));
        assert_eq!(first.times, [at("1125"), at("1130")]);
        assert_eq!(first.parameter, "reflectivity");
        assert_eq!(first.unit, "dBZ");
        assert_eq!(first.spatial_extent, Some(engine.seed_spatial_extent));
        assert_eq!(
            first.grid_size,
            Some([engine.seed_xsize, engine.seed_ysize])
        );
        assert!(first.parameters.is_empty() && first.vertical.is_none());
        assert!(first.layer_subtitle.is_none() && first.reference_times.is_empty());
        assert!(first.native_grid.is_some(), "the seed's grid (#1237)");
        assert_eq!(engine.raster_info().times, first.times, "a clone of it");

        engine.poll_once();
        assert!(
            Arc::ptr_eq(&first, &engine.raster_info_shared()),
            "a poll that finds the same files publishes nothing"
        );

        write("20260120T1135_radar.h5");
        engine.poll_once();
        let next = engine.raster_info_shared();
        assert!(!Arc::ptr_eq(&first, &next));
        assert!(Arc::ptr_eq(&next, &engine.catalog.load().raster_info));
        assert_eq!(next.times, [at("1125"), at("1130"), at("1135")]);
        assert_eq!(first.times.len(), 2, "a snapshot never changes");
        let without_times = |info: &RasterInfo| {
            format!(
                "{:?}",
                RasterInfo {
                    times: Vec::new(),
                    ..info.clone()
                }
            )
        };
        assert_eq!(without_times(&next), without_times(&first));
    }

    /// `shutdown()` called before `poll_loop()` ever starts must still
    /// cause the loop to exit on its first iteration. The full race
    /// coverage (this scenario plus wake-while-parked) lives with the
    /// shared handle in `ds-poll` (#481); this pins that the engine's
    /// loop shape — `while ticker.tick().await` — honours a pre-fired
    /// signal.
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_before_poll_loop_takes_effect() {
        let shutdown = Shutdown::new();
        shutdown.shutdown();

        // Hour-long period so a buggy flag check would have to hit the
        // 1-second timeout below instead of being rescued by the timer.
        let mut ticker = shutdown.ticker(Duration::from_secs(3600), FirstTick::Skip);
        let ticked = tokio::time::timeout(Duration::from_secs(1), ticker.tick())
            .await
            .expect("poll loop must exit on the first iteration when shutdown is pre-set");
        assert!(!ticked);
    }
}
