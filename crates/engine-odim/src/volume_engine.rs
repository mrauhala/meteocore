//! `MapEngine` impl backed by an ODIM_H5 polar-volume (PVOL) catalog.
//!
//! Where [`crate::engine::OdimEngine`] serves pre-projected 2-D `COMP`
//! composites, this engine serves **native polar volumes** — multi-
//! elevation, multi-moment radar data in spherical (range × azimuth)
//! coordinates — and resamples them into Cartesian raster tiles on the
//! fly.
//!
//! ## Collection model (per-site collections)
//!
//! A PVOL **source** is a local directory of `.h5` polar-volume files (or
//! an S3/HTTP prefix) spanning multiple radar **sites** and multiple
//! acquisition times. [`PolarVolumeEngine`] owns one source: it scans,
//! parses, caches, and polls — but it is *not* itself an OGC collection.
//!
//! Instead, the loader expands one source into **N per-site collections**
//! (one per ODIM `nod`), each served by a cheap [`PolarVolumeSiteView`]
//! over the engine's shared catalog. A site collection's parameters are
//! **bare quantities** (`DBZH`, `TH`, `VRADH`, `ZDR`, …) — the site is the
//! collection (its EDR location, its spatial/vertical extent), so it has
//! no business in the parameter name. This matches EDR (where the
//! parameter list is the quantity, never `<nod>:<quantity>`) and lets WMS
//! styling key off the bare quantity. WMS layer names are
//! `collection-id/parameter`; with a bare-quantity parameter the token
//! never contains the api-wms-significant `/`.
//!
//! ## Interim scope (Milestone 2)
//!
//! - Renders **only the lowest elevation sweep** (`sweeps[0]`) of each
//!   site. Higher sweeps are parsed but not exposed.
//! - **No mosaic / compositing** — each site is rendered independently.
//! - Treats the sweep range axis as **ground range**: a proper slant-
//!   range / 4⁄3-Earth ground-range correction is deferred. For a
//!   near-horizon lowest sweep the error is small; see [`polar_sample`].
//!
//! A background `poll_loop` re-scans the source every
//! `poll_interval_secs` and atomically swaps the catalog so new volume
//! files appear without an admin reload — mirroring `OdimEngine`.
//!
//! ## Sources
//!
//! A PVOL collection reads its `.h5` files from either a local
//! filesystem directory (`data_path`) or an S3/HTTP object store
//! (`endpoint` + `bucket` + `prefix_pattern`) — the same two-source
//! model as the COMP [`crate::engine::OdimEngine`]. An S3 source streams
//! FMI polar volumes straight out of the open-data bucket; a
//! `time_window` bounds both the date-partitioned prefixes scanned and
//! the timestamps kept.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_cache::plan::{CacheDemand, DemandSlot, Scope};
use ds_core::config::ResamplingMethod;
use ds_core::edr_engine::{EdrEngine, TrajectoryShape};
use ds_core::error::DataServerError;
use ds_core::feature::{
    parse_area_coords, parse_linestring_coords, parse_point_coords, Bbox, DatetimeInterval,
    Feature, FeaturePage, FeatureQuery, Geometry, PropertyValue,
};
use ds_core::feature_engine::FeatureEngine;
use ds_core::geo::geodetic_to_ecef;
use ds_core::map_engine::{
    LayerOverlay, MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues,
};
use ds_core::model::{
    CoverageResponse, DomainDescription, Location, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult, VerticalCoord,
};
use ds_core::resample::ProjectionGrid;
use ds_core::temp_files;
use ds_core::vertical::{VerticalDimension, VerticalKind};
use ds_core::volume::{
    CellProduct, CellQuery, VolumeEngine, VolumeInfo, VolumePoint, VolumePointCloud, VoxelGrid,
};
use ds_poll::{FirstTick, Shutdown};

use ds_storage::bytes::Bytes;
use ds_storage::discovery::{
    below_prefix, expand_prefix_for_range, expand_prefix_pattern, list_prefixes,
    validate_prefix_pattern, TimeWindow,
};
use ds_storage::{ObjectVersion, RangeRefusal, ReadAnswer};

use crate::catalog::MAX_REMOTE_FILE_SIZE;
use crate::engine::EngineError;
use crate::layout::{ReadPlan, SpanStorage};
use crate::pixel_cache::{MomentPixels, MomentRequest, PixelCache};
use crate::pvol::{read_polar_volume, PolarMoment, PolarVolume, Sweep};
use crate::quantities;
use crate::read_budget::{Budget, Permit, BUDGET as READ_BUDGET};
use crate::reader::{PixelClass, RawPixels, ReadError, VALUE_PRECISION};
use crate::scan_metrics::{ScanCounts, ScanMetrics};
use crate::sites::{
    is_url_safe_nod, sites_over_cap, CatalogRules, SiteSlot, SiteSlots, MAX_NOD_LEN,
};

/// Default lazy-pixel cache size (MB) when `MC_PVOL_PIXEL_CACHE_MB` is
/// unset. One shared budget bounds resident decoded pixels across every
/// PVOL collection, so the engine scales to a full radar network without
/// holding every sweep stack in RAM (#289).
pub(crate) const DEFAULT_PIXEL_CACHE_MB: u64 = 1024;

/// Process-global decoded-pixel LRU, shared by every PVOL collection so a
/// single byte-budget bounds resident pixels across the whole radar
/// network. Sized once from the environment on first use (#289):
/// `MC_PVOL_PIXEL_CACHE_MB`, else the default. `0` disables caching (every
/// sample re-reads — diagnostic only).
static PIXEL_CACHE: std::sync::LazyLock<PixelCache> = std::sync::LazyLock::new(|| {
    let (mb, source) = ds_cache::plan::env_size("MC_PVOL_PIXEL_CACHE_MB", DEFAULT_PIXEL_CACHE_MB);
    let cache = PixelCache::new(mb);
    cache.register(source);
    cache
});

/// Accessor for the global pixel cache, for tests to seed/inspect it.
#[cfg(test)]
pub(crate) fn pixel_cache() -> &'static PixelCache {
    &PIXEL_CACHE
}

/// Cumulative count of lazy pixel reads that failed (missing file or object,
/// HDF5 open or decode) and so degraded to a transparent / nodata sample
/// instead of real data. A deadline or transient storage failure fails the
/// request instead and is not counted here (#993). Before lazy loading a decode failure was a hard catalog
/// rejection at scan time; now the failure is per-request and otherwise
/// silent, so this counter (surfaced as `pvol_pixel_read_failures_total` in
/// `/metrics`) makes the degradation observable (PR #290 review).
static PIXEL_READ_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Cumulative lazy pixel reads that failed their request instead (#993,
/// #1046), by [`AbortReason`]: `pvol_pixel_read_aborts_total` in `/metrics`.
/// Without it a cut-off read shows only in the engine-agnostic render
/// deadline counter or as an EDR 504, and a storage failure only in the log.
static PIXEL_READ_ABORTS: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Why a pixel read failed its request (#1046).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// The request deadline passed first: during the read, or waiting for
    /// another request's load of the file.
    Deadline,
    /// The store failed in a way a retry can heal, or refused the file
    /// (401/403, a local file this process may not read).
    Storage,
}

impl AbortReason {
    pub const ALL: [Self; 2] = [Self::Deadline, Self::Storage];

    /// The `reason` label of `pvol_pixel_read_aborts_total`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deadline => "deadline",
            Self::Storage => "storage",
        }
    }
}

/// Count a pixel read that fails its request with `e` (#1046) and return it.
/// Call once per failed read, where the read's error becomes the request's.
fn aborted(e: DataServerError) -> DataServerError {
    let reason = match e {
        DataServerError::DeadlineExceeded => AbortReason::Deadline,
        _ => AbortReason::Storage,
    };
    PIXEL_READ_ABORTS[reason as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    e
}

/// Snapshot of the process-global PVOL pixel cache for `/metrics`.
/// `inserts` + `entries` make eviction pressure observable (#476):
/// evictions ≈ increase(inserts) − delta(entries).
pub struct PixelCacheMetrics {
    /// Standard hits/misses/bytes/capacity snapshot.
    pub cache: ds_cache::CacheMetrics,
    /// Cumulative inserts (request-time decodes, their background sibling
    /// decodes, cut-off reads finished in the background, and poll-time
    /// pre-warm).
    pub inserts: u64,
    /// Resident entry count.
    pub entries: u64,
    /// Cumulative failed lazy pixel reads (degraded to nodata).
    pub read_failures: u64,
    /// Cumulative lazy pixel reads that failed their request instead, in
    /// [`AbortReason::ALL`] order.
    pub read_aborts: [u64; 2],
}

/// Snapshot of the process-global PVOL pixel cache for `/metrics`.
pub fn pixel_cache_metrics() -> PixelCacheMetrics {
    PixelCacheMetrics {
        cache: PIXEL_CACHE.metrics(),
        inserts: PIXEL_CACHE.inserts(),
        entries: PIXEL_CACHE.len() as u64,
        read_failures: PIXEL_READ_FAILURES.load(std::sync::atomic::Ordering::Relaxed),
        read_aborts: AbortReason::ALL.map(|reason| {
            PIXEL_READ_ABORTS[reason as usize].load(std::sync::atomic::Ordering::Relaxed)
        }),
    }
}

/// Resize the PVOL pixel cache to `bytes` in place, keeping the moments
/// that fit (#1311). Its size comes from the environment, which cannot
/// change without a restart: nothing calls this on reload yet.
///
/// Returns the capacity applied: a shrink stops where the cache's shards
/// still hold 32 entries each, and a growth from 0 takes `quick_cache`'s
/// default hot share ([`ds_cache::ByteBoundedCache::set_capacity`]).
pub fn resize_pixel_cache(bytes: u64) -> u64 {
    PIXEL_CACHE.set_capacity(bytes)
}

/// Default resampled voxel-grid cache size (MB) when
/// `MC_PVOL_VOXEL_GRID_CACHE_MB` is unset. A grid is `4 B × cells` (≈ 8.5 MB
/// `low`, 21 MB `med`, 47 MB `high`), and the 3D Tiles mesh products
/// (isosurface, echo-top, voxels) all re-mesh the *same* grid per
/// `(volume, quantity, dims)` — without this cache every representation,
/// threshold change, and animation frame repeats the multi-million-cell polar
/// resample. 512 MB holds ~24 `med` grids — roughly one animation window.
///
/// Memory-hygiene note: entries for volumes retired by `max_files` /
/// `time_window` are only reclaimed by LRU pressure (the key has no
/// age, and a file rewritten in place gets a new key). On a long-running
/// deployment, bound the source's retention (`max_files` / `time_window`) so
/// retired-volume grids cycle out instead of crowding the budget.
const DEFAULT_VOXEL_GRID_CACHE_MB: u64 = 512;

/// Cache key: source-qualified, versioned volume file id (see
/// [`pixel_cache_id`]) + quantity + resolved grid dims.
type VoxelGridKey = (Arc<str>, Arc<str>, [usize; 3]);

/// Cached resample result: the shared grid plus its echo-cell count (the
/// caller's empty ⇒ 404 decision), so a no-echo volume's 404 is cheap too.
type VoxelGridEntry = (Arc<VoxelGrid>, usize);

/// Byte-weights each entry by its `f32` cell payload (plus key overhead).
fn weigh_voxel_grid(key: &VoxelGridKey, val: &VoxelGridEntry) -> u64 {
    (val.0.values.len() * 4) as u64 + key.0.len() as u64 + key.1.len() as u64 + 256
}

/// Process-global LRU of resampled cylindrical voxel grids, shared across
/// every PVOL collection (keys are source-qualified). Sized once from the
/// environment on first use; `0` disables (every read resamples). Item
/// slots are estimated at one `med` (21 MB) grid each.
static VOXEL_GRID_CACHE: std::sync::LazyLock<
    ds_cache::ByteBoundedCache<VoxelGridKey, VoxelGridEntry>,
> = std::sync::LazyLock::new(|| {
    let (bytes, source) =
        ds_cache::plan::env_bytes("MC_PVOL_VOXEL_GRID_CACHE_MB", DEFAULT_VOXEL_GRID_CACHE_MB);
    ds_cache::ByteBoundedCache::new(bytes, 21 * 1024 * 1024, weigh_voxel_grid)
        .with_ghosts()
        .registered(
            "pvol_voxel_grid_cache",
            ds_cache::plan::Scope::Engine("odim-volume"),
            source,
        )
});

/// Snapshot of the process-global voxel-grid cache for `/metrics`.
pub fn voxel_grid_cache_metrics() -> ds_cache::CacheMetrics {
    VOXEL_GRID_CACHE.metrics()
}

/// Resize the voxel-grid cache to `bytes` in place, keeping the grids that
/// fit (#1311). Its size comes from the environment, which cannot change
/// without a restart: nothing calls this on reload yet.
///
/// Returns the capacity applied: a shrink stops where the cache's shards
/// still hold 32 entries each, and a growth from 0 takes `quick_cache`'s
/// default hot share ([`ds_cache::ByteBoundedCache::set_capacity`]).
pub fn resize_voxel_grid_cache(bytes: u64) -> u64 {
    VOXEL_GRID_CACHE.set_capacity(bytes)
}

/// Days of date-partitioned prefixes to scan when an S3 source has no
/// `time_window`. Two days covers the just-after-midnight case where
/// the recent tail still straddles yesterday's partition. Mirrors
/// `OdimEngine`'s constant of the same name.
const DEFAULT_SCAN_DAYS: u32 = 2;

/// How much of a remote source a scan downloads + parses.
///
/// PVOL metadata (site, sweep geometry, parameters) lives *inside* each
/// HDF5 file, so — unlike the COMP engine, which catalogs from filenames
/// and downloads only a seed — building the catalog means fetching and
/// parsing every volume. Over a whole-network S3 bucket with a multi-hour
/// `time_window` that is hundreds of multi-MB files, which made the
/// startup scan in [`PolarVolumeEngine::new`] take minutes before the HTTP
/// listener could bind.
///
/// [`ScanDepth::Bootstrap`] fixes that: the construction scan fetches only
/// the **newest volume per site** — enough to discover every active radar
/// and seed its metadata (which [`derive_site_meta`] derives from the
/// *latest* volume per site anyway) — and the background [`poll_loop`]
/// (already non-blocking, on the dedicated poll runtime) fills the full
/// `time_window` history on its first tick.
///
/// "Newest per site" (not "the latest N timestamp slots") is deliberate:
/// producer uploads are staggered, so the freshest slots are the *least*
/// complete — sampling them under-discovers radars whose newest upload
/// lags. Grouping by [`stream_key`] (the filename with its timestamp
/// masked) and keeping the latest per group fetches one file per radar —
/// the theoretical minimum — and can't miss an active site.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScanDepth {
    /// Newest volume per site only — fast startup; used by `new`.
    Bootstrap,
    /// Every in-window volume — used by the background poll.
    Full,
}

/// Mean Earth radius (metres) used by the geodesic helper. A sphere is
/// the right model here: radar ground range is itself a spherical
/// approximation, and the per-pixel error of WGS84-vs-sphere at radar
/// ranges (≤ ~250 km) is far below one output pixel.
const EARTH_RADIUS_M: f64 = 6_371_000.0;

// ---------------------------------------------------------------------------
// Geodesic helper
// ---------------------------------------------------------------------------

/// Ground distance (metres) and initial bearing (degrees, 0° = north,
/// clockwise) from `(lon0, lat0)` to `(lon1, lat1)` on a sphere of
/// radius [`EARTH_RADIUS_M`].
///
/// Distance is the haversine great-circle distance; bearing is the
/// standard initial-bearing (forward azimuth) formula, normalised to
/// `[0, 360)`. All inputs are degrees.
///
/// Kept as a small standalone function so it can be unit-tested in
/// isolation — the polar→Cartesian resampler's correctness hinges on
/// it.
pub fn ground_distance_bearing(lon0: f64, lat0: f64, lon1: f64, lat1: f64) -> (f64, f64) {
    ground_distance_bearing_from(&OriginTrig::new(lon0, lat0), lon1, lat1)
}

/// Precomputed trig for a fixed origin (e.g. a radar antenna), so a
/// per-output-pixel sampling loop doesn't recompute the origin's
/// `to_radians`/`sin`/`cos(lat)` for every pixel — a whole-sweep render shares
/// one origin across millions of pixels. Down-payment on #268.
#[derive(Clone, Copy)]
struct OriginTrig {
    lon0: f64,
    lat0: f64,
    sin_lat0: f64,
    cos_lat0: f64,
}

impl OriginTrig {
    fn new(lon0: f64, lat0: f64) -> Self {
        let lat0_r = lat0.to_radians();
        Self {
            lon0,
            lat0,
            sin_lat0: lat0_r.sin(),
            cos_lat0: lat0_r.cos(),
        }
    }
}

/// [`ground_distance_bearing`] with the origin's trig hoisted out of the
/// per-pixel hot loop. **Bit-identical** to the inline form: the origin's
/// `sin`/`cos(lat0)` are precomputed, and `cos(lat1)` is reused within the call
/// rather than recomputed three times. Trims ~3–4 transcendentals per output
/// pixel; the full coarse ENU-offset `ProjectionGrid` that removes the rest of
/// the per-pixel geometry is tracked in #268.
fn ground_distance_bearing_from(origin: &OriginTrig, lon1: f64, lat1: f64) -> (f64, f64) {
    let lat1_r = lat1.to_radians();
    let cos_lat1 = lat1_r.cos();
    let dlat = (lat1 - origin.lat0).to_radians();
    let dlon = (lon1 - origin.lon0).to_radians();

    // Haversine great-circle distance.
    let a = (dlat / 2.0).sin().powi(2) + origin.cos_lat0 * cos_lat1 * (dlon / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().clamp(0.0, 1.0).asin();
    let distance = EARTH_RADIUS_M * c;

    // Initial bearing (forward azimuth): atan2 of the east/north
    // components of the great-circle tangent at the start point.
    let y = dlon.sin() * cos_lat1;
    let x = origin.cos_lat0 * lat1_r.sin() - origin.sin_lat0 * cos_lat1 * dlon.cos();
    let bearing = y.atan2(x).to_degrees().rem_euclid(360.0);

    (distance, bearing)
}

/// Forward great-circle destination point: starting at `(lon0, lat0)`
/// (degrees), travel `distance_m` along bearing `bearing_deg` and return
/// the destination `(lon, lat)` (degrees). Used for path resampling
/// along a LINESTRING segment.
pub fn destination_point(lon0: f64, lat0: f64, distance_m: f64, bearing_deg: f64) -> (f64, f64) {
    let ang = distance_m / EARTH_RADIUS_M;
    let lat0_r = lat0.to_radians();
    let lon0_r = lon0.to_radians();
    let brg = bearing_deg.to_radians();
    let sin_lat = lat0_r.sin() * ang.cos() + lat0_r.cos() * ang.sin() * brg.cos();
    let lat = sin_lat.asin();
    let y = brg.sin() * ang.sin() * lat0_r.cos();
    let x = ang.cos() - lat0_r.sin() * sin_lat;
    // Normalise longitude into (−180, 180]: a path starting near ±180°
    // can otherwise return a lon outside that range, which would leak
    // into the CoverageJSON `Section` nodes verbatim.
    let lon = lon0_r + y.atan2(x);
    let lon_deg = (lon.to_degrees() + 540.0).rem_euclid(360.0) - 180.0;
    (lon_deg, lat.to_degrees())
}

// ---------------------------------------------------------------------------
// 4/3-Earth beam geometry (cross-section path)
// ---------------------------------------------------------------------------
//
// The standard radar-meteorology "effective Earth" model: treat the
// atmosphere's average refractivity gradient as if the Earth's radius
// were 4/3 of its true value, then trace beams as straight lines through
// that fictitious sphere. Forward and inverse maps come from Doviak &
// Zrnić (1993), §2.2.3 — used by the cross-section sampler to translate
// between the polar sweep coordinate (slant range, elevation angle) and
// the human-meaningful display coordinate (ground distance from radar,
// height above antenna).
//
// This is *only* used by the new `query_trajectory` cross-section path.
// The legacy `sample_sweep_moment` (used by position/area queries) and
// `polar_sample` (used by Map/WMS) stay on their ground-range interim —
// migrating those is a separate ticket.

// The 4/3-Earth beam model lives in `ds_core::geo` (#642): the nowcast's
// per-cell beam geometry and this sampler must use one formula.
pub(crate) use ds_core::geo::{slant_to_ground_height, FOUR_THIRDS_EARTH_M};

/// Inverse: `(ground_distance_m, height_above_antenna_m)` →
/// `(slant_range_m, elevation_angle_deg)`. Closed-form companion to
/// [`slant_to_ground_height`]; the algebra is in Doviak & Zrnić (1993)
/// §2.2.3 / Rinehart (2004) §3.5.
///
/// Given target point `(s, h)` on the effective-Earth sphere, parametrise
/// the antenna at radius `R'` and the target at radius `R' + h` separated
/// by the central angle `θ = s / R'`. Then by the law of cosines:
///
/// `r² = R'² + (R'+h)² − 2·R'·(R'+h)·cos(θ)`
///
/// and the elevation angle measured from the local horizontal at the
/// antenna is:
///
/// `el = atan2((R'+h)·cos(θ) − R', (R'+h)·sin(θ))`
pub(crate) fn ground_height_to_slant(
    ground_distance_m: f64,
    height_above_antenna_m: f64,
) -> (f64, f64) {
    let s = ground_distance_m;
    let h = height_above_antenna_m;
    let rp = FOUR_THIRDS_EARTH_M;
    let rh = rp + h;
    let theta = s / rp;
    let (sin_th, cos_th) = theta.sin_cos();
    let r = (rp * rp + rh * rh - 2.0 * rp * rh * cos_th).sqrt().max(0.0);
    let el = (rh * cos_th - rp).atan2(rh * sin_th);
    (r, el.to_degrees())
}

// ---------------------------------------------------------------------------
// Source
// ---------------------------------------------------------------------------

/// Where a [`PolarVolumeEngine`] reads PVOL `.h5` files from.
///
/// Mirrors [`crate::engine::OdimEngine`]'s `Source` exactly: a local
/// filesystem directory or an S3/HTTP object store.
#[derive(Clone)]
pub(crate) enum Source {
    /// A local filesystem directory, scanned with `read_dir`.
    /// `time_window`, when set, bounds which volumes are retained
    /// (relative to now at each scan) — the local analogue of the
    /// remote arm's timestamp filter (#465).
    Local {
        data_dir: PathBuf,
        time_window: Option<TimeWindow>,
    },
    /// An S3/HTTP object store. `prefix_pattern` may carry strftime
    /// codes (e.g. `%Y/%m/%d/fivih/`); it is expanded per UTC date on
    /// every scan so the listing stays current across day boundaries.
    /// `time_window`, when set, bounds both the dates expanded and the
    /// timestamps kept. `endpoint` / `bucket` are retained for
    /// diagnostics so log and error messages can name the store.
    Remote {
        store: ds_storage::DataStore,
        endpoint: String,
        bucket: String,
        prefix_pattern: String,
        time_window: Option<TimeWindow>,
    },
}

/// Stable file-identity for the parse cache.
///
/// The cache must **not** key on `PathBuf`: an S3/HTTP object key is
/// not a filesystem path — keys always use `/` regardless of host OS,
/// so round-tripping a key through `PathBuf` would corrupt it on a
/// platform with a different separator (the deliberate choice made in
/// `catalog::Location`). A plain `String` identity — the path string
/// for local files, the object key for remote ones — sidesteps that.
type FileId = String;

/// A [`PolarVolumeEngine`]'s parse cache and what its scans did (#193).
#[derive(Default)]
pub(crate) struct ParseCache {
    /// Metadata-only volumes keyed by file identity: exactly the catalog's,
    /// sharing its `Arc`s ([`derive_catalog`] drops the rest).
    pub(crate) volumes: Mutex<HashMap<FileId, Arc<PolarVolume>>>,
    /// The volumes the last scan listed, or could not list, and left out of
    /// the catalog (#1398): what the next scan ranks them by without reading
    /// them again. About
    /// 300 B each, where a parsed volume's metadata is about 400 B per moment
    /// (160 moments in an FMI volume): why they do not simply stay in `volumes`.
    left_out: Mutex<HashMap<FileId, LeftOut>>,
    /// The sites that hold a place in the source's cap (#1619).
    pub(crate) sites: SiteSlots,
    /// Bumped by [`scan_source`] and [`build_catalog`].
    pub(crate) counts: ScanCounts,
}

/// What a scan keeps of a volume it read and left out of the catalog
/// (`max_files`, `max_sites`, a time outside `time_window` its name did not
/// show, or a `NOD` its key does not confirm). A
/// volume's site and time are inside the file, so without this every scan
/// would read the file again to find it does not belong (#1398).
#[derive(Debug)]
struct LeftOut {
    /// The radar it belongs to.
    nod: String,
    /// The volume's own time, which ranks it.
    time: DateTime<Utc>,
    /// The file as it was listed when read ([`PolarVolume::version`]). `None`
    /// only for a volume that did not come through a scan.
    version: Option<ObjectVersion>,
    /// Its [`PolarVolume::revision`], which it has again if it returns.
    revision: u64,
}

impl LeftOut {
    fn of(nod: &str, entry: &VolumeEntry) -> Self {
        LeftOut {
            nod: nod.to_string(),
            time: entry.volume.time,
            version: entry.volume.version.clone(),
            revision: entry.volume.revision,
        }
    }

    /// Whether a file listed as `listed` can still be the one this describes.
    /// A file rewritten under its name is another volume: a source reusing
    /// fixed names would otherwise freeze.
    fn is_still(&self, listed: &ObjectVersion) -> bool {
        self.version
            .as_ref()
            .is_none_or(|read| read.matches(listed))
    }
}

impl ds_core::heap::HeapSize for LeftOut {
    fn heap_size(&self) -> usize {
        self.nod.heap_size() + self.version.as_ref().map_or(0, |v| v.e_tag.heap_size())
    }
}

/// An inclusive `(start, end)` UTC time range — a parsed `time_window`
/// resolved against "now".
type TimeRange = (DateTime<Utc>, DateTime<Utc>);

/// Resolve the engine's [`Source`] from config. `endpoint` + `bucket`
/// select an S3 source; their absence falls back to the local
/// `data_path`. Setting exactly one of `endpoint` / `bucket` is a
/// configuration error rather than a silent fallback. Mirrors
/// `OdimEngine`'s `build_source`.
fn build_source(
    collection_id: &str,
    data_path: Option<&str>,
    config: &ds_core::config::OdimConfig,
) -> Result<Source, EngineError> {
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
                "[{collection_id}] PVOL S3 source: endpoint={} bucket={bucket} \
                 prefix='{prefix_pattern}'",
                ds_core::redact::url(endpoint)
            );
            Ok(Source::Remote {
                store,
                endpoint: endpoint.to_string(),
                bucket: bucket.to_string(),
                prefix_pattern,
                time_window,
            })
        }
        (None, None) => {
            let data_path = data_path.ok_or(EngineError::NoSource)?;
            let time_window = match &config.time_window {
                Some(s) => Some(TimeWindow::parse(s)?),
                None => None,
            };
            Ok(Source::Local {
                data_dir: PathBuf::from(data_path),
                time_window,
            })
        }
        _ => Err(EngineError::IncompleteS3Config),
    }
}

/// Human-readable description of a [`Source`] for log / error
/// messages.
fn source_label(source: &Source) -> String {
    match source {
        Source::Local { data_dir, .. } => data_dir.display().to_string(),
        Source::Remote {
            endpoint,
            bucket,
            prefix_pattern,
            ..
        } => format!(
            "s3 {}/{bucket}/{prefix_pattern}",
            ds_core::redact::url(endpoint)
        ),
    }
}

/// Globally-unique [`PIXEL_CACHE`] id for one version of a volume file. A
/// `Local` id is already an absolute path (unique); a remote object key is
/// unique only *within its bucket*, so a remote id is qualified with
/// `endpoint`+`bucket`. Without this, two S3-backed PVOL sources with the same
/// key layout but different buckets collide in the process-global cache and
/// silently serve each other's pixels (PR #290 review). The bare `file_id` is
/// still used as the object path for the fetch itself.
///
/// `version` is the volume's [`PolarVolume::version`] (#294): a file rewritten
/// in place gets another id, so neither the old file's arrays nor its
/// known-bad moments answer for the new one. It comes from the listing, not
/// from this process, so an unchanged file keeps its id over a reload. `None`
/// (a volume no scan listed) leaves the id without one.
pub(crate) fn pixel_cache_id<'a>(
    source: &Source,
    file_id: &'a str,
    version: Option<&ObjectVersion>,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let mut id = match source {
        Source::Local { .. } => Cow::Borrowed(file_id),
        Source::Remote {
            endpoint, bucket, ..
        } => Cow::Owned(format!("{endpoint}\u{1f}{bucket}\u{1f}{file_id}")),
    };
    if let Some(version) = version {
        use std::fmt::Write as _;
        let modified = version
            .last_modified
            .map_or((0, 0), |at| (at.timestamp(), at.timestamp_subsec_nanos()));
        let e_tag = version.e_tag.as_deref().unwrap_or_default();
        // Writing to a `String` cannot fail.
        let _ = write!(
            id.to_mut(),
            "\u{1f}{}\u{1f}{}.{:09}\u{1f}{e_tag}",
            version.size,
            modified.0,
            modified.1
        );
    }
    id
}

/// [`PolarVolume::revision`] of a file rewritten as `version`: never 0.
fn revision_of(version: &ObjectVersion) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (version.size, version.last_modified, &version.e_tag).hash(&mut hasher);
    hasher.finish().max(1)
}

/// Capture the current runtime handle for the lazy pixel fetch. Call ONLY
/// from a `spawn_blocking` context (`get_raster_tile` / `query_trajectory`),
/// where `handle.block_on` is valid and `block_in_place` would panic; the
/// dedicated EDR runtime worker paths pass `None` instead. Uses `try_current` (not
/// `current`) so unit tests that invoke the trait methods outside any runtime
/// — always with a `Local` source that ignores the handle — don't panic.
pub(crate) fn spawn_blocking_pixel_handle() -> Option<tokio::runtime::Handle> {
    tokio::runtime::Handle::try_current().ok()
}

/// Why a lazy pixel read produced no array (#993).
#[derive(Debug)]
enum PixelReadError {
    /// The data itself is unusable: the file or object is gone, or its HDF5
    /// does not open or decode. Negatively cached (`PixelCache::mark_bad`)
    /// and sampled as nodata, so a per-cell loop does not storm the store.
    Bad(String),
    /// The request ran out of time, or the store failed in a way a retry can
    /// heal (network, timeout, 5xx). Never negatively cached and never turned
    /// into nodata: the request fails, so no cache keeps an empty tile for it
    /// and the next request reads again. Always `DeadlineExceeded` or
    /// `ResourceExhausted`, which every API answers with 503/504.
    Abort(DataServerError),
}

impl PixelReadError {
    /// Classify a storage-bridge error. A refusal never reaches here (the
    /// `_or_refusal` reads answer a missing or forbidden object as data), so
    /// every error is one a retry can heal: the deadline stays itself,
    /// anything else is the transient `ResourceExhausted` with the detail
    /// logged, not sent to the client.
    fn from_storage(file_id: &str, e: DataServerError) -> Self {
        match e {
            e @ (DataServerError::DeadlineExceeded | DataServerError::ResourceExhausted) => {
                PixelReadError::Abort(e)
            }
            e => {
                tracing::warn!("PVOL pixel fetch of `{file_id}` failed, retryable: {e}");
                PixelReadError::Abort(DataServerError::ResourceExhausted)
            }
        }
    }
}

/// How long a volume file the store refused stays refused (#1046): reads of
/// it meanwhile fail at once, with no request to the store and no log line.
/// A refusal is the credentials' or the deployment's, not the data's, so it
/// is never bad data (no nodata a tile cache would keep) and is asked again
/// once this passes, when the cause may be fixed.
const REFUSAL_RETRY_AFTER: Duration = Duration::from_secs(60);

/// A read of the volume file `cache_id` the store refused for good (#1046):
/// remembered for [`REFUSAL_RETRY_AFTER`], logged once per period, and the
/// request's `ResourceExhausted` (503), as a storage failure is.
fn refused(cache_id: &str, file_id: &str, why: impl std::fmt::Display) -> PixelReadError {
    if PIXEL_CACHE.refuse(cache_id, std::time::Instant::now() + REFUSAL_RETRY_AFTER) {
        tracing::warn!(
            "PVOL pixel read of `{file_id}` refused ({why}); its reads fail for the next {}s",
            REFUSAL_RETRY_AFTER.as_secs()
        );
    }
    PixelReadError::Abort(DataServerError::ResourceExhausted)
}

/// Fail at once a read of a file the store refused within the last
/// [`REFUSAL_RETRY_AFTER`] (#1046), without asking the store again.
fn check_refusal(cache_id: &str) -> Result<(), PixelReadError> {
    match PIXEL_CACHE.is_refused(cache_id) {
        true => Err(PixelReadError::Abort(DataServerError::ResourceExhausted)),
        false => Ok(()),
    }
}

/// Per-file count of volume file downloads started: [`fetch_file_bytes`]
/// reads of its own, and the shared remote reads a request starts rather
/// than joins ([`RemoteRead::start`]); and of those a walk started ahead
/// (`Pixels::start_read`). Tests pin with them how many times a volume file
/// is downloaded (#994, #1127) and that a walk read it ahead (#999). Reads
/// of byte ranges ([`fetch_spans`], #1047, and a walk's ranged read ahead,
/// #1261) are counted apart, with their bytes.
#[cfg(test)]
mod file_fetches {
    use std::collections::HashMap;
    use std::sync::Mutex;

    type Counts = Mutex<Option<HashMap<String, usize>>>;

    static FETCHES: Counts = Mutex::new(None);
    static AHEAD: Counts = Mutex::new(None);
    static RANGED: Counts = Mutex::new(None);
    static RANGED_BYTES: Counts = Mutex::new(None);

    fn bump(counts: &Counts, file_id: &str) {
        let mut counts = counts.lock().unwrap_or_else(|e| e.into_inner());
        *counts
            .get_or_insert_with(HashMap::new)
            .entry(file_id.to_owned())
            .or_default() += 1;
    }

    fn get(counts: &Counts, file_id: &str) -> usize {
        counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|counts| counts.get(file_id).copied())
            .unwrap_or(0)
    }

    pub(super) fn record(file_id: &str) {
        bump(&FETCHES, file_id);
    }

    /// A download a walk started ahead of reaching the file, already
    /// counted as a fetch, or as a ranged read when it reads byte ranges.
    pub(super) fn record_ahead(file_id: &str) {
        bump(&AHEAD, file_id);
    }

    pub(super) fn count(file_id: &str) -> usize {
        get(&FETCHES, file_id)
    }

    /// A read of a file's byte ranges (#1047), not counted as a fetch.
    pub(super) fn record_ranged(file_id: &str, bytes: u64) {
        bump(&RANGED, file_id);
        let mut counts = RANGED_BYTES.lock().unwrap_or_else(|e| e.into_inner());
        *counts
            .get_or_insert_with(HashMap::new)
            .entry(file_id.to_owned())
            .or_default() += bytes as usize;
    }

    pub(super) fn ranged(file_id: &str) -> usize {
        get(&RANGED, file_id)
    }

    pub(super) fn ranged_bytes(file_id: &str) -> usize {
        get(&RANGED_BYTES, file_id)
    }

    pub(super) fn ahead(file_id: &str) -> usize {
        get(&AHEAD, file_id)
    }
}

/// Re-fetch one volume file's raw bytes by its [`FileId`] — a local path
/// read or an S3 `get`. Used by the lazy pixel reader on a cache miss.
///
/// A remote file is read as a [`RemoteRead`] on the runtime
/// [`shared_read_runtime`] picks, so the miss joins another request's
/// download of the file, or registers its own for others to join (#1127).
/// On a thread with no multi-thread runtime it is read in place, unshared,
/// and `handle` picks the async→sync bridge by the caller's runtime context
/// (see [`Pixels::handle`]): `Some(handle)` drives the fetch via
/// `handle.block_on` (valid on a `spawn_blocking` pool thread, where
/// `block_in_place` *panics*); `None` uses the plain `DataStore::get_opt`,
/// whose `block_in_place` is valid on a multi-thread runtime worker. A local
/// read never touches a runtime, so the handle is irrelevant there.
///
/// A missing file or object is [`PixelReadError::Bad`]; a deadline or any
/// other storage failure is [`PixelReadError::Abort`] (#993), and so is a
/// refusal, which is remembered ([`refused`], #1046). A shared read the
/// deadline cuts off is finished on `finish`'s runtime ([`RemoteRead::wait`]).
///
/// `cache_id` is the file's [`pixel_cache_id`].
///
/// The shared read comes back with the bytes: hold it until they are
/// decoded, so that a request needing the file meanwhile joins it.
fn fetch_file_bytes<'a>(
    source: &'a Source,
    cache_id: &str,
    file_id: &'a str,
    handle: Option<&tokio::runtime::Handle>,
    finish: Finish<'_>,
) -> Result<(Bytes, Option<RemoteRead<'a>>), PixelReadError> {
    check_refusal(cache_id)?;
    match source {
        Source::Local { .. } => {
            #[cfg(test)]
            file_fetches::record(file_id);
            let bytes = std::fs::read(file_id)
                .map(Bytes::from)
                .map_err(|e| local_read_error(cache_id, file_id, e))?;
            Ok((bytes, None))
        }
        Source::Remote { store, .. } => {
            if let Some(runtime) = shared_read_runtime(handle) {
                let mut read = RemoteRead::start(store, cache_id.to_owned(), file_id, runtime);
                return Ok((read.wait(handle, finish)?, Some(read)));
            }
            #[cfg(test)]
            file_fetches::record(file_id);
            use ds_storage::object_store::path::Path as ObjectPath;
            let object = ObjectPath::from(file_id);
            let cap = Some(MAX_REMOTE_FILE_SIZE);
            let bytes = match handle {
                Some(h) => store.get_or_refusal_on(&object, cap, h),
                None => store.get_or_refusal(&object, cap),
            };
            Ok((classify_remote_read(cache_id, file_id, bytes)?, None))
        }
    }
}

/// A failed read of a local volume file as the pixel reader sees it (#993):
/// a missing file is unusable data; a file this process may not read, or a
/// directory, is refused for good (#1046); any other failure is the
/// request's.
fn local_read_error(cache_id: &str, file_id: &str, e: std::io::Error) -> PixelReadError {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => PixelReadError::Bad(format!("read `{file_id}`: {e}")),
        ErrorKind::PermissionDenied | ErrorKind::IsADirectory | ErrorKind::NotADirectory => {
            refused(cache_id, file_id, e)
        }
        _ => PixelReadError::from_storage(file_id, DataServerError::Io(e)),
    }
}

/// Read the byte ranges `plan` names of one volume file: the cold-miss read
/// of moments whose spans a scan recorded (#1047). A local file is read
/// range by range; a remote object with a GET per range, all at once
/// (`DataStore::start_get_ranges_or_refusal`), never one GET per chunk.
/// `Ok(None)` when the file no longer matches the scan that recorded the
/// spans (another length, a range that comes back short): the caller then
/// reads the whole file.
///
/// Classified as the whole-file read is (#993, #1046): a missing file or
/// object is [`PixelReadError::Bad`], a deadline, a refusal or any other
/// storage failure [`PixelReadError::Abort`]. A remote read runs as a task
/// on [`shared_read_runtime`], so one the deadline cuts off is finished on
/// `finish`'s runtime ([`finish_in_background`]); on a thread with no
/// multi-thread runtime it is read in place, `handle` picking the
/// async→sync bridge as for [`fetch_file_bytes`]'s unshared read.
fn fetch_spans(
    source: &Source,
    cache_id: &str,
    file_id: &str,
    plan: &ReadPlan,
    handle: Option<&tokio::runtime::Handle>,
    finish: Finish<'_>,
) -> Result<Option<Arc<SpanStorage>>, PixelReadError> {
    check_refusal(cache_id)?;
    #[cfg(test)]
    file_fetches::record_ranged(file_id, plan.bytes());
    match source {
        Source::Local { .. } => Ok(span_storage(
            file_id,
            plan,
            read_local_ranges(cache_id, file_id, plan)?,
        )),
        Source::Remote { store, .. } => {
            let object = ds_storage::object_store::path::Path::from(file_id);
            let ranges = object_ranges(plan);
            let read = match shared_read_runtime(handle) {
                Some(runtime) => {
                    let read = store.start_get_ranges_or_refusal(&object, &ranges, &runtime);
                    let got = read.wait(handle);
                    if matches!(got, Err(DataServerError::DeadlineExceeded)) {
                        let plan = plan.clone();
                        finish.hand_off(cache_id, Unfinished::Ranges { plan, read });
                    }
                    got
                }
                None => match handle {
                    Some(h) => store.get_ranges_or_refusal_on(&object, &ranges, h),
                    None => store.get_ranges_or_refusal(&object, &ranges),
                },
            };
            classify_ranged_read(cache_id, file_id, plan, read)
        }
    }
}

/// `plan`'s ranges as `DataStore` takes them.
fn object_ranges(plan: &ReadPlan) -> Vec<std::ops::Range<usize>> {
    plan.ranges()
        .iter()
        .map(|r| r.start as usize..r.end as usize)
        .collect()
}

/// A remote read of `plan`'s ranges as the pixel reader sees it, classified
/// as the whole-file read is (#993, #1046): a missing object is unusable
/// data, a refusal is remembered ([`refused`]), any other failure is the
/// request's, and an object now shorter than a range (a 416) is a file
/// changed since its scan, read whole instead. Shared by [`fetch_spans`]
/// and a walk's ranged read ahead ([`AheadRead::wait`], #1261).
fn classify_ranged_read(
    cache_id: &str,
    file_id: &str,
    plan: &ReadPlan,
    read: Result<ReadAnswer<Vec<Bytes>>, DataServerError>,
) -> Result<Option<Arc<SpanStorage>>, PixelReadError> {
    match read {
        Ok(ReadAnswer::Read(parts)) => Ok(span_storage(file_id, plan, Some(parts))),
        Ok(ReadAnswer::Refused(RangeRefusal::Truncated)) => Ok(span_storage(file_id, plan, None)),
        Ok(ReadAnswer::Refused(refusal)) => Err(refusal_error(cache_id, file_id, refusal)),
        Err(e) => Err(PixelReadError::from_storage(file_id, e)),
    }
}

/// A store's refusal of a volume file read as the pixel reader sees it
/// (#1046): a missing object is unusable data, a forbidden one is
/// [`refused`] for a while.
fn refusal_error(cache_id: &str, file_id: &str, refusal: RangeRefusal) -> PixelReadError {
    match refusal {
        RangeRefusal::Forbidden => refused(cache_id, file_id, refusal),
        RangeRefusal::NotFound | RangeRefusal::Truncated => {
            PixelReadError::Bad(format!("get `{file_id}`: {refusal}"))
        }
    }
}

/// The storage over the `fetched` ranges of `plan`, or `None` when the file
/// no longer matches the scan that recorded them (another length, a range
/// that came back short): the caller then reads the whole file.
fn span_storage(
    file_id: &str,
    plan: &ReadPlan,
    fetched: Option<Vec<Bytes>>,
) -> Option<Arc<SpanStorage>> {
    let storage = fetched.and_then(|parts| SpanStorage::new(plan, parts));
    if storage.is_none() {
        tracing::debug!("PVOL `{file_id}` changed since its scan; reading the whole file");
    }
    storage.map(Arc::new)
}

/// [`fetch_spans`] of a local file: `None` when its length is not the one
/// the spans were recorded from.
fn read_local_ranges(
    cache_id: &str,
    file_id: &str,
    plan: &ReadPlan,
) -> Result<Option<Vec<Bytes>>, PixelReadError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file =
        std::fs::File::open(file_id).map_err(|e| local_read_error(cache_id, file_id, e))?;
    let len = file
        .metadata()
        .map_err(|e| local_read_error(cache_id, file_id, e))?
        .len();
    if len != plan.file_len() {
        return Ok(None);
    }
    plan.ranges()
        .iter()
        .map(|range| {
            let mut buf = vec![0; (range.end - range.start) as usize];
            file.seek(SeekFrom::Start(range.start))?;
            file.read_exact(&mut buf)?;
            Ok(Bytes::from(buf))
        })
        .collect::<std::io::Result<_>>()
        .map(Some)
        .map_err(|e| local_read_error(cache_id, file_id, e))
}

/// The runtime a remote volume read runs on as a task, so that other
/// requests can join it (#1127): the explicit handle on a blocking-pool
/// worker, else the runtime whose worker runs the caller (the query
/// runtime for EDR). `None` on a thread with no multi-thread runtime: a
/// current-thread runtime would not drive the read while its requests wait.
fn shared_read_runtime(handle: Option<&tokio::runtime::Handle>) -> Option<tokio::runtime::Handle> {
    handle
        .cloned()
        .or_else(|| tokio::runtime::Handle::try_current().ok())
        .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
}

/// A remote volume file download that a request waits on (#1127): one it
/// started, or another request's that it joined through [`PixelCache`]'s
/// registry, so requests that need one file at once share one GET: walks
/// reading ahead ([`walk_volumes`]) and misses inside the per-file lock
/// ([`fetch_file_bytes`]) alike. Holding it keeps the read joinable, so
/// each holds it until the file's moments are decoded.
struct RemoteRead<'a> {
    store: &'a ds_storage::DataStore,
    file_id: &'a str,
    cache_id: String,
    runtime: tokio::runtime::Handle,
    read: crate::pixel_cache::VolumeRead,
}

impl<'a> RemoteRead<'a> {
    /// Join the download of `file_id` another request holds, or start one
    /// on `runtime` that later requests join. `cache_id` is the file's
    /// [`pixel_cache_id`], which keys the registry.
    fn start(
        store: &'a ds_storage::DataStore,
        cache_id: String,
        file_id: &'a str,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let read =
            PIXEL_CACHE.join_or_start_read(&cache_id, || start_get(store, file_id, &runtime));
        RemoteRead {
            store,
            file_id,
            cache_id,
            runtime,
            read,
        }
    }

    /// Wait for the download, within this thread's request deadline, and
    /// classify it as [`fetch_file_bytes`] classifies its own (#993). A
    /// joined read that failed is the failure of the request that started
    /// it: this one reads once more, starting its own read or joining one
    /// started since, as a miss inside the per-file lock reads again after
    /// another's failed load. A read the deadline cuts off goes on, finished
    /// on `finish`'s runtime for the requests that follow (#1046).
    fn wait(
        &mut self,
        handle: Option<&tokio::runtime::Handle>,
        finish: Finish<'_>,
    ) -> Result<Bytes, PixelReadError> {
        let mut bytes = self.read.read.wait(handle);
        if self.read.joined && matches!(bytes, Err(DataServerError::Storage(_))) {
            tracing::debug!(
                "PVOL download of `{}` this request joined failed; reading again",
                self.file_id
            );
            let (store, file_id, runtime) = (self.store, self.file_id, &self.runtime);
            self.read = PIXEL_CACHE
                .join_or_start_read(&self.cache_id, || start_get(store, file_id, runtime));
            bytes = self.read.read.wait(handle);
        }
        if matches!(bytes, Err(DataServerError::DeadlineExceeded)) {
            let read = Unfinished::Whole(self.read.read.clone());
            finish.hand_off(&self.cache_id, read);
        }
        classify_remote_read(&self.cache_id, self.file_id, bytes)
    }
}

/// Start downloading the remote `file_id` on `runtime` for a [`RemoteRead`].
fn start_get(
    store: &ds_storage::DataStore,
    file_id: &str,
    runtime: &tokio::runtime::Handle,
) -> ds_storage::PendingGet {
    #[cfg(test)]
    file_fetches::record(file_id);
    let object = ds_storage::object_store::path::Path::from(file_id);
    store.start_get_or_refusal(&object, Some(MAX_REMOTE_FILE_SIZE), runtime)
}

/// A remote whole-file read as the pixel reader sees it (#993, #1046): a
/// missing object is unusable data, a refusal is remembered ([`refused`]),
/// any other failure is the request's. Shared by [`fetch_file_bytes`]'s
/// unshared read and [`RemoteRead::wait`], so both classify alike.
fn classify_remote_read(
    cache_id: &str,
    file_id: &str,
    read: Result<ReadAnswer, DataServerError>,
) -> Result<Bytes, PixelReadError> {
    match read {
        Ok(ReadAnswer::Read(b)) => Ok(b),
        Ok(ReadAnswer::Refused(refusal)) => Err(refusal_error(cache_id, file_id, refusal)),
        Err(e) => Err(PixelReadError::from_storage(file_id, e)),
    }
}

/// Most cold reads the request deadline cut off that the background runtime
/// finishes at once (#1046), and so the most volume files, or byte ranges of
/// them, kept downloading after their requests returned: at most four
/// `MAX_REMOTE_FILE_SIZE` (64 MiB) files. A cut-off read beyond this is
/// dropped, as before.
const MAX_FINISHING_READS: usize = 4;

/// Where and for what a cold read the request deadline cuts off is finished
/// (#1046): the background runtime, and the moments the request wanted from
/// the read, which [`finish_in_background`] decodes into the pixel cache.
#[derive(Clone, Copy)]
struct Finish<'f> {
    /// The background (poll) runtime ([`background_runtime`]); `None` drops
    /// a cut-off read as before.
    runtime: Option<&'f tokio::runtime::Handle>,
    wanted: &'f [MomentRequest<'f>],
}

impl Finish<'_> {
    /// Hand `read` of the file `cache_id`, which the request deadline cut
    /// off, to [`finish_in_background`]. Whether it was taken.
    fn hand_off(self, cache_id: &str, read: Unfinished) -> bool {
        finish_in_background(self.runtime, cache_id, read, self.wanted)
    }
}

/// A started read the request deadline cut off while it ran (#1046).
enum Unfinished {
    /// A whole volume file, shared with the requests that join it (#1127).
    Whole(Arc<ds_storage::PendingGet>),
    /// The byte ranges of `plan`.
    Ranges {
        plan: ReadPlan,
        read: ds_storage::PendingGet<Vec<Bytes>>,
    },
}

/// Finish on the background runtime a cold read the request deadline cut
/// off (#1046), instead of dropping it: before, a frame whose download took
/// longer than the deadline failed on every retry, each starting the same
/// read again. The read itself goes on where it started (async I/O on the
/// request's runtime, bounded by `FetchBudget::Request` alone); a blocking
/// task on the background runtime waits for it and decodes the moments the
/// request wanted (`wanted`, those not resident by then) into the pixel
/// cache, so a retry finds them there. A whole file's bytes are registered
/// in [`PixelCache::held_bytes`] while that decode runs, so a request needing
/// the file meanwhile decodes from them, and its shared read stays joinable
/// until then: a retry arriving during the download joins it rather than
/// downloading again. Both are let go after the last insert (#994's
/// ordering). A read that fails, or is refused, decodes nothing and marks
/// nothing bad: the next request reads and classifies for itself.
///
/// At most one per file and [`MAX_FINISHING_READS`] at once; `false`, and
/// the read dropped as before, beyond that, with no background runtime or
/// pixel cache, or for a read that never ran (asked for past the deadline)
/// or has failed.
fn finish_in_background(
    runtime: Option<&tokio::runtime::Handle>,
    cache_id: &str,
    read: Unfinished,
    wanted: &[MomentRequest<'_>],
) -> bool {
    let Some(runtime) = runtime else {
        return false;
    };
    let failed = match &read {
        Unfinished::Whole(read) => read.failed(),
        Unfinished::Ranges { read, .. } => read.failed(),
    };
    if failed || wanted.is_empty() || PIXEL_CACHE.capacity() == 0 {
        return false;
    }
    let Some(claim) = PIXEL_CACHE.claim_finish(cache_id, MAX_FINISHING_READS) else {
        return false;
    };
    let cache_id = cache_id.to_owned();
    let wanted: Vec<(String, usize, usize)> = wanted
        .iter()
        .map(|&(path, nrays, nbins)| (path.to_owned(), nrays, nbins))
        .collect();
    let background = runtime.clone();
    // A runtime that has shut down drops the closure, the read and the
    // claim with it.
    drop(runtime.spawn_blocking(move || {
        let _claim = claim;
        let inserted = match read {
            Unfinished::Whole(read) => {
                let inserted = match read.wait(Some(&background)) {
                    Ok(ReadAnswer::Read(bytes)) => {
                        let _held =
                            PIXEL_CACHE.hold_bytes(&cache_id, bytes.clone(), MAX_HELD_FILES);
                        decode_into_cache(&cache_id, &bytes, &wanted)
                    }
                    _ => 0,
                };
                // Joinable until the last insert: see above.
                drop(read);
                inserted
            }
            Unfinished::Ranges { plan, read } => match read.wait(Some(&background)) {
                Ok(ReadAnswer::Read(parts)) => SpanStorage::new(&plan, parts)
                    .map_or(0, |storage| {
                        decode_spans_into_cache(&cache_id, &Arc::new(storage), &wanted)
                    }),
                _ => 0,
            },
        };
        tracing::debug!(
            "PVOL read of `{cache_id}` the deadline cut off finished: {inserted} moment(s) cached"
        );
    }));
    true
}

/// Read whole volume files for a background build off the request path
/// (the `CELLS` warm-up, #1155): remote files concurrently, all of
/// `file_ids` at once under the background fetch budget, local files in
/// turn. Only on the background poll runtime (root CLAUDE.md Critical Rules
/// 6–7); the caller bounds how many files it passes.
pub(crate) fn read_volume_files(
    source: &Source,
    file_ids: &[&str],
) -> Vec<Result<Bytes, DataServerError>> {
    match source {
        Source::Local { .. } => file_ids
            .iter()
            .map(|id| std::fs::read(id).map(Bytes::from).map_err(Into::into))
            .collect(),
        Source::Remote { store, .. } => {
            let paths: Vec<_> = file_ids
                .iter()
                .map(|id| ds_storage::object_store::path::Path::from(*id))
                .collect();
            // Background work no request waits on (#1530).
            match store.clone().for_background().get_many_with_budget(
                &paths,
                paths.len().max(1),
                Some(MAX_REMOTE_FILE_SIZE),
                ds_storage::FetchBudget::Background,
            ) {
                Ok(files) => files,
                Err(e) => {
                    let e = e.to_string();
                    file_ids
                        .iter()
                        .map(|_| Err(DataServerError::Storage(e.clone())))
                        .collect()
                }
            }
        }
    }
}

/// Most volume files an EDR walk over several volumes downloads at once,
/// and so the most volumes it holds fetched or decoded (#999): the volume it
/// samples plus the reads running ahead of it. A cold hour of 5-minute S3
/// volumes then costs three rounds of GETs instead of twelve in turn (root
/// CLAUDE.md Critical Rule 9), and a walk's peak memory stays at
/// four volumes however long its window: at most 4 × `MAX_REMOTE_FILE_SIZE`
/// (64 MiB) of downloaded bytes per query, times the EDR queries admitted at
/// once (`ds_executor::query_workers()`), plus a cross-section's cell
/// geometry per volume (`SectionPlan`, up to 1024 nodes × 100 levels × 32 B
/// ≈ 3.3 MB). The PVOL read budget (#1041) admits each volume's download and
/// arrays across all queries ([`walk_volumes`]).
const MAX_WALK_VOLUMES_IN_FLIGHT: usize = 4;
// The cap is a maintainer decision bounding per-request memory (#999).
const _: () = assert!(MAX_WALK_VOLUMES_IN_FLIGHT == 4);

/// What a walk does about one volume's file before reaching it
/// ([`Pixels::start_read`], #999, #1041, #1261).
enum ReadAhead<'r> {
    /// Downloading, with the PVOL read budget its batch holds reserved.
    Started {
        read: AheadRead<'r>,
        /// The bytes it downloads, the plan's ranges or the whole file,
        /// until the batch has decoded from them.
        fetched: Permit,
        /// The arrays the batch decodes, for as long as the batch is held.
        arrays: Permit,
    },
    /// No download to start: the batch reads nothing, or bytes a
    /// background decode holds, or the source is local, or the store
    /// refused the file a moment ago.
    Unneeded,
    /// The budget has no room for the read now.
    NoRoom,
}

/// A download a walk started ahead of reaching a volume (#999, #1261), and
/// the batch's cold moments it is for, which a read the deadline cuts off is
/// finished for (#1046).
enum AheadRead<'r> {
    /// The whole file: the batch's cold moments have no [`ReadPlan`]. Shared
    /// with the other requests that need the file (#1127).
    Whole {
        read: RemoteRead<'r>,
        wanted: Vec<(String, usize, usize)>,
    },
    /// The byte ranges the decode of the batch's cold moments reads
    /// (#1047). Not shared: these ranges are this batch's.
    Ranges {
        file_id: &'r str,
        cache_id: String,
        plan: ReadPlan,
        /// The moments whose decode the ranges hold.
        wanted: Vec<(String, usize, usize)>,
        /// Taken by the one wait.
        read: Option<ds_storage::PendingGet<Vec<Bytes>>>,
    },
}

/// `wanted` as moment requests.
fn requests_of(wanted: &[(String, usize, usize)]) -> Vec<MomentRequest<'_>> {
    wanted
        .iter()
        .map(|(path, nrays, nbins)| (path.as_str(), *nrays, *nbins))
        .collect()
}

impl AheadRead<'_> {
    /// Wait for the download, within this thread's request deadline, and
    /// classify it as the batch's own read would be (#993). One the
    /// deadline cuts off is finished on `background` (#1046).
    fn wait(
        &mut self,
        handle: Option<&tokio::runtime::Handle>,
        background: Option<&tokio::runtime::Handle>,
    ) -> Fetched {
        match self {
            AheadRead::Whole { read, wanted } => {
                let wanted = requests_of(wanted);
                let finish = Finish {
                    runtime: background,
                    wanted: &wanted,
                };
                Fetched::Whole(read.wait(handle, finish))
            }
            AheadRead::Ranges {
                file_id,
                cache_id,
                plan,
                wanted,
                read,
            } => {
                let covers = wanted.iter().map(|(path, _, _)| path.clone()).collect();
                let got = match read.take() {
                    Some(read) => {
                        let got = read.wait(handle);
                        if matches!(got, Err(DataServerError::DeadlineExceeded)) {
                            let wanted = requests_of(wanted);
                            let finish = Finish {
                                runtime: background,
                                wanted: &wanted,
                            };
                            let plan = plan.clone();
                            finish.hand_off(cache_id, Unfinished::Ranges { plan, read });
                        }
                        got
                    }
                    None => Err(DataServerError::Engine("a read ahead waited twice".into())),
                };
                Fetched::Ranges {
                    covers,
                    spans: classify_ranged_read(cache_id, file_id, plan, got),
                }
            }
        }
    }
}

/// What a walk downloaded ahead of a volume's batch, as the batch's loader
/// takes it ([`Pixels::load_moments_from`]).
enum Fetched {
    /// The whole file.
    Whole(Result<Bytes, PixelReadError>),
    /// Byte ranges holding the decode of the moments `covers` names; `None`
    /// when the file changed since its scan.
    Ranges {
        covers: Vec<String>,
        spans: Result<Option<Arc<SpanStorage>>, PixelReadError>,
    },
}

/// A failed batch read as the batch's loader answers it (#993): the
/// deadline or a transient failure fails the request, counted ([`aborted`],
/// #1046), and unusable data leaves every missing moment out, to be marked
/// bad.
fn batch_failure(
    file_id: &str,
    e: PixelReadError,
) -> Result<Vec<(String, RawPixels)>, DataServerError> {
    match e {
        PixelReadError::Abort(e) => Err(aborted(e)),
        PixelReadError::Bad(e) => {
            tracing::warn!("PVOL batch pixel read failed for `{file_id}`: {e}");
            Ok(Vec::new())
        }
    }
}

/// Decode a batch's `missing` moments from the byte ranges `storage` holds
/// (#1047), in one HDF5 open. `Ok(None)` when the decode read outside them:
/// the caller reads the whole file. A moment that does not decode is left
/// out, as from the whole file.
fn decode_spans(
    file_id: &str,
    storage: &Arc<SpanStorage>,
    missing: &[MomentRequest<'_>],
) -> Result<Option<Vec<(String, RawPixels)>>, PixelReadError> {
    let decoded = crate::pvol::read_moments_pixels_in(storage.clone(), missing.iter().copied());
    if storage.missed() {
        tracing::warn!("PVOL batch of `{file_id}` read outside its spans; reading the file");
        return Ok(None);
    }
    decoded
        .map(Some)
        .map_err(|e| PixelReadError::Bad(e.to_string()))
}

/// Decode `wanted` from the byte ranges `storage` holds into the pixel cache
/// (#1046), skipping any resident by now, in one HDF5 open. A read the
/// deadline cut off, finished: nothing is inserted when the decode reads
/// outside the ranges, and a moment that does not decode is skipped and
/// marked nothing, as [`decode_into_cache`] does. Returns the arrays
/// inserted.
fn decode_spans_into_cache(
    cache_id: &str,
    storage: &Arc<SpanStorage>,
    wanted: &[(String, usize, usize)],
) -> usize {
    let pending: Vec<MomentRequest<'_>> = requests_of(wanted)
        .into_iter()
        .filter(|(path, _, _)| !PIXEL_CACHE.contains(cache_id, path))
        .collect();
    if pending.is_empty() {
        return 0;
    }
    let decoded = crate::pvol::read_moments_pixels_in(storage.clone(), pending);
    if storage.missed() {
        tracing::debug!("PVOL finished ranged read of `{cache_id}` misses spans; nothing cached");
        return 0;
    }
    match decoded {
        Ok(decoded) => {
            let inserted = decoded.len();
            for (path, raw) in decoded {
                PIXEL_CACHE.insert(cache_id, &path, Arc::new(raw));
            }
            inserted
        }
        Err(e) => {
            tracing::debug!("PVOL finished ranged read of `{cache_id}` skipped: {e}");
            0
        }
    }
}

/// Lazy-pixel access context threaded through the samplers: just the file
/// source, used to re-fetch a volume's bytes on a [`PIXEL_CACHE`] miss.
/// The catalog holds only metadata, so a moment's `RawPixels` is fetched
/// here on first use and cached in the global LRU (#289).
#[derive(Clone, Copy)]
struct Pixels<'a> {
    source: &'a Source,
    /// Runtime context for a remote (S3) pixel fetch on a cache miss:
    /// `Some(handle)` when the caller runs inside `spawn_blocking`
    /// (`get_raster_tile` / `query_trajectory`) — the fetch then uses
    /// `handle.block_on` because `block_in_place` panics on a `spawn_blocking`
    /// pool thread. `None` on a dedicated query runtime worker (EDR position /
    /// area / locations, and WMS GetFeatureInfo's position query through
    /// `RenderJob::run_query`), where the fetch must use `block_in_place` via
    /// the plain `DataStore::get`. Irrelevant for a `Local` source.
    handle: Option<&'a tokio::runtime::Handle>,
    /// Complete requested quantity for a 3D render, retained across LRU eviction.
    moments: Option<&'a MomentPixels>,
}

/// Most volume files whose downloaded bytes background decodes may hold at
/// once ([`PixelCache::held_bytes`]): cold-miss sibling decodes (#994) and
/// cut-off reads being finished (#1046) together. Each file is up to
/// `MAX_REMOTE_FILE_SIZE`; a burst of cold misses beyond this skips the
/// speculation, never the requested moment, and a finished read beyond it
/// decodes without lending its bytes.
const MAX_HELD_FILES: usize = 4;

/// The background (poll) runtime that cold-miss sibling decodes (#994) and
/// the finishing of cut-off reads (#1046) run on.
/// [`PolarVolumeEngine::poll_loop`], which the server always runs on that
/// runtime, registers it. Until a poll loop has started there is none: a
/// cold miss decodes only the moment it was asked for, and a read the
/// deadline cuts off is dropped.
static BACKGROUND_RUNTIME: std::sync::RwLock<Option<tokio::runtime::Handle>> =
    std::sync::RwLock::new(None);

fn set_background_runtime(handle: tokio::runtime::Handle) {
    *BACKGROUND_RUNTIME
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Some(handle);
}

#[cfg(test)]
thread_local! {
    /// A test's background runtime for the reads on this thread, in place
    /// of the process-wide one, which no unit test registers.
    static TEST_BACKGROUND_RUNTIME: std::cell::RefCell<Option<tokio::runtime::Handle>> =
        const { std::cell::RefCell::new(None) };
}

/// The registered background runtime, if any. Read on cold paths only.
fn background_runtime() -> Option<tokio::runtime::Handle> {
    #[cfg(test)]
    if let Some(handle) = TEST_BACKGROUND_RUNTIME.with(|test| test.borrow().clone()) {
        return Some(handle);
    }
    BACKGROUND_RUNTIME
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Decoded size of an `nrays × nbins` array at a conservative four bytes a
/// sample (floats are stored as f32).
fn sweep_bytes(nrays: usize, nbins: usize) -> u64 {
    (nrays as u64)
        .checked_mul(nbins as u64)
        .and_then(|n| n.checked_mul(4))
        .unwrap_or(u64::MAX)
}

/// Decoded size of a batch's moment `requests`, at [`sweep_bytes`] each: what
/// it reserves for them from the PVOL read budget (#1041).
fn requests_bytes(requests: &[MomentRequest<'_>]) -> u64 {
    requests
        .iter()
        .map(|&(_, nrays, nbins)| sweep_bytes(nrays, nbins))
        .fold(0, u64::saturating_add)
}

/// The byte ranges to fetch for a batch's `missing` moments (#1047), of
/// `moments`, all of `volume`. `None` when the whole file must be read: no
/// plan for these moments ([`ReadPlan::new`]).
fn batch_plan(
    volume: &PolarVolume,
    moments: &[&PolarMoment],
    missing: &[MomentRequest<'_>],
) -> Option<ReadPlan> {
    let wanted: Option<Vec<&PolarMoment>> = missing
        .iter()
        .map(|(path, _, _)| moments.iter().copied().find(|m| m.dataset_path == *path))
        .collect();
    ReadPlan::new(volume, wanted?)
}

/// Most sweeps a cold miss decodes ahead (#994): the neighbours a map viewer
/// stepping `ELEVATION` reads next.
const MAX_SIBLING_SWEEPS: usize = 2;

/// The moments a cold single-moment miss decodes after the requested one, off
/// the request path (#994): the requested quantity at the
/// [`MAX_SIBLING_SWEEPS`] nearest other sweeps, skipping resident and
/// known-bad ones, within one sweep's worth of decoded bytes.
///
/// Only a map render reads one moment at a time (`Pixels::moment` cold):
/// every multi-moment walk (EDR profiles, level series, cross-sections, the
/// point cloud and voxel grid) prefetches exactly what it reads with one GET
/// per file (`Pixels::prefetch` / `volume_moments`). What follows a map
/// render of one moment *of the same file* is a viewer stepping `ELEVATION`;
/// an animation moves on to another file, and another quantity of the same
/// sweep is wanted only when a viewer switches layer, so neither is decoded
/// ahead. The budget is the requested sweep's moment count times its array
/// size, and at most a sixteenth of the cache: a miss used to decode the
/// whole volume, which flooded the cache's insert ring and evicted pre-warmed
/// sweeps. A fixed-`ELEVATION` animation never reads the siblings — at most
/// [`MAX_SIBLING_SWEEPS`] inserts per cold frame is that trade-off's price.
fn sibling_requests(
    volume: &PolarVolume,
    requested: &PolarMoment,
    nrays: usize,
    nbins: usize,
    cache_id: &str,
) -> Vec<(String, usize, usize)> {
    let capacity = PIXEL_CACHE.capacity();
    if capacity == 0 {
        return Vec::new();
    }
    let home = volume.sweeps.iter().find(|sweep| {
        sweep
            .moments
            .iter()
            .any(|m| m.dataset_path == requested.dataset_path)
    });
    let per_sweep = home.map_or(1, |sweep| sweep.moments.len().max(1)) as u64;
    let mut remaining = sweep_bytes(nrays, nbins)
        .saturating_mul(per_sweep)
        .min(capacity / 16);
    let mut siblings: Vec<_> = volume
        .sweeps
        .iter()
        .flat_map(|sweep| sweep.moments.iter().map(move |moment| (sweep, moment)))
        .filter(|(_, moment)| {
            moment.quantity == requested.quantity
                && moment.dataset_path != requested.dataset_path
                && !PIXEL_CACHE.contains(cache_id, &moment.dataset_path)
                && !PIXEL_CACHE.is_known_bad(cache_id, &moment.dataset_path)
        })
        .collect();
    if let Some(home) = home {
        siblings.sort_by(|(a, _), (b, _)| {
            let da = (a.elangle - home.elangle).abs();
            let db = (b.elangle - home.elangle).abs();
            da.total_cmp(&db)
        });
    }
    let mut requests = Vec::new();
    for (sweep, moment) in siblings {
        let bytes = sweep_bytes(sweep.nrays, sweep.nbins);
        if requests.len() == MAX_SIBLING_SWEEPS {
            break;
        }
        if bytes <= remaining {
            remaining -= bytes;
            requests.push((moment.dataset_path.clone(), sweep.nrays, sweep.nbins));
        }
    }
    requests
}

/// Decode `moments` from a volume file's `bytes` into the pixel cache off
/// the request path, skipping any a request decoded meanwhile: a cold miss's
/// siblings (#994), or the moments a read the deadline cut off was for
/// (#1046). A moment that does not decode is skipped and marks nothing bad;
/// its own read decides that. Returns the number of arrays inserted.
fn decode_into_cache(cache_id: &str, bytes: &Bytes, moments: &[(String, usize, usize)]) -> usize {
    let pending = moments
        .iter()
        .filter(|(path, _, _)| !PIXEL_CACHE.contains(cache_id, path))
        .map(|(path, nrays, nbins)| (path.as_str(), *nrays, *nbins));
    let mut inserted = 0;
    let visited = crate::pvol::visit_moments_pixels(bytes, pending, |path, result| match result {
        Ok(raw) => {
            PIXEL_CACHE.insert(cache_id, path, Arc::new(raw));
            inserted += 1;
        }
        Err(e) => tracing::debug!("PVOL background decode skipped `{path}`: {e}"),
    });
    if let Err(e) = visited {
        tracing::debug!("PVOL background decode of `{cache_id}` skipped: {e}");
    }
    inserted
}

/// Hand a cold miss's sibling decode to the background runtime (#994): never
/// on the request worker, never under the request deadline. The file's bytes
/// stay registered in [`PixelCache::held_bytes`] until the decode's last
/// insert, so a miss on the same file meanwhile reads them instead of
/// downloading the file again. One decode per file and at most
/// [`MAX_HELD_FILES`] held at once; past that, or with no runtime, nothing
/// is decoded ahead. Returns whether a decode was spawned.
fn spawn_sibling_decode(
    background: Option<&tokio::runtime::Handle>,
    cache_id: &str,
    bytes: &Bytes,
    siblings: Vec<(String, usize, usize)>,
) -> bool {
    let Some(runtime) = background else {
        return false;
    };
    if siblings.is_empty() {
        return false;
    }
    let Some(held) = PIXEL_CACHE.hold_bytes(cache_id, bytes.clone(), MAX_HELD_FILES) else {
        return false;
    };
    let cache_id = cache_id.to_owned();
    let bytes = bytes.clone();
    // A runtime that has shut down drops the closure, which releases `held`.
    drop(runtime.spawn_blocking(move || {
        decode_into_cache(&cache_id, &bytes, &siblings);
        drop(held);
    }));
    true
}

impl<'a> Pixels<'a> {
    /// All sweeps of the selected quantity share one file fetch and HDF5 open.
    /// A deadline or transient storage failure is the request's error and
    /// marks nothing bad (#993): an empty grid built from it would be cached.
    fn volume_moments(
        &self,
        volume: &PolarVolume,
        file_id: &str,
        quantity: &str,
    ) -> Result<MomentPixels, DataServerError> {
        self.load_moments(
            file_id,
            volume,
            volume.sweeps.iter().flat_map(|sweep| {
                sweep
                    .moments
                    .iter()
                    .filter(move |m| m.quantity == quantity)
                    .map(move |m| (sweep, m))
            }),
        )
    }

    /// Resolve exactly `targets` — moments of `volume`, read from the file
    /// `file_id` — as one batch: cached arrays are reused, and every missing
    /// one is decoded from a single read and HDF5 open of the file (#994):
    /// the byte ranges their decode reads when the scan recorded them and
    /// they are a small part of the file (#1047), else the whole file, or
    /// the bytes a background sibling decode still holds. The returned Arcs
    /// outlive LRU eviction for the rest of the request.
    ///
    /// A deadline or transient storage failure is the request's error and
    /// marks nothing bad (#993). Unusable data (missing file, HDF5 open or
    /// decode failure) leaves those moments out of the batch and marks them
    /// bad, so a sampler reads them as nodata.
    fn load_moments<'v>(
        &self,
        file_id: &str,
        volume: &PolarVolume,
        targets: impl IntoIterator<Item = (&'v Sweep, &'v PolarMoment)>,
    ) -> Result<MomentPixels, DataServerError> {
        self.load_moments_from(file_id, volume, targets, None, None)
            .map(|(pixels, _)| pixels)
    }

    /// [`Self::load_moments`], decoding any missing moment from `fetched`
    /// when the walk downloaded the file, or its byte ranges, ahead of this
    /// call (#999, #1261): bytes a background sibling decode holds come
    /// first, then `fetched`, and only with neither is the file read here.
    /// Unused when every moment turns out resident or known bad by now, a
    /// failed read included: the batch then needs no bytes, as it would not
    /// have fetched any. Ranges read ahead that do not hold a moment the
    /// batch misses now (one evicted since the read started) are not used,
    /// and ranges the decode reads outside of, or of a file whose length
    /// changed, are answered with the whole file.
    ///
    /// With a `budget` (an EDR walk's batch, #1041) the batch reserves what
    /// it reads before reading it, once it knows which moments are missing:
    /// their decoded arrays ([`sweep_bytes`]), returned with them to be held
    /// as long as they are, and the bytes it fetches (the ranges of a
    /// [`ReadPlan`], else the whole file) until they are decoded. Resident
    /// moments and held bytes cost nothing here, nor does a read ahead the
    /// batch uses: the read reserved its bytes and arrays when it started
    /// ([`Self::start_read`]), and for ranges that turn out unusable only
    /// the whole file read instead is reserved here. A reservation that
    /// does not fit fails the batch with `ResourceExhausted` before anything
    /// more is read, and marks nothing bad.
    fn load_moments_from<'v>(
        &self,
        file_id: &str,
        volume: &PolarVolume,
        targets: impl IntoIterator<Item = (&'v Sweep, &'v PolarMoment)>,
        fetched: Option<Fetched>,
        budget: Option<&Arc<Budget>>,
    ) -> Result<(MomentPixels, Option<Permit>), DataServerError> {
        let cache_id = pixel_cache_id(self.source, file_id, volume.version.as_ref());
        let (moments, requests): (Vec<_>, Vec<_>) = targets
            .into_iter()
            .map(|(sweep, m)| (m, (m.dataset_path.as_str(), sweep.nrays, sweep.nbins)))
            .unzip();
        if requests.is_empty() {
            return Ok((MomentPixels::new(), None));
        }
        let reserve = |bytes: u64| budget.map(|budget| budget.reserve(bytes)).transpose();
        let mut arrays = None;
        let mut loaded = false;
        let load = PIXEL_CACHE.load_many(&cache_id, &requests, |missing, held| {
            loaded = true;
            let fetched = fetched.filter(|fetched| match fetched {
                Fetched::Whole(_) => true,
                Fetched::Ranges { covers, .. } => missing
                    .iter()
                    .all(|(path, _, _)| covers.iter().any(|c| c == path)),
            });
            if fetched.is_none() {
                arrays = reserve(requests_bytes(missing))?;
            }
            // The whole file in hand: a sibling decode's, else one read ahead.
            let mut whole = held.map(Ok);
            let mut unread = whole.is_none();
            match fetched {
                Some(Fetched::Whole(bytes)) => {
                    whole = whole.or(Some(bytes));
                    unread = false;
                }
                Some(Fetched::Ranges { spans, .. }) if whole.is_none() => {
                    unread = false;
                    let decoded = spans.and_then(|spans| match spans {
                        Some(storage) => decode_spans(file_id, &storage, missing),
                        None => Ok(None),
                    });
                    match decoded {
                        Ok(Some(pixels)) => return Ok(pixels),
                        Ok(None) => {}
                        Err(e) => return batch_failure(file_id, e),
                    }
                }
                _ => {}
            }
            let plan = if unread {
                batch_plan(volume, &moments, missing)
            } else {
                None
            };
            // A read of the file the deadline cuts off is finished in the
            // background for these moments (#1046). Looked up only to read.
            let reads = plan.is_some() || whole.is_none();
            let background = reads.then(background_runtime).flatten();
            let finish = Finish {
                runtime: background.as_ref(),
                wanted: missing,
            };
            if let Some(plan) = plan {
                let _ranges = reserve(plan.bytes())?;
                match self.moments_from_spans(&cache_id, file_id, &plan, missing, finish) {
                    Ok(Some(pixels)) => return Ok(pixels),
                    Ok(None) => {}
                    Err(e) => return batch_failure(file_id, e),
                }
            }
            let _file = if whole.is_none() {
                reserve(volume.file_len)?
            } else {
                None
            };
            // Held until the moments are decoded (#1127).
            let mut download = None;
            let bytes = match whole {
                Some(bytes) => bytes,
                None => fetch_file_bytes(self.source, &cache_id, file_id, self.handle, finish).map(
                    |(bytes, read)| {
                        download = read;
                        bytes
                    },
                ),
            };
            let decoded = bytes.and_then(|bytes| {
                crate::pvol::read_moments_pixels(&bytes, missing.iter().copied())
                    .map_err(|e| PixelReadError::Bad(e.to_string()))
            });
            match decoded {
                Ok(pixels) => Ok(pixels),
                Err(e) => batch_failure(file_id, e),
            }
        });
        // Without the loader run, the error is the deadline passing while
        // another request loaded the file: a cut-off read too (#1046).
        let (pixels, failures) = load.map_err(|e| if loaded { e } else { aborted(e) })?;
        if failures > 0 {
            PIXEL_READ_FAILURES.fetch_add(failures as u64, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!("PVOL batch pixel read for `{file_id}`: {failures} missing moment(s)");
        }
        Ok((pixels, arrays))
    }

    /// Request-scoped prefetch for a walk over several moments of one volume
    /// file (#994): EDR profiles, level series and cross-sections read
    /// quantities × sweeps of each file, and moment-by-moment cold misses
    /// would download the file once per quantity. `None` when this context
    /// already carries a batch (it then answers every read itself).
    /// Sample through [`Self::batched`] with the result.
    ///
    /// `fetched` is what the walk downloaded ahead, the file or its byte
    /// ranges ([`Self::start_read`], collected by [`AheadRead::wait`]; #999,
    /// #1261), else `None` and the batch reads what it needs.
    ///
    /// With a `budget` the batch reserves what it reads and a read ahead
    /// did not ([`Self::load_moments_from`], #1041), and the permit comes
    /// back with it: hold it as long as the batch.
    fn prefetch<'v>(
        &self,
        file_id: &str,
        volume: &PolarVolume,
        targets: impl IntoIterator<Item = (&'v Sweep, &'v PolarMoment)>,
        fetched: Option<Fetched>,
        budget: Option<&Arc<Budget>>,
    ) -> Result<(Option<MomentPixels>, Option<Permit>), DataServerError> {
        if self.moments.is_some() {
            return Ok((None, None));
        }
        let (pixels, permit) = self.load_moments_from(file_id, volume, targets, fetched, budget)?;
        Ok((Some(pixels), permit))
    }

    /// A batch's `missing` moments read by byte range (#1047): the spans
    /// their decode reads (`plan`, [`batch_plan`]), fetched at once
    /// ([`fetch_spans`]), decoded in one HDF5 open. `Ok(None)` when the
    /// whole file must be read instead: the file changed since the scan, or
    /// the decode read outside the fetched ranges. A moment that does not
    /// decode is left out, as from the whole file.
    fn moments_from_spans(
        &self,
        cache_id: &str,
        file_id: &str,
        plan: &ReadPlan,
        missing: &[MomentRequest<'_>],
        finish: Finish<'_>,
    ) -> Result<Option<Vec<(String, RawPixels)>>, PixelReadError> {
        let Some(storage) = fetch_spans(self.source, cache_id, file_id, plan, self.handle, finish)?
        else {
            return Ok(None);
        };
        decode_spans(file_id, &storage, missing)
    }

    /// The runtime a walk over `volumes` volumes starts its downloads on
    /// (#999): the explicit handle on a blocking-pool worker (a
    /// cross-section), else the runtime whose worker runs the query (EDR
    /// position, area and locations, GetFeatureInfo: the query runtime).
    /// `None` reads each file as the walk reaches it, inside the per-file
    /// lock as before: a local source (no round trip to overlap), a context
    /// that already carries its batch, a thread with no runtime, or a walk
    /// of one volume, which has nothing to overlap and keeps that lock's
    /// coalescing of concurrent cold reads of one file. A current-thread
    /// runtime is `None` too: nothing would drive the downloads while the
    /// walk waits.
    fn read_ahead_runtime(&self, volumes: usize) -> Option<tokio::runtime::Handle> {
        if volumes < 2 || self.moments.is_some() || !matches!(self.source, Source::Remote { .. }) {
            return None;
        }
        shared_read_runtime(self.handle)
    }

    /// Download what the batch for `targets` will read of the remote
    /// `file_id` of `volume`, on `runtime`, when it will read anything: some
    /// target is neither resident nor known bad, and no background sibling
    /// decode holds the file's bytes. That is the byte ranges the decode of
    /// those cold targets reads when they have a [`ReadPlan`] (#1047, #1261),
    /// else the whole file, joining another request's download of it rather
    /// than repeating it (#1127). [`ReadAhead::Unneeded`] when nothing needs
    /// downloading, and for a local source.
    ///
    /// Before it starts, the read reserves from `budget` what its batch will
    /// hold (#1041): the bytes it downloads, the plan's ranges or the whole
    /// file, and the arrays of the cold targets ([`sweep_bytes`]). A
    /// download joined from another request counts again, as either may
    /// outlive the other. [`ReadAhead::NoRoom`], counting no rejection, when
    /// they do not fit now: nothing is started, the volume is read when the
    /// walk reaches it, as without a runtime, and its batch reserves for
    /// itself.
    fn start_read<'r>(
        &self,
        budget: &Arc<Budget>,
        file_id: &'r str,
        volume: &PolarVolume,
        targets: &[(&Sweep, &PolarMoment)],
        runtime: &tokio::runtime::Handle,
    ) -> ReadAhead<'r>
    where
        'a: 'r,
    {
        let Source::Remote { store, .. } = self.source else {
            return ReadAhead::Unneeded;
        };
        let cache_id = pixel_cache_id(self.source, file_id, volume.version.as_ref());
        let (cold, requests): (Vec<&PolarMoment>, Vec<MomentRequest<'_>>) = targets
            .iter()
            .filter(|(_, m)| {
                !PIXEL_CACHE.contains(&cache_id, &m.dataset_path)
                    && !PIXEL_CACHE.is_known_bad(&cache_id, &m.dataset_path)
            })
            .map(|&(s, m)| (m, (m.dataset_path.as_str(), s.nrays, s.nbins)))
            .unzip();
        if cold.is_empty()
            || PIXEL_CACHE.held_bytes(&cache_id).is_some()
            || PIXEL_CACHE.is_refused(&cache_id)
        {
            return ReadAhead::Unneeded;
        }
        let plan = ReadPlan::new(volume, cold);
        let wanted = requests
            .iter()
            .map(|&(path, nrays, nbins)| (path.to_owned(), nrays, nbins))
            .collect();
        let (Some(fetched), Some(arrays)) = (
            budget.try_reserve(plan.as_ref().map_or(volume.file_len, ReadPlan::bytes)),
            budget.try_reserve(requests_bytes(&requests)),
        ) else {
            return ReadAhead::NoRoom;
        };
        let read = match plan {
            Some(plan) => {
                #[cfg(test)]
                {
                    file_fetches::record_ranged(file_id, plan.bytes());
                    file_fetches::record_ahead(file_id);
                }
                let object = ds_storage::object_store::path::Path::from(file_id);
                let ranges = object_ranges(&plan);
                let read = store.start_get_ranges_or_refusal(&object, &ranges, runtime);
                AheadRead::Ranges {
                    file_id,
                    cache_id: cache_id.into_owned(),
                    plan,
                    wanted,
                    read: Some(read),
                }
            }
            None => {
                let read =
                    RemoteRead::start(store, cache_id.into_owned(), file_id, runtime.clone());
                #[cfg(test)]
                if !read.read.joined {
                    file_fetches::record_ahead(file_id);
                }
                AheadRead::Whole { read, wanted }
            }
        };
        ReadAhead::Started {
            read,
            fetched,
            arrays,
        }
    }

    /// This context reading from `batch` (a [`Self::prefetch`] result) when
    /// there is one: every `moment` read is then a lookup, never a fetch.
    fn batched<'b>(&self, batch: &'b Option<MomentPixels>) -> Pixels<'b>
    where
        'a: 'b,
    {
        Pixels {
            moments: batch.as_ref().or(self.moments),
            source: self.source,
            handle: self.handle,
        }
    }

    /// Fetch a decoded moment. A cold miss reads the byte ranges the
    /// moment's decode needs when the scan recorded them
    /// ([`Self::moment_from_spans`], #1047), else downloads the file once;
    /// either way it decodes only the requested moment on the caller's
    /// thread and returns it. After a whole-file download a bounded set of
    /// siblings (`sibling_requests`) is decoded on the background runtime
    /// (#994). Concurrent misses on one file share a file lock, and a miss
    /// while a sibling decode still holds the file's bytes decodes from them
    /// instead of reading again.
    ///
    /// `Ok(None)` when the data itself is unusable (missing file, HDF5 open or
    /// decode failure): the caller samples nodata, so one corrupt file degrades
    /// to transparent rather than failing the whole request, and the key is
    /// negatively cached. `Err` when the read was cut off by the request
    /// deadline (`DeadlineExceeded`) or the store failed transiently
    /// (`ResourceExhausted`): nothing is negatively cached and the caller must
    /// fail the request, so no tile cache keeps an empty frame for it and a
    /// retry reads again (#993).
    fn moment(
        &self,
        file_id: &str,
        volume: &PolarVolume,
        moment: &PolarMoment,
        nrays: usize,
        nbins: usize,
    ) -> Result<Option<Arc<RawPixels>>, DataServerError> {
        // A batched walk samples prefetched moments once per cell: answer it
        // before touching the process-wide runtime registration, which only
        // the cold path needs (Critical Rule 10).
        if let Some(moments) = self.moments {
            return Ok(moments.get(&moment.dataset_path).cloned());
        }
        let background = background_runtime();
        self.moment_with(file_id, volume, moment, nrays, nbins, background.as_ref())
    }

    /// [`Self::moment`] with the runtime for the sibling decode passed in,
    /// so tests do not depend on the process-wide registration.
    fn moment_with(
        &self,
        file_id: &str,
        volume: &PolarVolume,
        moment: &PolarMoment,
        nrays: usize,
        nbins: usize,
        background: Option<&tokio::runtime::Handle>,
    ) -> Result<Option<Arc<RawPixels>>, DataServerError> {
        if let Some(moments) = self.moments {
            return Ok(moments.get(&moment.dataset_path).cloned());
        }
        // Source-qualified key so two S3 sources can't collide in the global
        // cache (PR #290 review); the bare `file_id` stays the fetch path.
        let cache_id = pixel_cache_id(self.source, file_id, volume.version.as_ref());
        if let Some(p) = PIXEL_CACHE.get(&cache_id, &moment.dataset_path) {
            return Ok(Some(p));
        }
        // A previously-failed read degrades straight to nodata without
        // re-fetching — a per-cell sampler loop (e.g. `sample_section`) must
        // not storm the store, nor re-inflate the failure metric, on one bad
        // moment (PR #290 review).
        if PIXEL_CACHE.is_known_bad(&cache_id, &moment.dataset_path) {
            return Ok(None);
        }
        let loaded = PIXEL_CACHE.with_file_load(&cache_id, || {
            // Held bytes before the cache recheck: a background decode
            // releases them only after its last insert, so when none are
            // held the recheck below already sees everything it decoded.
            let held = PIXEL_CACHE.held_bytes(&cache_id);
            if let Some(p) = PIXEL_CACHE.get(&cache_id, &moment.dataset_path) {
                return Ok(Some(p));
            }
            if PIXEL_CACHE.is_known_bad(&cache_id, &moment.dataset_path) {
                return Ok(None);
            }
            PIXEL_CACHE.record_miss(&cache_id, &moment.dataset_path);
            // The miss's cost (#1314): a failed read drops it.
            let fill = PIXEL_CACHE.fill_timer();
            let path = moment.dataset_path.as_str();
            // A read the deadline cuts off is finished in the background,
            // for this moment (#1046).
            let wanted = [(path, nrays, nbins)];
            let finish = Finish {
                runtime: background,
                wanted: &wanted,
            };
            // The moment's byte ranges first (#1047), unless a background
            // decode holds the whole file.
            let ranged = match &held {
                Some(_) => Ok(None),
                None => {
                    self.moment_from_spans(&cache_id, file_id, volume, moment, nrays, nbins, finish)
                }
            };
            let decoded = ranged.and_then(|raw| {
                if let Some(raw) = raw {
                    let pixels = Arc::new(raw);
                    PIXEL_CACHE.insert(&cache_id, path, pixels.clone());
                    fill.finish();
                    return Ok(pixels);
                }
                // Held until the moment is decoded and cached (#1127).
                let mut download = None;
                let bytes = match held {
                    Some(bytes) => Ok(bytes),
                    None => fetch_file_bytes(self.source, &cache_id, file_id, self.handle, finish)
                        .map(|(bytes, read)| {
                            download = read;
                            bytes
                        }),
                };
                bytes.and_then(|bytes| {
                    let mut result = None;
                    let opened = crate::pvol::visit_moments_pixels(
                        &bytes,
                        [(path, nrays, nbins)],
                        |_, r| result = Some(r),
                    );
                    let pixels = Arc::new(single_moment(path, opened, result)?);
                    PIXEL_CACHE.insert(&cache_id, path, pixels.clone());
                    fill.finish();
                    let siblings = sibling_requests(volume, moment, nrays, nbins, &cache_id);
                    spawn_sibling_decode(background, &cache_id, &bytes, siblings);
                    Ok(pixels)
                })
            });
            match decoded {
                Ok(pixels) => Ok(Some(pixels)),
                // Not the data's fault: fail this request, remember nothing.
                Err(PixelReadError::Abort(e)) => Err(aborted(e)),
                Err(PixelReadError::Bad(e)) => {
                    // Count + log once per key; subsequent cells short-circuit on
                    // `is_known_bad` above.
                    if PIXEL_CACHE.mark_bad(&cache_id, &moment.dataset_path) {
                        PIXEL_READ_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::warn!("PVOL lazy pixel read failed for `{file_id}`: {e}");
                    }
                    Ok(None)
                }
            }
        });
        // The deadline passed while another request loaded the file (#1200):
        // a cut-off read too (#1046).
        loaded.map_err(aborted)?
    }

    /// A cold single-moment miss read by byte range (#1047): the spans the
    /// moment's decode reads, fetched at once ([`fetch_spans`]) and decoded
    /// on this thread. `Ok(None)` when the whole file must be read instead:
    /// no plan for the moment ([`ReadPlan::new`]), the file changed since
    /// the scan, or the decode read outside the fetched ranges.
    ///
    /// No sibling is decoded ahead (#994): after a whole-file download the
    /// siblings cost no I/O, after a ranged read each would be another, and
    /// the next `ELEVATION` step is a ranged miss of its own.
    #[allow(clippy::too_many_arguments)]
    fn moment_from_spans(
        &self,
        cache_id: &str,
        file_id: &str,
        volume: &PolarVolume,
        moment: &PolarMoment,
        nrays: usize,
        nbins: usize,
        finish: Finish<'_>,
    ) -> Result<Option<RawPixels>, PixelReadError> {
        let Some(plan) = ReadPlan::new(volume, [moment]) else {
            return Ok(None);
        };
        let Some(storage) =
            fetch_spans(self.source, cache_id, file_id, &plan, self.handle, finish)?
        else {
            return Ok(None);
        };
        let path = moment.dataset_path.as_str();
        let mut result = None;
        let opened = crate::pvol::visit_moments_pixels_in(
            storage.clone(),
            [(path, nrays, nbins)],
            |_, r| result = Some(r),
        );
        if storage.missed() {
            tracing::warn!("PVOL `{path}` of `{file_id}` read outside its spans; reading the file");
            return Ok(None);
        }
        single_moment(path, opened, result).map(Some)
    }
}

/// The one moment a single-moment decode produced, as a cold miss classifies
/// it (#993): a volume that does not open, or a moment that does not
/// decode, is unusable data.
fn single_moment(
    path: &str,
    opened: Result<(), ReadError>,
    result: Option<Result<RawPixels, ReadError>>,
) -> Result<RawPixels, PixelReadError> {
    opened.map_err(|e| PixelReadError::Bad(format!("open volume: {e}")))?;
    match result {
        Some(Ok(raw)) => Ok(raw),
        Some(Err(e)) => Err(PixelReadError::Bad(format!("decode `{path}`: {e}"))),
        None => Err(PixelReadError::Bad(format!("decode `{path}` failed"))),
    }
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// One parsed polar volume in the catalog. The volume is held behind
/// `Arc` so the catalog can be cheaply cloned out of the `ArcSwap`
/// snapshot without re-parsing HDF5.
#[derive(Clone)]
pub(crate) struct VolumeEntry {
    /// Source file identity — the parse-cache key (local path string or
    /// S3 object key); used to evict cache entries the (`max_files`-
    /// capped) catalog no longer references.
    pub(crate) id: FileId,
    /// Parsed volume — `Arc` so repeated requests share one parse.
    pub(crate) volume: Arc<PolarVolume>,
}

/// Per-site derived metadata, computed once per scan in [`derive_catalog`].
///
/// A [`PolarVolumeSiteView`]'s capability accessors (`raster_info`,
/// `get_parameters`, extents) read from this snapshot so they stay O(1)
/// from an `ArcSwap` load (CLAUDE.md hot-path rule) instead of re-deriving
/// from sweeps on every request. Mirrors the union fields on [`Catalog`]
/// but scoped to one radar `nod`.
#[derive(Clone)]
pub(crate) struct SiteMeta {
    /// Antenna longitude (WGS84).
    lon: f64,
    /// Antenna latitude (WGS84).
    lat: f64,
    /// Human place name (ODIM `/what` PLC), if present.
    plc: Option<String>,
    /// WMO station number (ODIM `/what/source` WMO token), if present.
    wmo: Option<String>,
    /// Antenna height above mean sea level (metres).
    height_m: f64,
    /// The site view's map metadata (#1485), built with this snapshot so
    /// `MapEngine::raster_info_shared` is an `Arc` clone: its layer
    /// descriptors (`parameters`, units from the dictionary, **no `<nod>:`
    /// prefix**: the site *is* the collection, so the parameter is the bare
    /// quantity), times, extent, elevation angles and subtitle. Rebuilt on
    /// each catalog swap; one per site, whatever views read it.
    raster_info: Arc<RasterInfo>,
    /// Bare EDR quantities (lowest sweep), sorted distinct.
    pub(crate) quantities: Vec<String>,
    /// `quantities` described from the dictionary, so
    /// `EdrEngine::get_parameter_descriptions` is an `Arc` clone (#1500).
    /// Rebuilt on each catalog swap.
    descriptions: Arc<ParameterDescriptions>,
    /// This site's distinct volume times, ascending.
    times: Vec<DateTime<Utc>>,
    /// This site's circular coverage bbox `[w, s, e, n]` (WGS84).
    spatial_extent: Option<[f64; 4]>,
    /// This site's maximum ground-range coverage radius (metres) — the
    /// MAXIMUM `nbins·rscale + rstart` across all sweeps, so a quantity that
    /// lives only on a longer-range higher tilt still counts as in range.
    /// `None` when no sweep has usable geometry. Used to reject position
    /// queries clearly outside coverage, and as the coverage question of the
    /// beam-geometry join; the lowest sweep's own reach is the next field.
    coverage_radius_m: Option<f64>,
    /// The LOWEST sweep's own range-gate reach (metres) — what the
    /// lowest-beam geometry join (#642) may extrapolate to. Distinct from
    /// `coverage_radius_m`, which is the maximum across sweeps: a longer-range
    /// higher tilt must not license a lowest-beam height past where the
    /// lowest tilt ever samples. `None` when that sweep's geometry is
    /// malformed.
    lowest_sweep_range_m: Option<f64>,
    /// The beam widths the lowest sweep's file states (#653).
    beamwidth_h_deg: Option<f64>,
    beamwidth_v_deg: Option<f64>,
    /// Each sweep of the latest volume, lowest first: its elevation, rounded
    /// as `vertical`'s levels are, and the Nyquist velocity (m/s) its file
    /// states. One entry per sweep, so an angle scanned twice is listed
    /// twice: its scans may differ in velocity.
    nyquist: Vec<(f64, Option<f64>)>,
    /// The tasks named by the latest volume's quality groups, sorted
    /// distinct.
    quality_tasks: Vec<String>,
    /// This site's sweep elevation angles (degrees).
    vertical: Option<VerticalDimension>,
    /// Pre-built 3D Tiles metadata snapshot, so `VolumeEngine::volume_info`
    /// is an O(1) `Arc` clone on the request path (no per-call `Vec` clone),
    /// per the `RasterInfo` rule (#211). Rebuilt on each catalog swap.
    volume_info: Arc<VolumeInfo>,
    /// The site's one EDR location (id = NOD, label = PLC or the NOD, the
    /// antenna point), pre-built so `EdrEngine::get_locations` is an `Arc`
    /// clone (#1083). Rebuilt on each catalog swap.
    location: Arc<LocationSnapshot>,
}

impl SiteMeta {
    /// The 404 of a point or path wholly outside this radar's coverage
    /// circle, its collection's area (#809; `what` names the geometry):
    /// nulls would read as "in range, clear sky". A site without a usable
    /// range geometry can only answer nulls, so every place is outside it.
    fn require_covered(&self, places: &[(f64, f64)], what: &str) -> Result<(), DataServerError> {
        let radius_m = self.coverage_radius_m.ok_or_else(|| {
            DataServerError::LocationNotFound("this radar site has no usable range geometry".into())
        })?;
        ds_core::footprint::require_any(
            places.iter().map(|&(lon, lat)| {
                ground_distance_bearing(self.lon, self.lat, lon, lat).0 <= radius_m
            }),
            what,
        )
    }
}

/// The engine's catalog: per-site time-sorted volume lists, plus the
/// per-site derived metadata each [`PolarVolumeSiteView`] answers from.
///
/// There is no network-level collection — each radar site is
/// its own collection — so the catalog carries only the per-site index and
/// no union/aggregate metadata.
pub(crate) struct Catalog {
    /// Volumes grouped by `site.nod`, each list sorted by `time`
    /// ascending.
    pub(crate) by_site: HashMap<String, Vec<VolumeEntry>>,
    /// Per-site derived metadata keyed by `nod` — the snapshot each
    /// [`PolarVolumeSiteView`] answers capability queries from. Keys
    /// match `by_site` (a site with no derivable metadata, e.g. every
    /// sweep malformed, is simply absent here).
    pub(crate) by_site_meta: HashMap<String, SiteMeta>,
    /// `by_site_meta` keys pre-sorted at build time, so the network-inventory
    /// `FeatureEngine` never sorts per request (CLAUDE.md hot-path rule).
    pub(crate) sorted_nods: Vec<String>,
    /// Antenna-point bounding box `[w,s,e,n]` over all sites — the Features
    /// collection's spatial extent, precomputed so `spatial_extent()` is an
    /// O(1) snapshot read. Bounds the Feature *points* (what `bbox` filters
    /// on), not the wider radar coverage bboxes.
    features_extent: Option<[f64; 4]>,
    /// Earliest and latest volume time over all sites — the Features
    /// collection's temporal extent (#1143), the span its `datetime` filter
    /// selects within, precomputed for an O(1) `temporal_extent()`.
    features_time: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// Precomputed `data_version` content hash of the site inventory — a pure
    /// function of this snapshot, computed once at swap time instead of per
    /// (future) vector-tile render.
    feature_version: u64,
    /// The estimated heap this catalog and the engine's parse cache hold
    /// (#1307), computed in [`derive_catalog`]: `pvol_catalog_bytes`.
    pub(crate) heap_bytes: u64,
    /// The part of `heap_bytes` that is the sites' map metadata snapshots
    /// (#1485), each site's counted once however many views read it.
    snapshot_bytes: u64,
    /// The volumes `by_site` holds, counted in [`derive_catalog`]:
    /// `pvol_catalog_volumes` (#193).
    volumes: usize,
    /// The sites the scan left out of `by_site` past `max_sites` (#1619).
    sites_over_cap: usize,
}

/// The estimated heap of one site's derived metadata (#1307), without its
/// map metadata snapshot, which [`derive_catalog`] counts on its own.
fn site_meta_bytes(meta: &SiteMeta) -> usize {
    use ds_core::heap::{HeapSize, ARC_COUNTS};
    use std::mem::size_of;
    let vertical = meta.vertical.as_ref().map_or(0, |v| v.levels.heap_size());
    let info = &meta.volume_info;
    let volume_info = ARC_COUNTS
        + size_of::<VolumeInfo>()
        + info.quantities.heap_size()
        + info.times.heap_size()
        + info.revisions.capacity() * size_of::<(DateTime<Utc>, u64)>()
        + info.default_quantity.heap_size()
        + info.default_unit.heap_size();
    meta.plc.heap_size()
        + meta.wmo.heap_size()
        + meta.quantities.heap_size()
        + meta.descriptions.heap_size()
        + meta.times.heap_size()
        + meta.nyquist.capacity() * size_of::<(f64, Option<f64>)>()
        + meta.quality_tasks.heap_size()
        + vertical
        + volume_info
        + meta.location.heap_size()
}

/// Round an elevation angle to 0.1° so near-identical sweep angles from
/// different sites or volumes collapse to one catalogue level.
fn round_elevation(deg: f64) -> f64 {
    let r = (deg * 10.0).round() / 10.0;
    // Normalise -0.0 → +0.0 so downstream dedup/equality treats slightly-
    // negative grazing angles as a single zero level.
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// WGS84 bounding box `[w, s, e, n]` of the circular coverage area of
/// one site: a circle of radius `radius_m` metres centred on
/// `(lon, lat)`. Computed by projecting the four cardinal extremes on
/// a sphere — the max-latitude reach is due north/south, the
/// max-longitude reach is at the latitude-scaled east/west offset.
fn site_coverage_bbox(lon: f64, lat: f64, radius_m: f64) -> [f64; 4] {
    let dlat = (radius_m / EARTH_RADIUS_M).to_degrees();
    // Longitude span widens toward the poles: divide by cos(lat). At
    // the latitude extremes of the circle the parallel is shortest, so
    // use the larger of the centre and edge latitudes' cos to bound
    // the east/west reach conservatively.
    let lat_for_lon = (lat.abs() + dlat).min(89.9);
    let cos_lat = lat_for_lon.to_radians().cos().max(1e-6);
    let dlon = dlat / cos_lat;
    [
        lon - dlon,
        (lat - dlat).max(-90.0),
        lon + dlon,
        (lat + dlat).min(90.0),
    ]
}

/// One file the scan should ingest: a stable identity plus where its
/// bytes live. Decouples enumeration (local `read_dir` vs S3 `list`)
/// from the shared parse/cache/group logic in [`build_catalog`], and —
/// unlike an opaque fetch thunk — lets `build_catalog` batch the remote
/// files into one bounded-concurrent download.
struct PendingFile {
    /// Cache-key identity — local path string or S3/HTTP object key.
    id: FileId,
    /// Where to fetch the raw HDF5 bytes on a cache miss.
    spec: FetchSpec,
    /// The file as listed: a remote listing's size, `Last-Modified` and ETag,
    /// a local file's size and modification time.
    version: ObjectVersion,
    /// The [`PolarVolume::revision`] a read of it gives the volume.
    revision: u64,
}

/// What a scan's enumeration of its source found.
struct Listing {
    pending: Vec<PendingFile>,
    /// The inclusive range a `time_window` implies, resolved against now.
    time_filter: Option<TimeRange>,
    /// The prefixes that failed to list: a file below one that is not in
    /// `pending` may still exist.
    unlisted: Vec<ds_storage::object_store::path::Path>,
}

/// Where a [`PendingFile`]'s bytes come from.
enum FetchSpec {
    /// A local filesystem path, read with `std::fs::read`.
    Local(PathBuf),
    /// An object `key` within the scan's single source store (S3/HTTP).
    /// The store isn't carried per-file: a scan has exactly one
    /// [`Source`], so [`build_catalog`] receives that one store and uses
    /// it for every remote key — letting it batch them into one
    /// bounded-concurrent download.
    Remote { key: String },
}

/// Max concurrent volume downloads in [`build_catalog`]'s remote fetch.
/// Bounds in-flight S3 requests (and therefore peak memory to
/// ~`FETCH_CONCURRENCY × volume size`, a few hundred MB) while turning
/// the previously-sequential per-file download — the dominant cost of a
/// scan — into a parallel one. Volume fetches are network-bound, not
/// CPU-bound, so this can exceed the core count.
const FETCH_CONCURRENCY: usize = 12;

/// Scan `source` for `.h5` polar-volume files and build the catalog,
/// reusing already-parsed volumes from `cache` (keyed by file identity)
/// so a poll cycle doesn't re-download / re-parse unchanged files.
///
/// `cells_after` is the catalog a poll replaces: a downloaded volume newer
/// than every volume it holds for the site gets its `CELLS` cell set built
/// from the bytes in hand (#1155). Its volumes below a prefix that fails to
/// list stay (#1613). `None` at construction.
///
/// Each scan is counted in `cache`'s [`ScanCounts`], with its duration
/// (#193).
///
/// Blocking — remote scans bridge async object-store I/O internally.
fn scan_source(
    collection_id: &str,
    source: &Source,
    cache: &ParseCache,
    rules: &CatalogRules,
    depth: ScanDepth,
    prewarm: &Prewarm,
    cells_after: Option<&Catalog>,
) -> Result<Catalog, EngineError> {
    let started = std::time::Instant::now();
    let scanned = list_and_build(
        collection_id,
        source,
        cache,
        rules,
        depth,
        prewarm,
        cells_after,
    );
    cache.counts.scanned(started.elapsed(), scanned.is_ok());
    scanned
}

/// [`scan_source`]'s scan, uncounted.
///
/// A volume the last scan left out ([`LeftOut`]) is not read while it stays
/// out: once the others are read, [`back_in_catalog`] ranks it against them
/// by what the scan remembers, and only one the catalog now has room for is
/// read, in this same scan. So the catalog is what a scan reading every file
/// builds, however many scans ago each was read (#1398). Those reads go in
/// the bounded batches of [`build_catalog`], at most the free slots per pass.
/// Another pass follows when one no longer parses.
///
/// A remembered file's failed remote read ends the passes. Going on would
/// walk a failing store's whole memory a few files per pass, each pass a
/// batch that can take the whole background budget, where a scan reading
/// everything fetches twelve at a time: Critical Rule 9. So with every GET
/// failing a scan reads no more files than that one, in at most one batch
/// more, and the volumes not reached stay remembered, the one that failed too.
/// That file costs its radar a slot until it reads or leaves the listing; other
/// radars' files are read in the same pass. A new file's failed read ends
/// nothing: an object refused for one radar must not keep another's volumes
/// out. Local reads are one at a time either way: the next file follows.
///
/// A site past `max_sites` ([`sites_past_cap`], #1619) is left out with all
/// its volumes, remembered like the others, so that none is read again until
/// the site has a place. So is a volume whose `NOD` its key does not confirm.
fn list_and_build(
    collection_id: &str,
    source: &Source,
    cache: &ParseCache,
    rules: &CatalogRules,
    depth: ScanDepth,
    prewarm: &Prewarm,
    cells_after: Option<&Catalog>,
) -> Result<Catalog, EngineError> {
    let listing = match source {
        // A local directory is small and cheap to enumerate; the
        // bootstrap bound only matters for remote (S3/HTTP) sources where
        // each file is a multi-MB network fetch, so local always scans in
        // full regardless of `depth`.
        Source::Local {
            data_dir,
            time_window,
        } => {
            // `time_window` bounds which volumes are retained from the
            // directory — the local analogue of the remote filter below
            // (#465; previously it was silently ignored for local).
            let time_filter = time_window.as_ref().map(|tw| tw.to_range(Utc::now()));
            let mut pending = enumerate_local(collection_id, data_dir)?;
            // Drop out-of-window files by FILENAME timestamp *before*
            // parsing (mirrors the remote arm's pre-filter), so they are
            // never opened at all. A file whose name carries no parseable
            // timestamp falls through to the post-parse volume-time filter,
            // and is read once.
            pending.retain(|p| within_window_by_name(&p.id, time_filter));
            Listing {
                pending,
                time_filter,
                unlisted: Vec::new(),
            }
        }
        Source::Remote {
            store,
            prefix_pattern,
            time_window,
            ..
        } => enumerate_remote(collection_id, store, prefix_pattern, time_window, depth)?,
    };

    let time_filter = listing.time_filter;

    // What the memory still holds after this is what the scan did not list.
    let mut remembered =
        std::mem::take(&mut *cache.left_out.lock().unwrap_or_else(|e| e.into_inner()));
    let (mut unread, mut to_read) = (Vec::new(), Vec::new());
    let mut left_out = HashMap::new();
    for mut file in listing.pending {
        match remembered.remove(&file.id) {
            Some(volume) if !volume.is_still(&file.version) => {
                file.revision = revision_of(&file.version);
                to_read.push(file);
            }
            // Its key cannot confirm it later either: no scan reads it back.
            Some(volume) if !rules.confirms(&file.id, &volume.nod) => {
                left_out.insert(file.id, volume);
            }
            Some(volume) => {
                file.revision = volume.revision;
                unread.push((file, volume));
            }
            None => to_read.push(file),
        }
    }
    // A failed LIST says nothing of the volumes held below that prefix: they
    // stay served (#1613), and their sites keep their places.
    let unlisted = held_below(&listing.unlisted, cells_after, time_filter);
    let mut holding = cache.sites.held();
    holding.extend(unlisted.keys().cloned());

    let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
    // What is remembered of the files this pass reads back.
    let mut returning: HashMap<FileId, LeftOut> = HashMap::new();
    // A file no read got: whose site it is, the scan cannot tell.
    let mut unread_files = false;
    loop {
        let (read, failed) =
            build_catalog(collection_id, to_read, source, cache, prewarm, cells_after);
        for (nod, volumes) in read {
            by_site.entry(nod).or_default().extend(volumes);
        }
        // A `time_window` also bounds the timestamps kept: the object
        // listing can include volumes just outside the window (the prefix
        // is a whole UTC day), and a name need not show the volume's time.
        retain_within(&mut by_site, time_filter, &mut left_out);
        retain_confirmed(collection_id, &mut by_site, rules, &mut left_out);

        let store_failing = matches!(source, Source::Remote { .. })
            && failed.iter().any(|id| returning.contains_key(id));
        unread_files |= !failed.is_empty();
        // A failed read says nothing of the file: it stays remembered.
        for id in failed {
            if let Some(volume) = returning.remove(&id) {
                left_out.insert(id, volume);
            }
        }
        if store_failing {
            break;
        }
        let over = sites_past_cap(&by_site, &unread, time_filter, &holding, cells_after, rules);
        let back = back_in_catalog(&by_site, &mut unread, rules.max_files, time_filter, &over);
        if back.is_empty() {
            break;
        }
        (to_read, returning) = back
            .into_iter()
            .map(|(file, volume)| {
                let id = file.id.clone();
                (file, (id, volume))
            })
            .unzip();
    }
    let over = sites_past_cap(&by_site, &unread, time_filter, &holding, cells_after, rules);
    for nod in &over {
        let volumes = by_site.remove(nod).unwrap_or_default();
        left_out.extend(volumes.into_iter().map(|entry| {
            let volume = LeftOut::of(nod, &entry);
            (entry.id, volume)
        }));
    }
    cache
        .sites
        .warn_over_cap(collection_id, rules.max_sites, &over);
    left_out.extend(unread.into_iter().map(|(file, volume)| (file.id, volume)));
    // A failed LIST says nothing of the files it would have listed, so what
    // is remembered of them stays. An entry is only ever consulted through a
    // listed file, so a stale one is harmless; a clean listing forgets it.
    if !listing.unlisted.is_empty() {
        left_out.extend(remembered);
    }
    for (nod, volumes) in unlisted {
        by_site.entry(nod).or_default().extend(volumes);
    }
    *cache.left_out.lock().unwrap_or_else(|e| e.into_inner()) = left_out;
    let mut catalog = derive_catalog(by_site, cache, rules.max_files);
    catalog.sites_over_cap = over.len();
    if rules.forget_after.is_some() {
        let now = Utc::now();
        // A volume stamped in the future would stand still as the newest.
        let newest = catalog.by_site_meta.values().filter_map(|meta| {
            let mut times = meta.times.iter().rev();
            times.find(|time| **time <= now).copied()
        });
        cache.sites.note_scan(
            |nod| catalog.by_site.contains_key(nod),
            listing.unlisted.is_empty() && !unread_files,
            newest.max(),
            std::time::Instant::now(),
        );
    }
    Ok(catalog)
}

/// The sites with volumes in the window that have no place among
/// [`CatalogRules::max_sites`] ([`sites_over_cap`], #1619): those of the
/// volumes read (`by_site`) and of the ones remembered (`unread`), beside the
/// sites `holding` a place. `replaced` is the catalog the scan replaces.
fn sites_past_cap(
    by_site: &HashMap<String, Vec<VolumeEntry>>,
    unread: &[(PendingFile, LeftOut)],
    filter: Option<TimeRange>,
    holding: &HashSet<String>,
    replaced: Option<&Catalog>,
    rules: &CatalogRules,
) -> HashSet<String> {
    let mut asking: HashMap<&str, usize> = HashMap::new();
    for (nod, volumes) in by_site {
        if !volumes.is_empty() {
            *asking.entry(nod).or_default() += volumes.len();
        }
    }
    for (_, volume) in unread {
        if time_within(volume.time, filter) {
            *asking.entry(&volume.nod).or_default() += 1;
        }
    }
    let known = |nod: &str| replaced.is_some_and(|catalog| catalog.by_site.contains_key(nod));
    sites_over_cap(&asking, holding, known, rules.max_sites)
}

/// The volumes `held`, the catalog the scan replaces, has inside the window
/// below the `unlisted` prefixes, whose LIST failed.
fn held_below(
    unlisted: &[ds_storage::object_store::path::Path],
    held: Option<&Catalog>,
    filter: Option<TimeRange>,
) -> HashMap<String, Vec<VolumeEntry>> {
    let mut by_site = HashMap::new();
    let below = |id: &str| unlisted.iter().any(|prefix| below_prefix(prefix, id));
    for (nod, volumes) in held.iter().flat_map(|held| &held.by_site) {
        let kept: Vec<VolumeEntry> = volumes
            .iter()
            .filter(|entry| below(&entry.id) && time_within(entry.volume.time, filter))
            .cloned()
            .collect();
        if !kept.is_empty() {
            by_site.insert(nod.clone(), kept);
        }
    }
    by_site
}

/// The remembered volumes that rank among their site's newest `max_files`
/// inside the window, against the volumes `by_site` holds, taken out of
/// `unread` for the scan to read. The ranking is [`derive_catalog`]'s. A site
/// in `over`, past the source's cap, gets none back.
///
/// None in steady state: a new volume only pushes them further out. One comes
/// back when a kept file is removed from the source.
fn back_in_catalog(
    by_site: &HashMap<String, Vec<VolumeEntry>>,
    unread: &mut Vec<(PendingFile, LeftOut)>,
    max_files: Option<usize>,
    filter: Option<TimeRange>,
    over: &HashSet<String>,
) -> Vec<(PendingFile, LeftOut)> {
    // A volume competing for its site's slots, and whether it is unread.
    type Competitor<'a> = (DateTime<Utc>, &'a str, bool);
    let mut sites: HashMap<&str, Vec<Competitor>> = HashMap::new();
    for (nod, list) in by_site {
        let held = list.iter().map(|e| (e.volume.time, e.id.as_str(), false));
        sites.entry(nod).or_default().extend(held);
    }
    for (file, volume) in unread.iter() {
        if time_within(volume.time, filter) && !over.contains(&volume.nod) {
            let competitor = (volume.time, file.id.as_str(), true);
            sites.entry(&volume.nod).or_default().push(competitor);
        }
    }
    let cap = max_files.unwrap_or(usize::MAX);
    let mut ranked_in = HashSet::new();
    for competitors in sites.values_mut() {
        competitors.sort_unstable();
        let newest = competitors.iter().rev().take(cap);
        ranked_in.extend(newest.filter(|c| c.2).map(|c| c.1.to_string()));
    }
    if ranked_in.is_empty() {
        return Vec::new();
    }
    let (back, rest): (Vec<_>, Vec<_>) = std::mem::take(unread)
        .into_iter()
        .partition(|(file, _)| ranked_in.contains(&file.id));
    *unread = rest;
    back
}

/// Whether `time` falls inside the inclusive `(start, end)` range. `None`
/// holds every time.
fn time_within(time: DateTime<Utc>, filter: Option<TimeRange>) -> bool {
    filter.is_none_or(|(start, end)| time >= start && time <= end)
}

/// Drop volumes whose nominal time falls outside the inclusive
/// `(start, end)` range into `left_out`. `None` keeps everything. Shared by
/// the local and remote scan arms so both apply the same `time_window`
/// semantics.
fn retain_within(
    by_site: &mut HashMap<String, Vec<VolumeEntry>>,
    filter: Option<TimeRange>,
    left_out: &mut HashMap<FileId, LeftOut>,
) {
    for (nod, list) in by_site {
        list.retain(|e| {
            let within = time_within(e.volume.time, filter);
            if !within {
                left_out.insert(e.id.clone(), LeftOut::of(nod, e));
            }
            within
        });
    }
}

/// Drop volumes whose file key does not name their radar as `[odim]
/// nod_key_pattern` says into `left_out` (#1619), so one producer's file
/// never appears under another's radar. Each is logged by the scan that reads
/// it; no later one does while it is unchanged.
fn retain_confirmed(
    collection_id: &str,
    by_site: &mut HashMap<String, Vec<VolumeEntry>>,
    rules: &CatalogRules,
    left_out: &mut HashMap<FileId, LeftOut>,
) {
    for (nod, list) in by_site {
        list.retain(|e| {
            let confirmed = rules.confirms(&e.id, nod);
            if !confirmed {
                tracing::warn!(
                    "[{collection_id}] skipping PVOL file `{}`: its NOD `{nod}` is not the \
                     radar its key names (`nod_key_pattern`)",
                    e.id
                );
                left_out.insert(e.id.clone(), LeftOut::of(nod, e));
            }
            confirmed
        });
    }
}

/// Pre-parse window test on a file's NAME: `false` only when the filename
/// carries a parseable timestamp that falls outside the inclusive range.
/// No filter, or no parseable timestamp, keeps the file — the post-parse
/// [`retain_within`] (which sees the volume's internal time) is the
/// authority; this only exists so out-of-window files are never opened
/// and HDF5-parsed in the first place (the same cost the remote arm's
/// candidate pre-filter avoids).
fn within_window_by_name(id: &str, filter: Option<TimeRange>) -> bool {
    match (filter, parse_key_timestamp(id)) {
        (Some((start, end)), Some(ts)) => ts >= start && ts <= end,
        _ => true,
    }
}

/// Whether `basename` names a polar volume a scan reads: a `.h5` file
/// (any case) that is not a publisher's temporary name. A volume written
/// as a hidden `.name.h5` and renamed once complete would otherwise be
/// HDF5-parsed truncated (#1009). Shared by [`enumerate_local`] and
/// [`enumerate_remote`].
fn is_volume_name(basename: &str) -> bool {
    let bytes = basename.as_bytes();
    bytes.len() >= 3
        && bytes[bytes.len() - 3..].eq_ignore_ascii_case(b".h5")
        && !temp_files::is_temporary(basename)
}

/// Enumerate `.h5` files directly in a local directory, skipping
/// temporary names ([`is_volume_name`]). Non-recursive.
fn enumerate_local(
    collection_id: &str,
    data_dir: &std::path::Path,
) -> Result<Vec<PendingFile>, EngineError> {
    let read_dir = std::fs::read_dir(data_dir).map_err(|e| {
        EngineError::Storage(DataServerError::Engine(format!(
            "[{collection_id}] failed to read PVOL directory `{}`: {e}",
            data_dir.display()
        )))
    })?;

    let mut pending = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let is_volume = path
            .file_name()
            .is_some_and(|name| is_volume_name(&name.to_string_lossy()));
        if !is_volume {
            continue;
        }
        // The one `stat` that tells a file from a directory also versions it.
        let Some(metadata) = std::fs::metadata(&path).ok().filter(|m| m.is_file()) else {
            continue;
        };
        let id = path.display().to_string();
        pending.push(PendingFile {
            id,
            spec: FetchSpec::Local(path),
            version: ObjectVersion {
                size: metadata.len(),
                last_modified: metadata.modified().ok().map(DateTime::<Utc>::from),
                e_tag: None,
            },
            revision: 0,
        });
    }
    Ok(pending)
}

/// Byte range of the acquisition timestamp in `basename`: the first run
/// of ≥ 12 consecutive ASCII digits, returned as `(start, end)`.
///
/// Handles both source layouts — FMI `202605150000_fivih_PVOL.h5`
/// (timestamp leads) and DMI `dkste_202512150405.vol.h5` (timestamp
/// follows the station code). The single source of truth for "where the
/// timestamp is," shared by [`parse_key_timestamp`] (which parses it) and
/// [`stream_key`] (which masks it) so the two can't silently diverge —
/// the bootstrap newest-per-stream reduction relies on the masked run
/// being exactly the parsed timestamp.
fn timestamp_run(basename: &str) -> Option<(usize, usize)> {
    let bytes = basename.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start >= 12 {
                return Some((start, i));
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Extract an acquisition timestamp from an object key by parsing the
/// leading 12 digits of its [`timestamp_run`] as `%Y%m%d%H%M` (UTC).
/// Returns `None` when the basename has no such run; the caller then
/// keeps the file and relies on the post-parse `time_window` filter.
fn parse_key_timestamp(key: &str) -> Option<DateTime<Utc>> {
    let basename = key.rsplit('/').next().unwrap_or(key);
    let (start, _) = timestamp_run(basename)?;
    chrono::NaiveDateTime::parse_from_str(&basename[start..start + 12], "%Y%m%d%H%M")
        .ok()
        .map(|t| t.and_utc())
}

/// A per-site/per-product grouping key for a remote object: the object's
/// basename with its acquisition-timestamp [`timestamp_run`] masked to
/// `#`, so every timestep of the same stream collapses to one key.
///
/// `202605150000_fivih_PVOL.h5` → `#_fivih_PVOL.h5`,
/// `dkste_202512150405.vol.h5` → `dkste_#.vol.h5`. A basename with no
/// timestamp run is its own stream (returned unchanged), which keeps it
/// from being dropped during the bootstrap newest-per-stream reduction.
fn stream_key(key: &str) -> String {
    let basename = key.rsplit('/').next().unwrap_or(key);
    match timestamp_run(basename) {
        Some((start, end)) => {
            let mut s = String::with_capacity(basename.len() - (end - start) + 1);
            s.push_str(&basename[..start]);
            s.push('#');
            s.push_str(&basename[end..]);
            s
        }
        None => basename.to_string(),
    }
}

/// Enumerate `.h5` objects under an S3/HTTP store's date-expanded
/// prefixes: the pending-file list, the optional `(start, end)` time filter
/// the window implies, and whether a prefix failed to list.
///
/// In [`ScanDepth::Bootstrap`] only the newest object per [`stream_key`]
/// (≈ one volume per radar) is returned, so a construction-time scan
/// downloads the minimum needed to discover and seed every site instead
/// of the whole window — the rest is filled by the background poll, which
/// scans in [`ScanDepth::Full`].
///
/// The prefixes are listed through the shared bounded-concurrent
/// [`list_prefixes`]. PVOL recognises files by the `.h5` suffix and a
/// timestamp run, not a `FilenameMatcher`, and many sites share each
/// timestamp, so it does not use the matcher scan's dedup and cap.
///
/// A prefix that fails to `list` (e.g. a date partition that doesn't
/// exist yet), one over the listing ceiling included (#1613), is logged and
/// skipped, and the volumes held below it stay. If *every* prefix fails the
/// call errors rather than silently returning an empty catalog. Mirrors
/// `catalog::scan_remote`'s error tolerance.
fn enumerate_remote(
    collection_id: &str,
    store: &ds_storage::DataStore,
    prefix_pattern: &str,
    time_window: &Option<TimeWindow>,
    depth: ScanDepth,
) -> Result<Listing, EngineError> {
    use ds_storage::object_store::path::Path as ObjectPath;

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

    // First pass: list the prefixes concurrently (the shared bounded LIST,
    // Critical Rule 9) and collect surviving `(key, timestamp)` candidates.
    // The bootstrap slot filter needs to see every candidate's timestamp
    // before it can pick the most-recent slots, so building the fetch
    // closures is deferred to the second pass below.
    let object_prefixes: Vec<ObjectPath> = prefixes
        .iter()
        .map(|prefix| ObjectPath::from(prefix.as_str()))
        .collect();
    let listings = list_prefixes(store, &object_prefixes)?;
    let mut candidates: Vec<(String, Option<DateTime<Utc>>, ObjectVersion)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut unlisted = Vec::new();

    for ((prefix, object_prefix), listed) in prefixes.iter().zip(&object_prefixes).zip(listings) {
        let listed = match listed {
            Ok(objects) => objects,
            Err(e) => {
                errors.push(format!("'{prefix}': {e}"));
                unlisted.push(object_prefix.clone());
                continue;
            }
        };
        for obj in listed {
            let key = obj.location.to_string();
            // The LIST is recursive: a volume staged in a hidden folder
            // below the prefix (rsync `--delay-updates`' `.~tmp~/`) is
            // still being written under its final name (#1029).
            if !is_volume_name(key.rsplit('/').next().unwrap_or(&key))
                || temp_files::in_hidden_folder(object_prefix.as_ref(), &key)
            {
                continue;
            }
            let ts = parse_key_timestamp(&key);
            // Drop out-of-window objects *before* fetching. A per-day
            // prefix lists a whole day (~288 files at 5-min cadence);
            // without this pre-filter every one would be downloaded and
            // HDF5-parsed just to be trimmed by `filter_catalog_by_time`
            // afterwards — gigabytes of needless transfer. A key whose
            // name carries no parseable timestamp falls through and is
            // caught by the post-parse window filter instead.
            if let (Some((start, end)), Some(ts)) = (time_filter, ts) {
                if ts < start || ts > end {
                    continue;
                }
            }
            if obj.size > MAX_REMOTE_FILE_SIZE {
                tracing::warn!(
                    "[{collection_id}] skipping oversized PVOL object `{key}` ({} bytes)",
                    obj.size
                );
                continue;
            }
            candidates.push((key, ts, ObjectVersion::from(&obj)));
        }
    }

    // Bootstrap: keep only the newest file per site — grouped by
    // `stream_key` (the basename with its timestamp masked), keeping the
    // greatest-timestamp entry in each group. This discovers every active
    // radar from its latest volume while downloading the theoretical
    // minimum (one file per site), and — unlike taking the latest N
    // slots — can't miss a radar whose newest upload lags the freshest
    // slot. `Option<DateTime>` orders `None < Some`, so a timestamp-less
    // key only wins its group if no dated key shares the stream.
    if depth == ScanDepth::Bootstrap {
        let mut latest: HashMap<String, usize> = HashMap::new();
        for (i, (key, ts, _)) in candidates.iter().enumerate() {
            latest
                .entry(stream_key(key))
                .and_modify(|best| {
                    if *ts > candidates[*best].1 {
                        *best = i;
                    }
                })
                .or_insert(i);
        }
        let mut keep: Vec<usize> = latest.into_values().collect();
        keep.sort_unstable();
        candidates = keep.into_iter().map(|i| candidates[i].clone()).collect();
    }

    // Second pass: turn each retained candidate into a remote fetch spec.
    // The actual download — with the size re-check that closes the
    // grow-between-list-and-get gap — happens concurrently in
    // `build_catalog` via `DataStore::get_many(.., Some(MAX_REMOTE_FILE_SIZE))`.
    let pending: Vec<PendingFile> = candidates
        .into_iter()
        .map(|(key, _, version)| PendingFile {
            id: key.clone(),
            spec: FetchSpec::Remote { key },
            version,
            revision: 0,
        })
        .collect();

    if pending.is_empty() && !errors.is_empty() {
        return Err(EngineError::Storage(DataServerError::Engine(format!(
            "[{collection_id}] all {} PVOL S3 prefix scan(s) failed: {}",
            errors.len(),
            errors.join("; ")
        ))));
    }
    if !errors.is_empty() {
        tracing::warn!(
            "[{collection_id}] {} PVOL S3 prefix scan(s) failed (kept {} object(s) from the \
             rest): {}",
            errors.len(),
            pending.len(),
            errors.join("; ")
        );
    }
    Ok(Listing {
        pending,
        time_filter,
        unlisted,
    })
}

/// Parse the enumerated pending files (reusing cached parses) and group
/// the volumes by `site.nod`. A file that fails to fetch or parse is
/// logged and skipped — it does not sink the whole scan. The grouped
/// map is finalised (sorted, capped, metadata-derived) by
/// [`derive_catalog`].
///
/// A cached parse answers only for the version it was read as (#294): a file
/// whose listing no longer matches was rewritten in place, and is read again
/// and replaces it. While that read or parse fails (a file listed half
/// written, a store that does not answer) the volume held stays served, and
/// the next scan tries again.
///
/// Each pending file is counted in `cache`'s counts (#193): taken from the
/// parse cache, or read and then parsed, or failed to read or to parse.
///
/// Returns the volumes by site, and the files whose read failed.
fn build_catalog(
    collection_id: &str,
    pending: Vec<PendingFile>,
    source: &Source,
    cache: &ParseCache,
    prewarm: &Prewarm,
    cells_after: Option<&Catalog>,
) -> (HashMap<String, Vec<VolumeEntry>>, Vec<FileId>) {
    use ds_storage::object_store::path::Path as ObjectPath;

    let counts = &cache.counts;
    let parse = |id: &str, version: &ObjectVersion, revision: u64, bytes: &Bytes| {
        let volume = parse_and_cache(collection_id, id, version, revision, bytes, &cache.volumes);
        match volume {
            Some(_) => counts.parsed(),
            None => counts.parse_failed(),
        }
        volume
    };

    // The single source store backs every remote fetch (a scan has exactly
    // one `Source`); `None` for a local source, whose files are read inline.
    let store = match source {
        Source::Remote { store, .. } => Some(store),
        Source::Local { .. } => None,
    };

    let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
    // Remote keys needing a fetch, gathered for one bounded-concurrent
    // download pass against the scan's single source `store`.
    let mut remote_fetch: Vec<(FileId, ObjectPath, ObjectVersion, u64)> = Vec::new();
    // The volumes held of files rewritten since, until their reads replace
    // them.
    let mut superseded: HashMap<FileId, Arc<PolarVolume>> = HashMap::new();
    let mut read_failed: Vec<FileId> = Vec::new();

    for file in pending {
        let PendingFile {
            id,
            spec,
            version,
            mut revision,
        } = file;
        // Cache hit — reuse the parsed volume, no fetch.
        let cached = {
            let guard = cache.volumes.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&id).cloned()
        };
        if let Some(v) = cached {
            if v.version
                .as_ref()
                .is_some_and(|read| read.matches(&version))
            {
                counts.cached();
                insert_volume(collection_id, &mut by_site, id, v);
                continue;
            }
            tracing::debug!("[{collection_id}] PVOL file `{id}` was rewritten; reading it again");
            revision = revision_of(&version);
            superseded.insert(id.clone(), v);
        }
        match spec {
            // Local reads are cheap; do them inline.
            FetchSpec::Local(path) => match std::fs::read(&path).map(Bytes::from) {
                Ok(bytes) => {
                    if let Some(v) = parse(&id, &version, revision, &bytes) {
                        superseded.remove(&id);
                        // Prime the pixel cache from the bytes still in hand
                        // (#472): off-peak the page cache for these files is
                        // routinely reclaimed, so without this the first
                        // render of each new timestep pays a cold disk read
                        // + parse on a render permit (~2–3 s p99 spikes when
                        // that read was the whole file, before #1047).
                        // Only reached for parse-cache misses: steady-state
                        // polls warm just the new files. A PROCESS START warms
                        // the whole retained window once (every file is a
                        // parse miss then; decode cost rides on the full parse
                        // the local bootstrap already pays, bounded by
                        // `max_files`/`time_window`). A RELOAD re-parses (the
                        // engine's parse cache is per-engine) but re-warms
                        // nothing — `PIXEL_CACHE` is process-global and
                        // cache ids (path and listed version) are
                        // reload-stable for an unchanged file, so the
                        // `contains` skip inside `prewarm_pixels` no-ops it.
                        prewarm_pixels(source, &id, &v, &bytes, prewarm);
                        if newest_of_site(cells_after, &v) {
                            crate::cells::warm_from_bytes(source, &id, &v, &bytes);
                        }
                        insert_volume(collection_id, &mut by_site, id, v);
                    }
                }
                Err(e) => {
                    counts.read_failed(1);
                    tracing::warn!("[{collection_id}] skipping PVOL file `{id}`: {e}");
                    read_failed.push(id);
                }
            },
            // Defer remote reads to the concurrent batch below.
            FetchSpec::Remote { key } => {
                remote_fetch.push((id, ObjectPath::from(key.as_str()), version, revision));
            }
        }
    }

    let keep_superseded =
        |by_site: &mut HashMap<String, Vec<VolumeEntry>>,
         superseded: HashMap<FileId, Arc<PolarVolume>>| {
            for (id, volume) in superseded {
                insert_volume(collection_id, by_site, id, volume);
            }
        };

    // A `Remote` spec can only come from a `Source::Remote` scan, which
    // always passes its store — so this is unreachable in practice; guard
    // rather than `expect` so a future refactor degrades to a warning, not
    // a panic.
    let Some(store) = store else {
        if !remote_fetch.is_empty() {
            tracing::warn!(
                "[{collection_id}] {} remote PVOL file(s) enumerated without a store — skipped",
                remote_fetch.len()
            );
        }
        counts.read_failed(remote_fetch.len());
        read_failed.extend(remote_fetch.into_iter().map(|(id, ..)| id));
        keep_superseded(&mut by_site, superseded);
        return (by_site, read_failed);
    };

    // Download the remote misses concurrently, in `FETCH_CONCURRENCY`-sized
    // chunks. `get_many` returns a whole chunk's raw bytes together, so
    // peak memory is ~one chunk of volumes resident at once; those are
    // parsed into compact `PolarVolume`s and the chunk's bytes freed before
    // the next chunk is fetched. This parallelises the dominant scan cost —
    // the per-file S3 download — turning a sequential ~N×RTT stall into
    // ~N/concurrency. The scan runs on the poll runtime or at engine
    // construction, never for a request, so each file gets the background
    // budget: a stalled attempt is retried instead of dropping the volume
    // until the next poll (#1011).
    // Background work no request waits on (#1530).
    let store = store.clone().for_background();
    for chunk in remote_fetch.chunks(FETCH_CONCURRENCY) {
        let paths: Vec<ObjectPath> = chunk.iter().map(|(_, p, ..)| p.clone()).collect();
        let results = match store.get_many_with_budget(
            &paths,
            FETCH_CONCURRENCY,
            Some(MAX_REMOTE_FILE_SIZE),
            ds_storage::FetchBudget::Background,
        ) {
            Ok(r) => r,
            Err(e) => {
                counts.read_failed(chunk.len());
                tracing::warn!("[{collection_id}] PVOL batch fetch failed: {e}");
                read_failed.extend(chunk.iter().map(|(id, ..)| id.clone()));
                continue;
            }
        };
        for ((id, _, version, revision), res) in chunk.iter().zip(results) {
            match res {
                Ok(bytes) => {
                    if let Some(v) = parse(id, version, *revision, &bytes) {
                        superseded.remove(id);
                        // Prime the pixel cache from the bytes still in hand
                        // (background runtime), so the first interactive render
                        // of this newly-fetched volume is a cache hit instead
                        // of a cold S3 read on a render permit (#461; the
                        // local arm does the same — #472).
                        prewarm_pixels(source, id, &v, &bytes, prewarm);
                        if newest_of_site(cells_after, &v) {
                            crate::cells::warm_from_bytes(source, id, &v, &bytes);
                        }
                        insert_volume(collection_id, &mut by_site, id.clone(), v);
                    }
                }
                Err(e) => {
                    counts.read_failed(1);
                    tracing::warn!("[{collection_id}] skipping PVOL file `{id}`: {e}");
                    read_failed.push(id.clone());
                }
            }
        }
    }

    keep_superseded(&mut by_site, superseded);
    (by_site, read_failed)
}

/// Whether a poll's freshly downloaded `volume` is newer than every volume
/// the catalog it replaces (`previous`) holds for its site: in steady state
/// the one new scan per site and poll, which the `CELLS` layer's next tiles
/// all track (#1155). Older downloads (a first poll backfilling history
/// after the bootstrap scan) and new sites are left to
/// [`crate::cells::warm_windows`], which goes newest first and is bounded.
fn newest_of_site(previous: Option<&Catalog>, volume: &PolarVolume) -> bool {
    previous
        .zip(volume.site.nod.as_ref())
        .and_then(|(catalog, nod)| catalog.by_site.get(nod)?.last())
        .is_some_and(|newest| volume.time > newest.volume.time)
}

/// Parse `bytes` into a `PolarVolume`, insert into the shared parse cache
/// keyed by `id`, and return the shared handle. A parse failure is logged
/// and yields `None` (the file is skipped, not fatal to the scan).
///
/// Each moment also records the byte spans its decode reads
/// ([`crate::layout::probe`], #1047), from the bytes in hand, so that a cold
/// pixel miss fetches those ranges rather than the whole file. `version` is
/// the file as the scan listed it, `revision` its [`PolarVolume::revision`].
fn parse_and_cache(
    collection_id: &str,
    id: &str,
    version: &ObjectVersion,
    revision: u64,
    bytes: &Bytes,
    cache: &Mutex<HashMap<FileId, Arc<PolarVolume>>>,
) -> Option<Arc<PolarVolume>> {
    match read_polar_volume(bytes) {
        Ok(mut v) => {
            v.version = Some(version.clone());
            v.revision = revision;
            let probed = crate::layout::probe(bytes, &mut v);
            let moments: usize = v.sweeps.iter().map(|s| s.moments.len()).sum();
            if probed < moments {
                tracing::debug!(
                    "[{collection_id}] PVOL `{id}`: {probed} of {moments} moments range-readable"
                );
            }
            if let Some(unsupported) = unsupported_moments(&v) {
                tracing::warn!(
                    "[{collection_id}] PVOL `{id}`: {unsupported} have an unsupported pixel \
                     type and are served as nodata"
                );
            }
            let v = Arc::new(v);
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_string(), v.clone());
            Some(v)
        }
        Err(e) => {
            tracing::warn!("[{collection_id}] skipping PVOL file `{id}`: parse failed: {e}");
            None
        }
    }
}

/// The moments of `volume` whose pixel type no decode accepts
/// ([`PolarMoment::cell_bytes`] 0), as `N of M moments (QUANTITIES)`, or
/// `None` when all decode. The scan keeps such a volume, whose other moments
/// are fine, so [`parse_and_cache`] says it once per parsed file (#295).
fn unsupported_moments(volume: &PolarVolume) -> Option<String> {
    let moments = || volume.sweeps.iter().flat_map(|s| &s.moments);
    let unsupported = || moments().filter(|m| m.cell_bytes == 0);
    let quantities: std::collections::BTreeSet<&str> =
        unsupported().map(|m| m.quantity.as_str()).collect();
    (!quantities.is_empty()).then(|| {
        format!(
            "{} of {} moments ({})",
            unsupported().count(),
            moments().count(),
            quantities.into_iter().collect::<Vec<_>>().join(", ")
        )
    })
}

/// Pre-decode the lowest `n_sweeps` elevation sweeps' moments of a
/// freshly-parsed volume into [`PIXEL_CACHE`], straight from the `bytes` the
/// scan already holds (so no extra fetch or re-read), on the background poll
/// runtime.
///
/// This is the poll-time half of the lazy-pixel design (#289): the catalog
/// holds metadata only and a moment's array is normally read on its first
/// render — a cold read + HDF5 open performed **while holding a render
/// semaphore permit**, of the moment's byte ranges when the scan recorded
/// them (#1047), else of the whole `.h5`. Both source kinds need the
/// warm-up:
///
/// - **Remote (#461):** under a burst (a client animating the latest N
///   timesteps) the cold S3 downloads contend and some requests are cut off
///   by the front proxy with an empty body before the slow render finishes —
///   the "missing timestep" frames.
/// - **Local (#472):** off-peak, the OS page cache for a 20–40 MB volume is
///   routinely reclaimed, so the first render of each new timestep pays a
///   genuinely cold disk read + full-structure parse — observed as recurring
///   night-time p99 spikes to ~2–3 s on otherwise-idle prod. (The original
///   "local re-reads hit the page cache" assumption only holds while traffic
///   keeps the files hot.)
///
/// Priming the base tilt here turns that first render into a cache hit.
///
/// Best-effort and purely additive: it never marks a moment known-bad (a
/// transient background decode hiccup must not blacklist a moment for
/// requests) and skips any moment already resident (a volume read again, by
/// a reload's new engine or on returning to the catalog, keeps its primed
/// pixels — see [`PixelCache::contains`]). Which moments: see
/// [`prewarm_requests`].
/// Overflow of the byte-bounded cache evicts like any other entry.
fn prewarm_pixels(
    source: &Source,
    file_id: &str,
    volume: &PolarVolume,
    bytes: &Bytes,
    prewarm: &Prewarm,
) {
    if prewarm.sweeps == 0 || PIXEL_CACHE.capacity() == 0 {
        return;
    }
    let cache_id = pixel_cache_id(source, file_id, volume.version.as_ref());
    let requests: Vec<(&str, usize, usize)> = prewarm_requests(volume, prewarm)
        .into_iter()
        // Skip moments a request (or an earlier scan) already cached, so a
        // volume read again doesn't re-decode them. Advisory, not a hard
        // guard: a concurrent insert between this `contains` and the
        // `insert` below at worst re-decodes once (pixel arrays are immutable,
        // so the overwrite is identical) — never incorrect.
        .filter(|(path, _, _)| !PIXEL_CACHE.contains(&cache_id, path))
        .collect();
    if requests.is_empty() {
        return;
    }
    match crate::pvol::read_moments_pixels(bytes, requests) {
        Ok(decoded) => {
            for (path, px) in decoded {
                PIXEL_CACHE.insert(&cache_id, &path, Arc::new(px));
            }
        }
        // The file just parsed in `parse_and_cache`, so a re-open failure here
        // is genuinely anomalous — `warn!` (not `debug!`) so a regression where
        // pre-warm silently fails for every polled volume, re-opening the
        // dropped-frame problem, is observable. The moments still fall back to
        // the lazy request path; only the warm-ahead is lost.
        Err(e) => tracing::warn!("[pvol] pixel pre-warm skipped for `{file_id}`: {e}"),
    }
}

/// What each scan pre-decodes into the pixel cache ([`prewarm_pixels`]):
/// the lowest `sweeps` sweeps (`[odim] prewarm_sweeps`, #461/#472) of the
/// configured quantities (`[odim] prewarm_quantities`, #1046).
#[derive(Clone, Debug)]
pub(crate) struct Prewarm {
    /// Lowest sweeps decoded per volume; `0` disables the pre-warm.
    sweeps: usize,
    /// The quantities to decode; `None` is the volume's default quantity.
    quantities: Option<Arc<[String]>>,
}

impl Prewarm {
    /// The pre-warm `config` asks for. An empty quantity name is an error.
    fn from_config(config: &ds_core::config::OdimConfig) -> Result<Self, EngineError> {
        let quantities = config.prewarm_quantities.as_deref();
        if quantities.is_some_and(|q| q.iter().any(|q| q.trim().is_empty())) {
            return Err(EngineError::EmptyPrewarmQuantity);
        }
        Ok(Prewarm {
            sweeps: config.prewarm_sweeps,
            quantities: quantities.map(Arc::from),
        })
    }

    /// The default quantity of the lowest `sweeps` sweeps.
    fn default_quantity(sweeps: usize) -> Self {
        Prewarm {
            sweeps,
            quantities: None,
        }
    }
}

/// The moments [`prewarm_pixels`] decodes: the lowest `prewarm.sweeps`
/// sweeps (sweeps are stored elevation-ascending), and of those only the
/// configured quantities (#1046) that the volume carries, else the volume's
/// default quantity ([`default_quantity_of`]), which is what an unqualified
/// WMS/Maps/Tiles layer renders: the base-reflectivity animation view.
///
/// Not every moment of the base sweep (#992): an FMI base sweep carries
/// about a dozen, so warming them all wrote several times the bytes any
/// animation reads and pushed the reflectivity frames out of the pixel
/// cache. Other quantities, other WMS layers and EDR read lazily on first
/// use and are cached from then on; a collection whose clients animate
/// another quantity names it in `prewarm_quantities`.
fn prewarm_requests<'v>(
    volume: &'v PolarVolume,
    prewarm: &Prewarm,
) -> Vec<(&'v str, usize, usize)> {
    prewarm_moments(volume, prewarm)
        .into_iter()
        .map(|(s, m)| (m.dataset_path.as_str(), s.nrays, s.nbins))
        .collect()
}

/// The moments [`prewarm_requests`] names, each with its sweep: what the
/// pre-warm decodes and the pre-warm floor counts (#1309).
fn prewarm_moments<'v>(
    volume: &'v PolarVolume,
    prewarm: &Prewarm,
) -> Vec<(&'v Sweep, &'v PolarMoment)> {
    let mut present: Vec<&str> = volume
        .sweeps
        .iter()
        .flat_map(|s| s.moments.iter().map(|m| m.quantity.as_str()))
        .collect();
    present.sort_unstable();
    present.dedup();
    let default = default_quantity_of(&present);
    let warmed = |quantity: &str| match &prewarm.quantities {
        Some(listed) => listed.iter().any(|q| q == quantity),
        None => default == Some(quantity),
    };
    volume
        .sweeps
        .iter()
        .take(prewarm.sweeps)
        .flat_map(|s| s.moments.iter().map(move |m| (s, m)))
        .filter(|(_, m)| warmed(&m.quantity))
        .collect()
}

/// How the pixel cache's floor is computed (#1309), for every PVOL source.
const PREWARM_FLOOR_RULE: &str = "2 × the pre-warm set: retained volumes × pre-warm sweeps × \
                                  quantities × sweep bytes, summed over sources";

/// `catalog`'s floor on the pixel cache (#1309): twice the entries the
/// pre-warm puts there for the volumes the catalog retains, each weighed
/// as the cache weighs it, from the moments' sizes and cell types
/// ([`PolarMoment::cell_bytes`]) without decoding any. Below it, pre-warmed
/// sweeps evict each other before a request reads them (#476). A floor:
/// the requests' own moments come on top.
fn prewarm_floor(source: &Source, catalog: &Catalog, prewarm: &Prewarm) -> CacheDemand {
    let (mut bytes, mut moments, mut volumes) = (0u64, 0u64, 0u64);
    let mut quantities = BTreeSet::new();
    for entry in catalog.by_site.values().flatten() {
        volumes += 1;
        let cache_id = pixel_cache_id(source, &entry.id, entry.volume.version.as_ref());
        for (sweep, moment) in prewarm_moments(&entry.volume, prewarm) {
            let pixels = (sweep.nrays * sweep.nbins) as u64 * u64::from(moment.cell_bytes);
            bytes += crate::pixel_cache::entry_weight(&cache_id, &moment.dataset_path, pixels);
            moments += 1;
            quantities.insert(moment.quantity.as_str());
        }
    }
    CacheDemand::floor(
        crate::pixel_cache::prewarm_floor(bytes),
        PREWARM_FLOOR_RULE,
        "[memory.caches] pvol_pixel",
    )
    .input("sites", catalog.by_site.len() as u64)
    .input("volumes", volumes)
    .input("sweeps", prewarm.sweeps as u64)
    .input("quantities", quantities.len() as u64)
    .input("sweep_bytes", bytes / moments.max(1))
}

/// The quantity an unqualified request renders, from a site's or volume's
/// alphabetically sorted quantity list: corrected reflectivity `DBZH`, then
/// total `TH`, else the first. One home for the rule, so the advertised
/// default, the bare-layer render and the poll-time pre-warm cannot drift.
fn default_quantity_of<Q: AsRef<str>>(sorted_quantities: &[Q]) -> Option<&str> {
    ["DBZH", "TH"]
        .into_iter()
        .find_map(|preferred| {
            sorted_quantities
                .iter()
                .map(AsRef::as_ref)
                .find(|q| *q == preferred)
        })
        .or_else(|| sorted_quantities.first().map(AsRef::as_ref))
}

/// Group one parsed volume under its radar `nod`, applying the
/// URL-safety guard. A volume with no NOD, or a NOD that isn't a clean
/// URL path segment, is logged and dropped (never registered).
fn insert_volume(
    collection_id: &str,
    by_site: &mut HashMap<String, Vec<VolumeEntry>>,
    id: FileId,
    volume: Arc<PolarVolume>,
) {
    let Some(nod) = volume.site.nod.clone() else {
        tracing::warn!(
            "[{collection_id}] skipping PVOL file `{id}`: no NOD identifier in /what/source"
        );
        return;
    };

    // The NOD becomes part of a URL-routed collection id (`{base}-{nod}`)
    // and a WMS `LAYERS` token, so reject anything that isn't a clean
    // path segment. ODIM NODs are spec'd as 5 ASCII-alphanumeric chars
    // (2-letter country + 3-letter station), so this only fires on a
    // malformed/adversarial file (a longer one would also make a long
    // collection id and metric label, #1619) — a NOD with `/` would make the
    // collection permanently unreachable (Axum stops `{id}` at the first
    // `/`), and `?`/`#`/space/non-ASCII would corrupt routing or the IRI.
    if !is_url_safe_nod(&nod) {
        let shown: String = nod.chars().take(2 * MAX_NOD_LEN).collect();
        tracing::warn!(
            "[{collection_id}] skipping PVOL file `{id}`: NOD {shown:?} is not 1 to \
             {MAX_NOD_LEN} ASCII alphanumeric characters"
        );
        return;
    }

    by_site
        .entry(nod)
        .or_default()
        .push(VolumeEntry { id, volume });
}

/// Finalise the grouped volume map into a [`Catalog`]: sort and cap each
/// site's list, evict stale parse-cache entries, and derive per-site
/// metadata. There is no aggregate/union metadata — each
/// radar site is its own collection, served by a [`PolarVolumeSiteView`].
///
/// `max_files` caps each site to its most-recent N volumes, one per file —
/// an archive directory (or a wide S3 `time_window`) must not load and cache
/// every file. What it trims goes to `cache`'s [`LeftOut`] memory, so a later
/// scan does not read it again (#1398).
fn derive_catalog(
    mut by_site: HashMap<String, Vec<VolumeEntry>>,
    cache: &ParseCache,
    max_files: Option<usize>,
) -> Catalog {
    // Sort each site's volumes by time ascending, then cap to the
    // most-recent `max_files`. Files of one time (a volume split over
    // several) rank by id, so the cap's cut does not depend on the order
    // they were read in, nor differ from the ranking in `back_in_catalog`.
    let left_out_bytes = {
        let mut left_out = cache.left_out.lock().unwrap_or_else(|e| e.into_inner());
        for (nod, list) in &mut by_site {
            list.sort_by(|a, b| (a.volume.time, &a.id).cmp(&(b.volume.time, &b.id)));
            if let Some(cap) = max_files {
                let over = list.len().saturating_sub(cap);
                for trimmed in list.drain(..over) {
                    let volume = LeftOut::of(nod, &trimmed);
                    left_out.insert(trimmed.id, volume);
                }
            }
        }
        ds_core::heap::HeapSize::heap_size(&*left_out)
    };
    // An S3 `time_window` filter can empty a site's list entirely.
    by_site.retain(|_, list| !list.is_empty());

    // Evict parse-cache entries the catalog no longer references —
    // files dropped from the source, plus volumes aged out of a site's
    // `max_files` window. `kept` is a set, so this is O(cache).
    let cache_bytes = {
        let kept: HashSet<&FileId> = by_site.values().flatten().map(|e| &e.id).collect();
        let mut guard = cache.volumes.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|k, _| kept.contains(k));
        // Its table and keys; its volumes are the catalog's, counted below.
        ds_core::heap::hash_table::<(FileId, Arc<PolarVolume>)>(guard.capacity())
            + guard
                .keys()
                .map(ds_core::heap::HeapSize::heap_size)
                .sum::<usize>()
    };

    // Per-site metadata snapshots: one `SiteMeta` per site so
    // each `PolarVolumeSiteView` answers capability queries scoped to its
    // own radar without re-deriving from sweeps per request.
    let by_site_meta: HashMap<String, SiteMeta> = by_site
        .iter()
        .filter_map(|(nod, list)| Some((nod.clone(), derive_site_meta(nod, list)?)))
        .collect();

    // Precompute the network-inventory FeatureEngine's per-request answers once
    // here (on the background poll runtime), so the request path is O(1) reads.
    let mut sorted_nods: Vec<String> = by_site_meta.keys().cloned().collect();
    sorted_nods.sort();
    let features_extent = features_extent_of(&by_site_meta);
    let features_time = features_time_of(&by_site_meta);
    let feature_version = feature_version_of(&sorted_nods, &by_site_meta);

    // Each site's snapshot `Arc`, once: every view of the site shares it.
    let snapshot_bytes = by_site_meta
        .values()
        .map(|meta| ds_core::heap::HeapSize::heap_size(&meta.raster_info))
        .sum::<usize>();
    let heap_bytes = cache_bytes
        + left_out_bytes
        + catalog_bytes(&by_site, &by_site_meta)
        + snapshot_bytes
        + ds_core::heap::HeapSize::heap_size(&sorted_nods);
    let volumes = by_site.values().map(Vec::len).sum();
    Catalog {
        by_site,
        by_site_meta,
        sorted_nods,
        features_extent,
        features_time,
        feature_version,
        heap_bytes: heap_bytes as u64,
        snapshot_bytes: snapshot_bytes as u64,
        volumes,
        sites_over_cap: 0,
    }
}

/// The estimated heap of a catalog's per-site parts (#1307): the volume
/// lists, each parsed volume once (the parse cache shares the same `Arc`s),
/// and the per-site metadata.
fn catalog_bytes(
    by_site: &HashMap<String, Vec<VolumeEntry>>,
    by_site_meta: &HashMap<String, SiteMeta>,
) -> usize {
    use ds_core::heap::{hash_table, HeapSize};
    use std::mem::size_of;
    let volumes = by_site
        .values()
        .flatten()
        .map(|e| e.id.heap_size() + e.volume.heap_size())
        .sum::<usize>();
    let lists = hash_table::<(String, Vec<VolumeEntry>)>(by_site.capacity())
        + by_site
            .iter()
            .map(|(nod, list)| nod.heap_size() + list.capacity() * size_of::<VolumeEntry>())
            .sum::<usize>();
    let metas = hash_table::<(String, SiteMeta)>(by_site_meta.capacity())
        + by_site_meta
            .iter()
            .map(|(nod, meta)| nod.heap_size() + site_meta_bytes(meta))
            .sum::<usize>();
    volumes + lists + metas
}

/// Derive one site's [`SiteMeta`] from its time-sorted volume list.
///
/// Returns `None` for a site whose most-recent volume has no sweeps or no
/// moment datasets (an entirely malformed file) — such a site is dropped
/// from `by_site_meta` and is never registered as a collection.
fn derive_site_meta(nod: &str, list: &[VolumeEntry]) -> Option<SiteMeta> {
    let latest = list.last()?;
    let site = &latest.volume.site;

    // Map/WMS + EDR quantity set: the **union** of every sweep's moments
    // (bare, no `<nod>:` prefix). Title is just the quantity — the per-site
    // collection already carries the place name. The union (not just the
    // lowest sweep) is deliberate: a moment that only appears on higher
    // sweeps (split-cut scan strategies) is still queryable by EDR
    // (`resolve_quantities` unions across sweeps) and renderable by WMS
    // (`polar_sample` searches every sweep that carries the quantity), so
    // the advertised list must include it — otherwise EDR and WMS would
    // report contradictory parameter sets for the same collection. EDR
    // judges `parameter-name` against this list (`resolve_quantities`).
    let quantities = quantities_of([&*latest.volume]);
    // A volume with sweep structs but no moment datasets in any of them
    // (a malformed file) yields no quantities. Exclude such a site rather
    // than register a zero-parameter collection whose default WMS layer is
    // broken and whose every render 400s — `sweeps.first()?` above only
    // guards the no-sweeps case, not the no-moments case.
    if quantities.is_empty() {
        let nod = site.nod.as_deref().unwrap_or("?");
        tracing::warn!(
            "PVOL site `{nod}`: latest volume has sweeps but no moment data — \
             excluding from registered sites"
        );
        return None;
    }
    // Title is the human-readable label from the ODIM quantity dictionary
    // (acronym + name); the name stays the bare quantity so the
    // parameter id / WMS `<Name>` token is unchanged.
    let mut parameters: Vec<ds_core::map_engine::ParameterInfo> = quantities
        .iter()
        .map(|q| ds_core::map_engine::ParameterInfo {
            name: q.clone(),
            title: quantities::quantity_label(q),
            unit: quantities::quantity_unit(q).to_string(),
        })
        .collect();

    // Coverage radius = the **maximum** range-gate reach across all sweeps
    // (skipping sweeps with a malformed `rscale`). Quantities are unioned
    // across sweeps, so a moment may live only on a longer-range higher
    // sweep; using the lowest sweep's radius alone would wrongly reject an
    // in-range query for such a quantity. `None` only when *no* sweep has
    // usable geometry. `spatial_extent` derives from the same radius so the
    // advertised extent covers the union of sweep ranges.
    let coverage_radius_m = latest
        .volume
        .sweeps
        .iter()
        .filter_map(|s| {
            let r = s.nbins as f64 * s.rscale + s.rstart;
            (s.rscale.is_finite() && s.rscale > 0.0 && r.is_finite() && r > 0.0).then_some(r)
        })
        .max_by(f64::total_cmp);
    let spatial_extent = coverage_radius_m.map(|r| site_coverage_bbox(site.lon, site.lat, r));
    let sweep_range = |s: &Sweep| {
        let r = s.nbins as f64 * s.rscale + s.rstart;
        (s.rscale.is_finite() && s.rscale > 0.0 && r.is_finite() && r > 0.0).then_some(r)
    };
    let sweeps = &latest.volume.sweeps;
    let lowest_sweep = sweeps
        .iter()
        .filter(|s| s.elangle.is_finite())
        .min_by(|a, b| a.elangle.total_cmp(&b.elangle));
    let lowest_sweep_range_m = lowest_sweep.and_then(sweep_range);
    let nyquist = sweeps
        .iter()
        .filter(|s| s.elangle.is_finite())
        .map(|s| (round_elevation(s.elangle), s.how.nyquist))
        .collect();
    let mut quality_tasks: Vec<String> = sweeps
        .iter()
        .flat_map(|s| {
            let moments = s.moments.iter().flat_map(|m| &m.quality);
            s.quality.iter().chain(moments)
        })
        .filter_map(|q| q.task.clone())
        .collect();
    quality_tasks.sort_unstable();
    quality_tasks.dedup();

    let mut times: Vec<DateTime<Utc>> = list.iter().map(|e| e.volume.time).collect();
    times.sort_unstable();
    times.dedup();

    // Elevation-angle axis from the most-recent volume's sweeps, rounded
    // and deduped — see the matching union derivation above.
    let mut levels: Vec<f64> = latest
        .volume
        .sweeps
        .iter()
        .map(|s| round_elevation(s.elangle))
        .collect();
    levels.retain(|v| v.is_finite());
    levels.sort_by(f64::total_cmp);
    levels.dedup();
    let vertical =
        (!levels.is_empty()).then(|| VerticalDimension::new(VerticalKind::ElevationAngle, levels));

    // Pre-build the 3D Tiles metadata snapshot once per catalog rebuild so the
    // per-request `volume_info()` is an O(1) Arc clone (#211). The advertised
    // default is the *same* value `read_point_cloud` and `get_raster_tile`
    // default to (all read `volume_info.default_quantity`), so an unqualified
    // request renders exactly what the metadata advertises.
    //
    // Prefer reflectivity — corrected `DBZH`, then total `TH` — as the default
    // product. A bare `quantities.first()` is alphabetical, so a dual-pol volume
    // whose moments sort `CCORH` < `DBZH` (e.g. SMHI) would default to a
    // clutter-correction quality field: defined across the *whole* volume
    // ("full cones") with near-zero values that wash out to white on the dBZ
    // colormap. Every quantity stays selectable; only the default changes.
    let default_quantity = default_quantity_of(&quantities)
        .map(str::to_string)
        .unwrap_or_default();
    let default_unit = quantities::quantity_unit(&default_quantity).to_string();
    // 3D Tiles coverage region: the WGS84 coverage bbox (→ radians) plus a
    // generous vertical span (antenna height up to a 25 km ceiling — above any
    // radar echo and the `volume_point_cloud` height range). It only needs to
    // *contain* the sampled cloud, so a slight over-estimate is fine.
    // Approximation: 3D Tiles heights are ellipsoidal but ODIM `site.height` is
    // orthometric (above MSL); the geoid offset (~tens of m in Finland) is
    // swamped by the 25 km ceiling, so this is harmless for culling — but the
    // same approximation applies to the point altitudes in `volume_point_cloud`.
    let region = spatial_extent.map(|[w, s, e, n]| {
        [
            w.to_radians(),
            s.to_radians(),
            e.to_radians(),
            n.to_radians(),
            site.height,
            site.height + 25_000.0,
        ]
    });
    let volume_info = Arc::new(VolumeInfo {
        quantities: parameters
            .iter()
            .map(|p| (p.name.clone(), p.title.clone()))
            .collect(),
        times: times.clone(),
        revisions: list
            .iter()
            .filter(|e| e.volume.revision != 0)
            .map(|e| (e.volume.time, e.volume.revision))
            .collect(),
        default_quantity,
        default_unit,
        region,
        // PVOL site views implement `read_voxel_grid`, so the isosurface
        // representation is available; the origin is the antenna (the point the
        // voxel grid — and thus the isosurface mesh — is built relative to).
        voxel_grid: Some(ds_core::volume::VoxelGridCaps {
            origin: [site.lon, site.lat, site.height],
            // Cylinder extents for the voxel 3D Tiles bounding volume — the same
            // ground-coverage radius the grid sampler uses (so the bounding
            // cylinder matches the grid exactly) and the shared height ceiling.
            radius_m: coverage_radius_m.unwrap_or(0.0),
            height_m: VOXEL_HEIGHT_CEILING_M,
        }),
    });

    // Derived storm-cell overlay layer (#367), appended AFTER `volume_info`
    // captured its clone of `parameters`: CELLS is a WMS/Maps/Tiles map
    // layer only — not an EDR quantity (those come from `quantities`) and
    // not a 3D Tiles quantity. Only for sites with a reflectivity moment to
    // derive cells from (the same dBZ gate `cell_product` enforces).
    if quantities
        .iter()
        .any(|q| quantities::quantity_unit(q) == "dBZ")
    {
        parameters.push(ds_core::map_engine::ParameterInfo {
            name: crate::cells::CELLS_PARAMETER.to_string(),
            title: crate::cells::CELLS_PARAMETER_TITLE.to_string(),
            unit: "dBZ".to_string(),
        });
    }

    let location = Arc::new(LocationSnapshot::new(vec![Location {
        id: nod.to_owned(),
        label: site.plc.clone().unwrap_or_else(|| nod.to_owned()),
        latitude: site.lat,
        longitude: site.lon,
    }]));
    // The site view's map metadata, from this snapshot only (no clock: a
    // `time_window` was applied by the scan that found the volumes).
    let raster_info = Arc::new(RasterInfo {
        native_crs: "CRS:84".to_string(),
        spatial_extent,
        times: times.clone(),
        parameter: volume_info.default_quantity.clone(),
        unit: volume_info.default_unit.clone(),
        parameters,
        vertical: vertical.clone(),
        grid_size: None,
        // Site place name (ODIM `/what` PLC, falling back to NOD) — same
        // value `get_locations` uses — so WMS can prefix each child
        // layer's title and flat clients can tell the sites apart.
        layer_subtitle: Some(site.plc.clone().unwrap_or_else(|| nod.to_owned())),
        reference_times: Vec::new(),
        native_grid: None,
    });
    let descriptions = Arc::new(
        quantities
            .iter()
            .map(|q| (q.clone(), quantity_description(q)))
            .collect(),
    );
    Some(SiteMeta {
        lon: site.lon,
        lat: site.lat,
        plc: site.plc.clone(),
        wmo: site.wmo.clone(),
        height_m: site.height,
        raster_info,
        quantities,
        descriptions,
        times,
        spatial_extent,
        coverage_radius_m,
        lowest_sweep_range_m,
        beamwidth_h_deg: lowest_sweep.and_then(|s| s.how.beamwidth_h),
        beamwidth_v_deg: lowest_sweep.and_then(|s| s.how.beamwidth_v),
        nyquist,
        quality_tasks,
        vertical,
        volume_info,
        location,
    })
}

// ---------------------------------------------------------------------------
// PolarVolumeEngine
// ---------------------------------------------------------------------------

/// `MapEngine` implementation backed by an ODIM_H5 polar-volume catalog.
///
/// Construct with [`PolarVolumeEngine::new`]; drive metadata freshness
/// with [`PolarVolumeEngine::poll_loop`] and stop it with
/// [`PolarVolumeEngine::shutdown`].
pub struct PolarVolumeEngine {
    collection_id: String,
    /// Local directory or S3/HTTP object store, re-scanned by the poll loop.
    /// Behind an `Arc` so per-site views can hold it cheaply for lazy pixel
    /// re-fetches.
    pub(crate) source: Arc<Source>,
    /// What bounds the catalog: the per-site cap on retained volumes
    /// (`OdimConfig.max_files`), which keeps an archive source from loading
    /// every file, the cap on sites and the check of their files' keys (#1619).
    rules: CatalogRules,
    /// Lock-free catalog snapshot for `raster_info()` + `get_raster_tile`.
    pub(crate) catalog: Arc<ArcSwap<Catalog>>,
    /// Parse cache of **metadata-only** [`PolarVolume`]s keyed by file
    /// identity (local path string or S3 object key — see [`FileId`]) so a
    /// poll doesn't re-parse unchanged files' structure. Tiny now that
    /// pixel arrays are excluded (#289): a whole network's catalog fits in
    /// memory. Behind an `Arc` so a scan can be moved off `self`. Carries
    /// the counts of what the scans did ([`Self::scan_metrics`], #193).
    ///
    /// (Decoded pixel arrays live in the process-global [`pixel_cache`] LRU,
    /// not here — one byte-budget for the whole radar network.)
    parse_cache: Arc<ParseCache>,
    poll_interval: Duration,
    /// Resampling method for the per-site Cartesian render, propagated to every
    /// [`PolarVolumeSiteView`] this engine spawns (`OdimConfig.resampling`).
    resampling: ResamplingMethod,
    /// What each poll pre-decodes into the pixel cache for a freshly-read
    /// volume (`OdimConfig.prewarm_sweeps`, `0` disables, and
    /// `prewarm_quantities`). See [`prewarm_pixels`].
    prewarm: Prewarm,
    /// This source's floor on the pixel cache (#1309), published after
    /// every scan ([`Self::publish_prewarm_floor`]).
    demand: DemandSlot,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481).
    shutdown: Shutdown,
}

/// A slot for `collection_id`'s floor on the pixel cache.
fn pixel_demand_slot(collection_id: &str) -> DemandSlot {
    DemandSlot::new(
        "pvol_pixel_cache",
        Scope::Engine("odim-volume"),
        collection_id,
    )
}

impl PolarVolumeEngine {
    /// Build a polar-volume engine over the local directory `data_path`.
    /// Performs one synchronous scan so `raster_info()` answers with a
    /// populated parameter list, temporal extent, and spatial extent
    /// immediately. An empty / file-less directory is allowed (the poll
    /// loop will pick files up later) — only an unreadable directory or
    /// a missing `data_path` is a hard error.
    ///
    /// The source is a local directory (`data_path`) or an S3/HTTP
    /// bucket (`endpoint` + `bucket` + `prefix_pattern`) — mirroring the
    /// COMP [`crate::engine::OdimEngine`].
    ///
    /// `config` is the shared [`ds_core::config::OdimConfig`]; the
    /// volume engine ignores its `parameter`/`unit` fields (a PVOL
    /// collection is inherently multi-parameter) and uses
    /// `poll_interval_secs` plus the S3 source fields.
    pub fn new(
        collection_id: &str,
        data_path: Option<&str>,
        config: &ds_core::config::OdimConfig,
    ) -> Result<Self, EngineError> {
        let source = Arc::new(build_source(collection_id, data_path, config)?);
        let prewarm = Prewarm::from_config(config)?;
        let rules = CatalogRules::from_config(config)?;

        // An unbounded local source catalogs every `.h5` the directory
        // holds (~288 volumes/site/day at 5-min cadence) and advertises
        // every timestep in WMS TIME / EDR extents / 3D Tiles `times` —
        // warn so the operator makes retention an explicit choice (#465).
        // Remote sources are already bounded by the scanned date prefixes
        // (`DEFAULT_SCAN_DAYS`).
        if config.max_files.is_none()
            && matches!(
                *source,
                Source::Local {
                    time_window: None,
                    ..
                }
            )
        {
            tracing::warn!(
                "[{collection_id}] local PVOL source has neither `max_files` nor \
                 `time_window` — every `.h5` in the directory is cataloged \
                 (~288 volumes/site/day at 5-min cadence); set one to bound retention"
            );
        }

        let parse_cache = Arc::new(ParseCache::default());
        // Bootstrap scan: parse only the most-recent slots so a whole-network
        // S3 source doesn't download hundreds of multi-MB volumes before the
        // server can bind. The background poll fills the full `time_window`
        // history on its first tick (see `ScanDepth`).
        let catalog = scan_source(
            collection_id,
            &source,
            &parse_cache,
            &rules,
            ScanDepth::Bootstrap,
            &prewarm,
            None,
        )?;
        if catalog.by_site.is_empty() {
            // With a `time_window`, an empty catalog can also mean every file
            // present was older than the window — say so, or an operator
            // pointing a bounded source at a stale directory chases a
            // "missing files" ghost.
            let window_hint = if config.time_window.is_some() {
                " (or none within the configured `time_window`)"
            } else {
                ""
            };
            tracing::warn!(
                "[{collection_id}] no PVOL `.h5` files found at `{}`{window_hint} yet — \
                 the catalog will populate on the next poll",
                source_label(&source)
            );
        } else {
            tracing::info!(
                "[{collection_id}] PVOL bootstrap catalog: {} site(s), {} volume(s) \
                 (newest volume per site; full history fills on the first poll)",
                catalog.by_site.len(),
                catalog.by_site.values().map(|l| l.len()).sum::<usize>(),
            );
        }

        let engine = Self {
            collection_id: collection_id.to_string(),
            source,
            rules,
            catalog: Arc::new(ArcSwap::from_pointee(catalog)),
            parse_cache,
            poll_interval: Duration::from_secs(config.poll_interval_secs.max(1)),
            resampling: config.resampling,
            prewarm,
            demand: pixel_demand_slot(collection_id),
            shutdown: Shutdown::new(),
        };
        engine.publish_prewarm_floor();
        Ok(engine)
    }

    /// Re-scan the source and atomically swap the catalog. Exits
    /// when [`shutdown`](Self::shutdown) is called. Mirrors
    /// `OdimEngine::poll_loop` — the shared [`ds_poll::Shutdown`] ticker.
    pub async fn poll_loop(&self) {
        // This loop runs on the background runtime: cold pixel misses hand
        // their sibling decodes to it (#994).
        set_background_runtime(tokio::runtime::Handle::current());
        // The construction scan built no cell sets: warm the newest `CELLS`
        // windows now rather than one poll interval later (#1155).
        self.warm_cells();
        let mut ticker = self.shutdown.ticker(self.poll_interval, FirstTick::Skip);
        while ticker.tick().await {
            self.poll_once().await;
        }
        tracing::info!("[{}] PVOL poll loop shutting down", self.collection_id);
    }

    /// Build an engine over a pre-constructed object store, bypassing
    /// `endpoint`/`bucket` parsing.
    ///
    /// **Test-only.** Exists so the integration suite can exercise the
    /// full remote scan path (`list` → `get` → parse → group-by-site)
    /// against a `DataStore` backed by `object_store`'s
    /// `LocalFileSystem` — the same trick PR #182 used for the COMP
    /// engine — without a live S3 endpoint. `prefix_pattern` is used
    /// verbatim (pass `""` to scan the store root); no `time_window`.
    #[doc(hidden)]
    pub fn new_remote_for_test(
        collection_id: &str,
        store: ds_storage::DataStore,
        prefix_pattern: &str,
    ) -> Result<Self, EngineError> {
        let source = Arc::new(Source::Remote {
            store,
            endpoint: "test://local".to_string(),
            bucket: "test".to_string(),
            prefix_pattern: prefix_pattern.to_string(),
            time_window: None,
        });
        let parse_cache = Arc::new(ParseCache::default());
        let rules = CatalogRules::keeping(None);
        // Pre-warm one sweep so the test path exercises the prime-from-bytes
        // branch (the integration suite drives the full remote scan).
        let catalog = scan_source(
            collection_id,
            &source,
            &parse_cache,
            &rules,
            ScanDepth::Full,
            &Prewarm::default_quantity(1),
            None,
        )?;
        let engine = Self {
            collection_id: collection_id.to_string(),
            source,
            rules,
            catalog: Arc::new(ArcSwap::from_pointee(catalog)),
            parse_cache,
            poll_interval: Duration::from_secs(30),
            resampling: ResamplingMethod::default(),
            prewarm: Prewarm::default_quantity(1),
            demand: pixel_demand_slot(collection_id),
            shutdown: Shutdown::new(),
        };
        engine.publish_prewarm_floor();
        Ok(engine)
    }

    /// Signal the poll loop to stop. Idempotent; safe to call before
    /// `poll_loop` starts.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// The estimated heap of the catalog this engine holds, with its parse
    /// cache (#1307): every catalogued volume's parsed metadata (no pixels,
    /// which the process-wide pixel cache holds), what the scans remember of
    /// the volumes left out, each site's derived metadata and the indexes.
    /// Computed when the catalog is derived, so a read is O(1).
    pub fn catalog_bytes(&self) -> u64 {
        self.catalog.load().heap_bytes
    }

    /// The part of [`Self::catalog_bytes`] that is the sites' map metadata
    /// snapshots (#1485), for the heap test to measure against what one
    /// snapshot holds.
    #[doc(hidden)]
    pub fn site_snapshot_bytes(&self) -> u64 {
        self.catalog.load().snapshot_bytes
    }

    /// What this engine's scans have done and the catalog they hold (#193):
    /// atomic loads and one catalog snapshot, for `/metrics`.
    pub fn scan_metrics(&self) -> ScanMetrics {
        let catalog = self.catalog.load();
        self.parse_cache.counts.snapshot(
            catalog.volumes,
            catalog.by_site.len(),
            catalog.sites_over_cap,
        )
    }

    /// The bytes read from the remote store since the engine was built:
    /// the scans' downloads, the pixel reads and the cell-set warm-ups (#193).
    /// 0 for a local source.
    pub fn storage_bytes_read(&self) -> u64 {
        match &*self.source {
            Source::Remote { store, .. } => store.bytes_read(),
            Source::Local { .. } => 0,
        }
    }

    /// Each radar site's data timeline, keyed by `nod`, from one catalog
    /// snapshot (#193): its newest volume time, which its data age is
    /// measured from, and the spacing of its newest volume times
    /// ([`ds_core::health::expected_interval`], `None` below two). A site
    /// whose volumes all left the catalog is absent: its collection holds
    /// no data.
    pub fn site_timelines(&self) -> HashMap<String, (DateTime<Utc>, Option<chrono::Duration>)> {
        self.catalog
            .load()
            .by_site_meta
            .iter()
            .filter_map(|(nod, meta)| {
                let newest = *meta.times.last()?;
                let interval = ds_core::health::expected_interval(meta.times.iter().rev().copied());
                Some((nod.clone(), (newest, interval)))
            })
            .collect()
    }

    /// Publish the catalog's floor on the pixel cache ([`prewarm_floor`],
    /// #1309), and log the plan's WARN when the cache has just fallen
    /// below it. After every scan, on the scan's thread.
    fn publish_prewarm_floor(&self) {
        // Entered in the plan, so the publish finds its size.
        std::sync::LazyLock::force(&PIXEL_CACHE);
        let floor = prewarm_floor(&self.source, &self.catalog.load(), &self.prewarm);
        if let Some(short) = self.demand.publish(floor) {
            tracing::warn!("{short}");
        }
    }

    /// The floor this source last published on the pixel cache (#1309).
    pub fn pixel_cache_floor(&self) -> Option<CacheDemand> {
        self.demand.get()
    }

    /// Re-scan the source and atomically swap the catalog.
    ///
    /// The scan — directory walk or S3 `list` + multi-MB `get`s plus HDF5
    /// parsing — is blocking, and runs **directly on the background poll
    /// runtime worker**, NOT via `spawn_blocking`. For a `Source::Remote`,
    /// `scan_source` reaches into `ds-storage`, whose `block_in_place`
    /// **panics** on a `spawn_blocking` pool thread but is valid on a
    /// multi-thread-runtime worker (`poll_runtime()` is `new_multi_thread`).
    /// Wrapping in `spawn_blocking` would silently fail every S3 refresh
    /// (the `JoinError` is caught, but the catalog never updates — new
    /// volumes are dropped until an admin reload). Mirrors the GRIB /
    /// GeoTIFF / QueryData poll loops, which also call their blocking scan
    /// directly on the poll runtime.
    pub(crate) async fn poll_once(&self) {
        // Full scan: the poll runs on the background runtime, so downloading
        // and parsing the whole `time_window` here is off the request path
        // and off the startup path. This is what backfills the history the
        // bootstrap scan in `new` deliberately skipped.
        let prev = self.catalog.load_full();
        match scan_source(
            &self.collection_id,
            &self.source,
            &self.parse_cache,
            &self.rules,
            ScanDepth::Full,
            &self.prewarm,
            Some(&prev),
        ) {
            Ok(catalog) => {
                // Aggregate signals across sites for change detection: site
                // count, newest volume time, and total volume count.
                let latest = |c: &Catalog| {
                    c.by_site_meta
                        .values()
                        .filter_map(|m| m.times.last().copied())
                        .max()
                };
                let total_volumes =
                    |c: &Catalog| c.by_site.values().map(|l| l.len()).sum::<usize>();
                let changed = prev.by_site.len() != catalog.by_site.len()
                    || latest(&prev) != latest(&catalog)
                    || total_volumes(&prev) != total_volumes(&catalog);
                if changed {
                    tracing::info!(
                        "[{}] PVOL catalog refreshed: {} → {} site(s), {} → {} volume(s)",
                        self.collection_id,
                        prev.by_site.len(),
                        catalog.by_site.len(),
                        total_volumes(&prev),
                        total_volumes(&catalog),
                    );
                }
                self.catalog.store(Arc::new(catalog));
                self.publish_prewarm_floor();
            }
            Err(e) => {
                tracing::warn!("[{}] PVOL catalog refresh failed: {e}", self.collection_id);
            }
        }
        self.warm_cells();
    }

    /// Build the `CELLS` cell sets the newest windows still lack, bounded
    /// per call ([`crate::cells::warm_windows`], #1155). Blocking: on the
    /// background poll runtime worker, like the scan.
    fn warm_cells(&self) {
        let started = std::time::Instant::now();
        let built = crate::cells::warm_windows(&self.source, &self.catalog.load());
        if built > 0 {
            tracing::debug!(
                "[{}] built {built} PVOL cell set(s) ahead of the CELLS layer in {:?}",
                self.collection_id,
                started.elapsed()
            );
        }
    }
}

impl ds_poll::PollLoop for PolarVolumeEngine {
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

/// Sample one moment of a sweep at a WGS84 `(lon, lat)`.
///
/// Computes ground distance + azimuth from the site, maps them to a
/// range bin and stored ray, and reads the raw array with gain/offset/
/// nodata applied. `None` when the point is out of range or the bin is
/// `nodata`/`undetect`. **Ground-range interim** — see [`polar_sample`].
fn sample_sweep_moment(
    sweep: &Sweep,
    moment: &PolarMoment,
    pixels: &RawPixels,
    site_lon: f64,
    site_lat: f64,
    lon: f64,
    lat: f64,
) -> Option<f64> {
    match sample_sweep_moment_class(sweep, moment, pixels, site_lon, site_lat, lon, lat) {
        PixelClass::Value(v) => Some(v),
        PixelClass::Undetect | PixelClass::Masked => None,
    }
}

/// Like [`sample_sweep_moment`] but **classifying** the gate (#360): an
/// out-of-range / malformed target is `Masked` (genuinely unmeasured),
/// while a sampled gate that is clear air returns `Undetect`. The
/// ground-range analog of [`slant_cell`] + [`sample_slant_cell`] — the z-pinned EDR
/// series uses it to tell "the radar looked and saw nothing" (a valid
/// null observation) from "the radar never measured here" (drop → 404).
fn sample_sweep_moment_class(
    sweep: &Sweep,
    moment: &PolarMoment,
    pixels: &RawPixels,
    site_lon: f64,
    site_lat: f64,
    lon: f64,
    lat: f64,
) -> PixelClass {
    if sweep.nrays == 0 || sweep.nbins == 0 {
        return PixelClass::Masked;
    }
    // Same malformed-`rscale` guard as `sample_polar_slant` /
    // `sample_sweep_moment_bilinear`: a `rscale = 0` / NaN makes the bin
    // `NaN`, and `NaN as i64 == 0` (saturating cast) would pass the bounds
    // check and return bin 0 for every requested point — silent fabricated
    // data on every EDR position/area/profile query against a corrupted
    // file. A negative `rscale` with `dist < rstart` likewise lands in
    // range and samples the wrong gate.
    if !sweep.rscale.is_finite() || sweep.rscale <= 0.0 {
        return PixelClass::Masked;
    }
    let (dist, az) = ground_distance_bearing(site_lon, site_lat, lon, lat);

    // Range bin. Ground-range interim — a slant-range / 4⁄3-Earth
    // correction is deferred.
    let bin = ((dist - sweep.rstart) / sweep.rscale).floor() as i64;
    if bin < 0 || bin >= sweep.nbins as i64 {
        return PixelClass::Masked;
    }

    // Azimuth ray. ODIM rays are stored north-first, clockwise, already
    // re-sorted into geographic order — `a1gate` records *acquisition*
    // order only and must NOT offset the stored-array index here.
    let ray = (az / (360.0 / sweep.nrays as f64)).floor() as usize % sweep.nrays;

    // `RawPixels` is indexed [ray, bin].
    pixels.sample_class(
        ray,
        bin as usize,
        moment.gain,
        moment.offset,
        moment.nodata,
        Some(moment.undetect),
    )
}

/// Bilinearly read one moment at a *fractional* `(ray, bin)` position —
/// the shared core of the anti-spoke sampler. The position is measured
/// from cell starts, as nearest sampling's `floor` takes it: cell `i` spans
/// `[i, i + 1)`, and its value sits at the centre, `i + 0.5` (the
/// composite's `sample_px` convention). Blends the four cells whose centres
/// surround it in the moment's stored physical units, wrapping the
/// azimuth axis at the 0°/360° ray seam (ray `nrays` ≡ ray 0) and
/// dropping any `nodata`/`undetect` or out-of-range neighbour while
/// renormalising the weights over the cells that remain — so a masked
/// cell never darkens valid output and valid data never bleeds more
/// than one cell into a gap. `None` when every contributing neighbour
/// is masked or out of range.
///
/// Interpolation is in the stored units (e.g. dBZ): the standard
/// cosmetic choice for a display product. It slightly under-weights
/// peaks versus a linear-reflectivity average, but avoids per-moment
/// unit-aware conversion for what is a smoothing pass.
fn bilinear_cell(
    pixels: &RawPixels,
    moment: &PolarMoment,
    nrays: usize,
    nbins: usize,
    ray_f: f64,
    bin_f: f64,
) -> Option<f64> {
    // Relative to cell centres. In the half bin next to the radar `b0` is
    // -1, dropped below, so bin 0 reads alone there; the same holds past the
    // last bin's centre.
    let bin_f = bin_f - 0.5;
    let ray_f = ray_f - 0.5;
    let b0 = bin_f.floor() as i64;
    let r0 = ray_f.floor() as i64;
    let bf = bin_f - b0 as f64;
    let rf = ray_f - r0 as f64;

    let mut sum = 0.0;
    let mut wsum = 0.0;
    for (dr, wr) in [(0i64, 1.0 - rf), (1, rf)] {
        if wr <= 0.0 {
            continue;
        }
        // Azimuth wraps at the seam, both ways: `nrays → 0`, `-1 → nrays-1`.
        let ray = (r0 + dr).rem_euclid(nrays as i64) as usize;
        for (db, wb) in [(0i64, 1.0 - bf), (1, bf)] {
            let w = wr * wb;
            if w <= 0.0 {
                continue;
            }
            let bin = b0 + db;
            if bin < 0 || bin >= nbins as i64 {
                continue; // range edge — drop this neighbour
            }
            if let Some(v) = pixels.sample(
                ray,
                bin as usize,
                moment.gain,
                moment.offset,
                moment.nodata,
                Some(moment.undetect),
            ) {
                sum += v * w;
                wsum += w;
            }
        }
    }
    (wsum > 0.0).then_some(sum / wsum)
}

/// Per-point bilinear sampler — resolves one `(lon, lat)` to a fractional
/// `(ray, bin)` via [`ground_distance_bearing_from`] and blends the straddling
/// rays to kill radial spokes (#186). The Cartesian render (`polar_sample`) no
/// longer calls this per pixel — it interpolates the antenna-relative ENU offset
/// on a coarse [`ProjectionGrid`] and calls [`bilinear_cell`] directly (#268) —
/// so this is retained as the **unit-test reference** for the full
/// lon/lat → cell path. Same **ground-range interim** as [`sample_sweep_moment`].
#[cfg(test)]
fn sample_sweep_moment_bilinear(
    sweep: &Sweep,
    moment: &PolarMoment,
    pixels: &RawPixels,
    origin: &OriginTrig,
    lon: f64,
    lat: f64,
) -> Option<f64> {
    if sweep.nrays == 0 || sweep.nbins == 0 {
        return None;
    }
    // Same defensive `rscale` guard as `sample_polar_slant`: a malformed
    // `rscale = 0` makes `bin_f` NaN, and a negative `rscale` with
    // `dist < rstart` yields a positive `bin_f` that can land in range and
    // sample the wrong gate. ODIM_H5 guarantees `rscale > 0`; this keeps a
    // corrupted file from surfacing fabricated values.
    if !sweep.rscale.is_finite() || sweep.rscale <= 0.0 {
        return None;
    }
    let (dist, az) = ground_distance_bearing_from(origin, lon, lat);

    // Fractional bin (ground-range interim). Bin `i` starts at
    // `rstart + i*rscale`, matching the nearest-neighbour `floor` mapping;
    // `bilinear_cell` blends between bin centres.
    let bin_f = (dist - sweep.rstart) / sweep.rscale;
    if bin_f < 0.0 || bin_f >= sweep.nbins as f64 {
        return None;
    }
    // Fractional ray. ODIM rays are stored north-first, clockwise (the
    // `a1gate` acquisition offset must NOT shift the stored index); ray
    // `i` starts at azimuth `i * 360/nrays`.
    let ray_f = az / (360.0 / sweep.nrays as f64);

    bilinear_cell(pixels, moment, sweep.nrays, sweep.nbins, ray_f, bin_f)
}

/// The sweep whose elevation angle is nearest `target` degrees. `None`
/// only when the volume has no sweeps.
fn nearest_sweep(volume: &PolarVolume, target: f64) -> Option<&Sweep> {
    nearest_sweep_index(volume, target).map(|i| &volume.sweeps[i])
}

/// The index in `volume.sweeps` of [`nearest_sweep`].
fn nearest_sweep_index(volume: &PolarVolume, target: f64) -> Option<usize> {
    volume
        .sweeps
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.elangle - target)
                .abs()
                .total_cmp(&(b.elangle - target).abs())
        })
        .map(|(i, _)| i)
}

/// The sweep a map of `quantity` draws for `z`: among the sweeps that
/// carry the moment, the one nearest `z`, else the lowest. `None` when no
/// sweep carries it. A blind lowest or nearest pick would 400 on a quantity
/// only higher sweeps carry (split-cut scan strategies), though it is
/// advertised: the parameter list unions across sweeps. `sweeps` is sorted
/// ascending by elangle (M1), so the first candidate is the lowest, and a
/// `z` midway between two sweeps draws the lower one: the shared rule of
/// every map level, `ds_core::vertical::nearest` (#1477).
///
/// Shared by [`polar_sample`] and the site view's
/// `MapEngine::resolve_elevation`, so WMS keys its caches on and
/// GetFeatureInfo asks the position query for the sweep GetMap draws
/// (#1064).
fn drawn_sweep<'v>(volume: &'v PolarVolume, quantity: &str, z: Option<f64>) -> Option<&'v Sweep> {
    let mut candidates = volume
        .sweeps
        .iter()
        .filter(|s| s.moments.iter().any(|m| m.quantity == quantity));
    match z {
        Some(target) => ds_core::vertical::nearest(candidates, target, |sweep| sweep.elangle),
        None => candidates.next(),
    }
}

/// Resample one polar moment of a sweep into a Cartesian output grid.
///
/// `bbox` is `[west, south, east, north]` in WGS84 degrees. Each output pixel's
/// WGS84 lon/lat comes from [`OutputCrs::project_node`], so the output axes
/// follow the requested CRS: linear lon/lat for `Wgs84`, equal-Mercator-Y rows
/// for `WebMercator`, or linear-in-projected-metres for a `Projected` CRS
/// (EPSG:3067/3035). For each output pixel centre the algorithm:
///
/// 1. computes ground distance + azimuth from the site via
///    [`ground_distance_bearing`];
/// 2. maps distance to a fractional range bin (ground range — see below);
/// 3. maps azimuth to a fractional ray index;
/// 4. samples the moment cell(s) per `resampling`:
///    - [`ResamplingMethod::Nearest`] (default) — the single cell the pixel
///      falls in (`floor` of the fractional `(ray, bin)`). Cells tile the
///      output and widen with range, so the discrete bins stay visible with
///      every gate's value preserved.
///    - [`ResamplingMethod::Bilinear`] — blends the four cells whose centres
///      surround the pixel ([`bilinear_cell`]) across rays to smooth the radial bin/wedge
///      structure that gets coarse far from the radar (#186), at the cost of
///      softening peaks/detail.
///
/// **Ground-range interim.** The sweep range axis is treated as ground
/// range: `bin = (d - rstart) / rscale`. A proper slant-range /
/// 4⁄3-Earth ground-range correction is deferred — for the lowest
/// elevation sweep this M2 interim, the near-horizon geometry keeps the
/// slant-vs-ground discrepancy small.
///
/// `z` selects the elevation sweep through [`drawn_sweep`]: `Some(angle)`
/// renders the sweep nearest that angle, `None` the lowest, among the
/// sweeps carrying `quantity`.
#[allow(clippy::too_many_arguments)]
fn polar_sample(
    volume: &PolarVolume,
    file_id: &str,
    pix: Pixels,
    quantity: &str,
    bbox: [f64; 4],
    width: u32,
    height: u32,
    output_crs: &OutputCrs,
    z: Option<f64>,
    resampling: ResamplingMethod,
) -> Result<RasterTile, DataServerError> {
    let sweep = drawn_sweep(volume, quantity, z).ok_or_else(|| {
        DataServerError::InvalidParameter(format!(
            "quantity `{quantity}` is not present in any sweep of PVOL site `{}`",
            volume.site.nod.as_deref().unwrap_or("?")
        ))
    })?;

    let moment = sweep
        .moments
        .iter()
        .find(|m| m.quantity == quantity)
        .expect("candidate sweep contains the quantity");

    let origin = OriginTrig::new(volume.site.lon, volume.site.lat);
    if sweep.nrays == 0 || sweep.nbins == 0 {
        return Err(DataServerError::Engine(
            "PVOL lowest sweep has zero rays or bins".into(),
        ));
    }

    // Lazily fetch this one moment's pixel array (cache hit, or read the
    // single dataset from the re-fetched file bytes) — once, before the
    // per-pixel loop. Unusable data yields an all-transparent tile rather
    // than a 500: the file may have rotated out from under us, and the next
    // poll/request recovers. A deadline or transient fetch failure is the
    // render's error instead, so no tile cache keeps the frame empty (#993).
    let Some(pixels) = pix.moment(file_id, volume, moment, sweep.nrays, sweep.nbins)? else {
        return Ok(RasterTile {
            width,
            height,
            values: vec![None; (width as usize) * (height as usize)].into(),
        });
    };

    // Malformed `rscale` (0 / negative / non-finite) makes every range bin NaN
    // or maps to the wrong gate; treat the whole tile as no-data rather than
    // fabricating data (the same guard the per-point samplers apply). `rscale`
    // is constant across the render, so check it once here.
    if !sweep.rscale.is_finite() || sweep.rscale <= 0.0 {
        return Ok(RasterTile {
            width,
            height,
            values: vec![None; (width as usize) * (height as usize)].into(),
        });
    }

    // Map each output pixel to a fractional `(ray, bin)` WITHOUT projecting and
    // running a haversine per pixel (#203/#268). The output→(ray, bin) map is
    // NOT smooth — the ray axis has a 0°/360° branch cut and the bin axis is
    // singular at the antenna — so it can't be gridded directly. But the
    // antenna-relative **planar ENU offset (east, north)** IS smooth everywhere
    // (it's the azimuthal-equidistant image of lon/lat), so we interpolate THAT
    // on a coarse `ProjectionGrid` and recover `(bin, ray)` per pixel with one
    // `hypot`/`atan2`. The offset is carried in **range-bin units** (`× 1/rscale`)
    // so the grid's source-pixel error budget (≤ 0.2) means ≤ 0.2 range-bins of
    // positional error. The expensive `project_node` + `ground_distance_bearing`
    // run only at the grid's ~hundreds of nodes — the same coarse-grid approach
    // the COMP engine uses (#203). `nbins` is the on-raster window (coverage is a
    // disk of radius `nbins` bin-units), so off-coverage cells don't force
    // refinement.
    let inv_rscale = 1.0 / sweep.rscale;
    let rstart_bins = sweep.rstart * inv_rscale;
    let ray_span = 360.0 / sweep.nrays as f64;
    let grid = ProjectionGrid::build_2d(
        width,
        height,
        sweep.nbins as u32,
        sweep.nbins as u32,
        |fx, fy| output_crs.project_node(bbox, fx, fy),
        |lon, lat| {
            // East/north components of the ground vector from the antenna, in
            // range-bin units. Smooth through the origin and across the seam,
            // unlike `(ray, bin)` directly. A NaN (lon, lat) — an out-of-domain
            // projected output node — propagates to a non-finite node, which the
            // per-pixel finite check below resolves to transparent.
            let (dist, az) = ground_distance_bearing_from(&origin, lon, lat);
            let az_r = az.to_radians();
            let east = dist * az_r.sin();
            let north = dist * az_r.cos();
            (east * inv_rscale, north * inv_rscale)
        },
    );

    let mut values: Vec<Option<f64>> = Vec::with_capacity((width as usize) * (height as usize));
    for oy in 0..height {
        for ox in 0..width {
            let (east_bins, north_bins) = grid.sample(ox, oy);
            if !east_bins.is_finite() || !north_bins.is_finite() {
                values.push(None);
                continue;
            }
            // Recover ground-range bin and azimuth ray from the interpolated
            // planar offset: `bin_f = dist/rscale - rstart/rscale` (the `1/rscale`
            // scale cancels in the `atan2` bearing). Bearing is `atan2(east,
            // north)` — 0° = north, clockwise — matching `ground_distance_bearing`.
            let bin_f = east_bins.hypot(north_bins) - rstart_bins;
            if bin_f < 0.0 || bin_f >= sweep.nbins as f64 {
                values.push(None);
                continue;
            }
            let az = east_bins.atan2(north_bins).to_degrees().rem_euclid(360.0);
            let ray_f = az / ray_span;
            let value = match resampling {
                // Each output pixel takes its single enclosing cell. `bin_f` is
                // already in `[0, nbins)`, so `floor` lands in range; the ray
                // wraps at the 0°/360° seam. Cells tile the plane and widen
                // with range — the discrete bins stay visible.
                ResamplingMethod::Nearest => {
                    let bin = bin_f.floor() as usize;
                    // The `bin_f >= nbins` guard above keeps this in range; the
                    // assert documents (and in debug builds enforces) the
                    // invariant `pixels.sample` relies on.
                    debug_assert!(
                        bin < sweep.nbins,
                        "bin_f={bin_f} out of [0, nbins={}) range",
                        sweep.nbins
                    );
                    let ray = (ray_f.floor() as i64).rem_euclid(sweep.nrays as i64) as usize;
                    pixels.sample(
                        ray,
                        bin,
                        moment.gain,
                        moment.offset,
                        moment.nodata,
                        Some(moment.undetect),
                    )
                }
                // Blend the four surrounding cells to smooth the radial bin
                // structure far from the radar (#186).
                ResamplingMethod::Bilinear => {
                    bilinear_cell(&pixels, moment, sweep.nrays, sweep.nbins, ray_f, bin_f)
                }
            };
            values.push(value);
        }
    }

    Ok(RasterTile {
        width,
        height,
        values: values.into(),
    })
}

// ---------------------------------------------------------------------------
// Per-site EDR/Map helpers (shared by PolarVolumeSiteView)
// ---------------------------------------------------------------------------

/// `ParameterDescription` for an ODIM quantity. ODIM moment groups carry no
/// unit attribute, but the bare quantity code canonically determines the
/// physical unit (after `gain`/`offset`), so both the human-readable label and
/// the unit come from the ODIM quantity dictionary ([`crate::quantities`]).
/// The `observed_property` stays the bare code. Unknown codes fall back to the
/// bare string with an empty unit.
fn quantity_description(quantity: &str) -> ParameterDescription {
    ParameterDescription {
        label: quantities::quantity_label(quantity),
        unit: quantities::quantity_unit(quantity).to_string(),
        observed_property: quantity.to_string(),
        standard_name: None,
    }
}

/// The distinct quantities any sweep of `volumes` carries, sorted. A site
/// advertises its latest volume's ([`derive_site_meta`]).
fn quantities_of<'v>(volumes: impl IntoIterator<Item = &'v PolarVolume>) -> Vec<String> {
    let mut quantities: Vec<String> = volumes
        .into_iter()
        .flat_map(|volume| &volume.sweeps)
        .flat_map(|s| s.moments.iter().map(|m| m.quantity.clone()))
        .collect();
    quantities.sort();
    quantities.dedup();
    quantities
}

/// Resolve the quantity set for a PVOL site query over `site`, the site's
/// volumes oldest first, of which the query reads `selected`.
///
/// Without `parameters`: the union of every sweep's moments across **all**
/// selected volumes — a profile samples all sweeps, a quantity may be
/// present only on higher elevations (e.g. dual-PRF `VRADH`/`WRADH`), and
/// a quantity may drop out of the newest scan (firmware change / reduced
/// strategy) while earlier volumes in the window still carry it.
///
/// With `parameters`, the shared EDR rule (`select_parameters`, #1493):
/// each name matched case-insensitively against the site's advertised
/// quantities (its latest volume's, as `get_parameters` lists them), then
/// any other the selected volumes carry. A name in neither is a 400
/// listing them. A known quantity the selected volumes lack stays, under
/// its own name, and reads null: an instant of a `datetime` list whose
/// volume lacks it does not fail the list.
///
/// The quantities come back sorted, as the union is. `sample_profile`,
/// `level_series` and `sample_section` map a missing moment to `None`, so
/// this never fabricates data; it only keeps a quantity queryable for the
/// timesteps that actually have it.
fn resolve_quantities(
    site: &[VolumeEntry],
    selected: &[&VolumeEntry],
    parameters: Option<&[String]>,
) -> Result<Vec<String>, DataServerError> {
    let available = quantities_of(selected.iter().map(|e| &*e.volume));
    if available.is_empty() {
        return Err(DataServerError::InvalidParameter(
            "No requested parameter is available at this PVOL site".into(),
        ));
    }
    if parameters.is_none() {
        return Ok(available);
    }
    let mut known = quantities_of(site.last().map(|e| &*e.volume));
    for quantity in available {
        if !known.contains(&quantity) {
            known.push(quantity);
        }
    }
    let names: Vec<&str> = known.iter().map(String::as_str).collect();
    let mut chosen: Vec<String> = ds_core::edr_engine::select_parameters(parameters, &names)?
        .into_iter()
        .map(str::to_owned)
        .collect();
    chosen.sort();
    Ok(chosen)
}

/// How far (degrees) a requested elevation angle may lie from an advertised
/// sweep angle and still select that sweep: half the 0.1° step
/// [`round_elevation`] publishes sweep angles at. An advertised angle
/// already stands for every raw sweep angle within ±0.05° of it, so a
/// requested angle in the same band names the same sweep (`z=0.30001`
/// selects 0.3°), and one outside every band names none (`z=50` on a
/// 0.3–9° volume). EDR 1.2 `/req/edr/z-response` B: only sweeps whose
/// angle intersects `z` may be returned.
const SWEEP_MATCH_TOLERANCE_DEG: f64 = 0.05;

/// Whether the advertised sweep angle `level` matches the requested
/// `want`, per [`SWEEP_MATCH_TOLERANCE_DEG`]. The band is inclusive; the
/// `1e-9` absorbs binary rounding of decimal angles, so `1.55` lies
/// within it of both 1.5° and 1.6°.
fn sweep_matches(level: f64, want: f64) -> bool {
    (level - want).abs() <= SWEEP_MATCH_TOLERANCE_DEG + 1e-9
}

/// Match requested elevation angles to the catalog's canonical sweep-angle
/// set: each keeps the nearest sweep within [`SWEEP_MATCH_TOLERANCE_DEG`],
/// and one with no sweep that close drops out. The sweeps kept come in the
/// canonical order, lowest first as a profile without `z` reads, each once,
/// whatever the request's order (`in_axis_order`, #1434).
fn snap_levels(requested: &[f64], canonical: &[f64]) -> Vec<f64> {
    let snapped: Vec<f64> = requested
        .iter()
        .filter_map(|&want| {
            canonical
                .iter()
                .filter(|lvl| sweep_matches(**lvl, want))
                .min_by(|a, b| (**a - want).abs().total_cmp(&(**b - want).abs()))
                .copied()
        })
        .collect();
    ds_core::vertical::in_axis_order(&snapped, canonical)
}

/// The sweep and moment a point query reads for `quantity` at the
/// advertised elevation angle `level`. For a split cut (two sweeps at the
/// same nominal angle, e.g. a surveillance and a Doppler cut), the *first*
/// sweep that carries the quantity is authoritative — its sample stands
/// even when nodata, so a genuine no-echo is not silently replaced by the
/// sibling's measurement. Shared by the samplers and their prefetch (#994),
/// so a batch holds exactly the moments the walk reads.
fn level_target<'v>(
    volume: &'v PolarVolume,
    level: f64,
    quantity: &str,
) -> Option<(&'v Sweep, &'v PolarMoment)> {
    volume.sweeps.iter().find_map(|s| {
        if round_elevation(s.elangle) != level {
            return None;
        }
        s.moments
            .iter()
            .find(|m| m.quantity == quantity)
            .map(|m| (s, m))
    })
}

/// Walk `entries` in time order, one volume file at a time, and return what
/// `sample` makes of each (#999). `prepare` names the moments a volume's
/// sampler reads, plus whatever geometry the sampler keeps, and `sample`
/// reads exactly those from the volume's batch ([`Pixels::prefetch`]: one
/// GET and one HDF5 open per file, #994).
///
/// Up to [`MAX_WALK_VOLUMES_IN_FLIGHT`] volumes are prepared ahead, and what
/// the batches of the remote files among them will read is downloaded
/// concurrently on the runtime ([`Pixels::read_ahead_runtime`]) through
/// `ds_storage`'s started reads — async tasks, never a thread per file
/// (root CLAUDE.md Critical Rules 7 and 9): the byte ranges the decode of
/// the volume's cold moments reads when they have a [`ReadPlan`] (#1261),
/// else the whole file, joined instead when another request is downloading
/// it ([`RemoteRead`], #1127). Each volume is still decoded and sampled on
/// the caller's thread, in order, from the same batch as a sequential walk
/// reads, and dropped before the next download starts, so the results are
/// the sequential walk's and at most that many volumes are fetched or
/// decoded at once.
///
/// The first error ends the walk and is its result, as before (#993): the
/// request deadline, checked before each volume and bounding every wait for
/// a download, or a transient read failure. Downloads still running are
/// dropped, which aborts those no other request holds, and no volume after
/// the failing one is decoded or marked bad. A missing object stays
/// unusable data: nodata, negatively cached (#996).
///
/// Every volume's batch is charged to `budget` (the PVOL read budget,
/// [`crate::read_budget::BUDGET`], #1041) before its file is read: the
/// bytes fetched (the ranges, else the whole file) until they are decoded,
/// the arrays decoded until the walk moves on to the next volume. A read
/// ahead reserves both when it starts ([`Pixels::start_read`]), so its
/// batch needs nothing more once the walk reaches it, unless its ranges
/// turn out unusable and the batch reads the whole file. One with no room
/// now is not started, and the walk reads no further ahead until the
/// volumes before it are sampled: a volume behind never holds what one
/// before it needs. A batch with nothing read ahead, such a volume once it
/// is at the front included, reserves as it reads
/// ([`Pixels::load_moments_from`]); when that does not fit, the walk ends
/// with `ResourceExhausted` (503), the one rejection the budget counts.
fn walk_volumes<'v, S, T>(
    budget: &Arc<Budget>,
    pix: Pixels,
    entries: &[&'v VolumeEntry],
    mut prepare: impl FnMut(&'v VolumeEntry) -> (Vec<(&'v Sweep, &'v PolarMoment)>, S),
    mut sample: impl FnMut(&'v VolumeEntry, S, Pixels) -> Result<T, DataServerError>,
) -> Result<Vec<T>, DataServerError> {
    let runtime = pix.read_ahead_runtime(entries.len());
    // Where a read ahead the deadline cuts off is finished (#1046).
    let background = runtime.as_ref().and_then(|_| background_runtime());
    let mut rest = entries
        .iter()
        .map(|&entry| (entry, prepare(entry)))
        .peekable();
    let mut ahead = std::collections::VecDeque::with_capacity(MAX_WALK_VOLUMES_IN_FLIGHT);
    let mut out = Vec::with_capacity(entries.len());
    while !ahead.is_empty() || rest.len() > 0 {
        // A deadline stops the walk at the volume it reached (#993), before
        // another download starts.
        ds_core::deadline::check()?;
        // Top up to the cap, counting the volume about to be sampled: the
        // previous one, and its batch, are dropped by now.
        while ahead.len() < MAX_WALK_VOLUMES_IN_FLIGHT {
            let Some(&(entry, (ref targets, _))) = rest.peek() else {
                break;
            };
            let read = match &runtime {
                Some(runtime) => pix.start_read(budget, &entry.id, &entry.volume, targets, runtime),
                None => ReadAhead::Unneeded,
            };
            let (read, stop) = match read {
                ReadAhead::Started {
                    read,
                    fetched,
                    arrays,
                } => (Some((read, fetched, arrays)), false),
                ReadAhead::Unneeded => (None, false),
                // Tried again once the volumes before it free their share.
                ReadAhead::NoRoom if !ahead.is_empty() => break,
                // The front: its batch reads the file and reserves for it,
                // with nothing read ahead behind it holding the budget.
                ReadAhead::NoRoom => (None, true),
            };
            let (entry, (targets, state)) = rest.next().expect("the volume peeked above");
            ahead.push_back((entry, targets, state, read));
            if stop {
                break;
            }
        }
        let Some((entry, targets, state, read)) = ahead.pop_front() else {
            break;
        };
        let (mut download, _arrays) = match read {
            Some((read, fetched, arrays)) => (Some((read, fetched)), Some(arrays)),
            None => (None, None),
        };
        // A whole-file download stays joinable until its moments are
        // decoded, so a request that needs the file meanwhile does not
        // download it again (#1127); what it fetched stays reserved as long.
        let fetched = download
            .as_mut()
            .map(|(read, _)| read.wait(pix.handle, background.as_ref()));
        let (batch, _charged) =
            pix.prefetch(&entry.id, &entry.volume, targets, fetched, Some(budget))?;
        drop(download);
        out.push(sample(entry, state, pix.batched(&batch))?);
        // The batch, and `_arrays` and `_charged` with it, are released here.
    }
    Ok(out)
}

/// The `z` axis of a profile of `volume`: its sweeps' distinct advertised
/// elevation angles, ascending.
fn profile_levels(volume: &PolarVolume) -> Vec<f64> {
    // A radar may run split cuts — two sweeps at the same nominal
    // elevation angle (e.g. separate surveillance and Doppler scans),
    // so the raw per-sweep angles can repeat (FMI volumes carry two
    // sweeps at 2.0°). CoverageJSON axis values must be unique
    // (`uniqueItems`), so collapse to distinct angles — matching the
    // catalog's deduped vertical extent — and sample each quantity from
    // whichever sweep at that angle carries it.
    let mut levels: Vec<f64> = volume
        .sweeps
        .iter()
        .map(|s| round_elevation(s.elangle))
        .collect();
    // Drop non-finite angles (a malformed file with a NaN elangle) before
    // they reach the z axis — a NaN there serialises to JSON `null` and
    // breaks the numeric axis. `round_elevation` normalises -0.0 to +0.0,
    // so plain `dedup` after `sort_by(total_cmp)` collapses every duplicate.
    levels.retain(|v| v.is_finite());
    levels.sort_by(f64::total_cmp);
    levels.dedup();
    levels
}

/// Every (quantity × level) moment a profile of `volume` reads, fetched with
/// one GET of the file (#994), not one per quantity.
fn profile_targets<'v>(
    volume: &'v PolarVolume,
    levels: &[f64],
    quantities: &[String],
) -> Vec<(&'v Sweep, &'v PolarMoment)> {
    quantities
        .iter()
        .flat_map(|quantity| {
            levels
                .iter()
                .filter_map(move |&level| level_target(volume, level, quantity))
        })
        .collect()
}

/// One `VerticalProfile` coverage, as [`site_coverages`] builds it for each
/// volume of its walk: a one-volume walk, for tests.
#[cfg(test)]
fn volume_profile(
    entry: &VolumeEntry,
    pix: Pixels,
    lon: f64,
    lat: f64,
    quantities: &[String],
) -> Result<Option<QueryResult>, DataServerError> {
    let profiles = walk_volumes(
        &READ_BUDGET,
        pix,
        &[entry],
        |e| {
            let levels = profile_levels(&e.volume);
            (profile_targets(&e.volume, &levels, quantities), levels)
        },
        |e, levels, pix| sample_profile(e, pix, lon, lat, quantities, levels),
    )?;
    Ok(profiles.into_iter().flatten().next())
}

/// One `VerticalProfile` coverage: every elevation sweep of `entry`'s
/// volume sampled at WGS84 `(lon, lat)`, with the sweep angles as the
/// `z` axis. `pix` holds the volume's batch for `levels`
/// ([`profile_levels`], [`profile_targets`]).
fn sample_profile(
    entry: &VolumeEntry,
    pix: Pixels,
    lon: f64,
    lat: f64,
    quantities: &[String],
    levels: Vec<f64>,
) -> Result<Option<QueryResult>, DataServerError> {
    // No usable sweep (a severely malformed volume where every elangle was
    // non-finite) — skip this coverage rather than emit a `VerticalProfile`
    // with an empty z axis, which the CoverageJSON schema rejects
    // (`numericValuesAxis.values` has `minItems: 1`). Its batch is empty:
    // nothing was fetched for it.
    if levels.is_empty() {
        return Ok(None);
    }
    let (site_lon, site_lat) = (entry.volume.site.lon, entry.volume.site.lat);

    let mut ranges = HashMap::new();
    let mut param_descs = HashMap::new();
    for quantity in quantities {
        let mut values: Vec<Option<f64>> = Vec::with_capacity(levels.len());
        for &level in &levels {
            let target = level_target(&entry.volume, level, quantity);
            let value = match target {
                Some((sweep, moment)) => pix
                    .moment(&entry.id, &entry.volume, moment, sweep.nrays, sweep.nbins)?
                    .and_then(|pixels| {
                        sample_sweep_moment(sweep, moment, &pixels, site_lon, site_lat, lon, lat)
                    }),
                None => None,
            };
            values.push(value);
        }
        ranges.insert(
            quantity.clone(),
            NdArray {
                shape: vec![levels.len()],
                axis_names: vec!["z".to_string()],
                values,
                precision: VALUE_PRECISION,
            },
        );
        param_descs.insert(quantity.clone(), quantity_description(quantity));
    }

    Ok(Some(QueryResult {
        domain: DomainDescription::VerticalProfile {
            x: lon,
            y: lat,
            t: Some(entry.volume.time),
            z: VerticalCoord {
                kind: VerticalKind::ElevationAngle,
                values: levels,
            },
        },
        parameters: param_descs,
        ranges,
    }))
}

/// One `PointSeries` coverage per advertised elevation angle in `levels`:
/// in each selected volume, the sweep at that angle, sampled at
/// `(lon, lat)`. As in [`sample_profile`], a split cut's first sweep that
/// carries the quantity is authoritative ([`level_target`]). A volume
/// without a sweep at a level (an older scan strategy in the window) has
/// no sample there, never a neighbouring sweep's (`/req/edr/z-response` B).
///
/// The walk is volume-major ([`walk_volumes`]): each volume file's
/// (quantity × level) moments are prefetched with one GET (#994), the next
/// few files downloading meanwhile (#999), and released before the next
/// volume, so a series over several levels and quantities never fetches a
/// file twice nor holds more than one volume's batch.
///
/// Each result's flag is "this level ever *measured* the point": at least
/// one sample classified `Value` or `Undetect` across every quantity and
/// timestep. Clear air (`Undetect`) is a measurement — the radar looked
/// and saw nothing — and serialises as CoverageJSON `null`; only `Masked`
/// (out of the sweep's range, no sweep at the level carries the quantity,
/// unreadable pixels) means the point was never observed. The caller
/// drops a level whose flag is false.
fn level_series<'v>(
    selected: &[&'v VolumeEntry],
    pix: Pixels,
    lon: f64,
    lat: f64,
    levels: &[f64],
    quantities: &[String],
    times: &[DateTime<Utc>],
) -> Result<Vec<(QueryResult, bool)>, DataServerError> {
    // values[level][quantity][volume]
    let mut values: Vec<Vec<Vec<Option<f64>>>> = levels
        .iter()
        .map(|_| {
            quantities
                .iter()
                .map(|_| Vec::with_capacity(selected.len()))
                .collect()
        })
        .collect();
    let mut measured = vec![false; levels.len()];
    let targets = |e: &'v VolumeEntry| {
        let targets = levels
            .iter()
            .flat_map(|&level| {
                quantities
                    .iter()
                    .filter_map(move |quantity| level_target(&e.volume, level, quantity))
            })
            .collect();
        (targets, ())
    };
    walk_volumes(&READ_BUDGET, pix, selected, targets, |e, (), pix| {
        for (li, &level) in levels.iter().enumerate() {
            for (qi, quantity) in quantities.iter().enumerate() {
                let class = match level_target(&e.volume, level, quantity) {
                    Some((sweep, moment)) => pix
                        .moment(&e.id, &e.volume, moment, sweep.nrays, sweep.nbins)?
                        .map(|pixels| {
                            sample_sweep_moment_class(
                                sweep,
                                moment,
                                &pixels,
                                e.volume.site.lon,
                                e.volume.site.lat,
                                lon,
                                lat,
                            )
                        })
                        .unwrap_or(PixelClass::Masked),
                    None => PixelClass::Masked,
                };
                values[li][qi].push(match class {
                    PixelClass::Value(v) => {
                        measured[li] = true;
                        Some(v)
                    }
                    PixelClass::Undetect => {
                        measured[li] = true;
                        None
                    }
                    PixelClass::Masked => None,
                });
            }
        }
        Ok(())
    })?;

    Ok(levels
        .iter()
        .zip(values)
        .zip(measured)
        .map(|((&level, per_quantity), measured)| {
            let mut ranges = HashMap::new();
            let mut param_descs = HashMap::new();
            for (quantity, values) in quantities.iter().zip(per_quantity) {
                ranges.insert(
                    quantity.clone(),
                    NdArray {
                        shape: vec![times.len()],
                        axis_names: vec!["t".to_string()],
                        values,
                        precision: VALUE_PRECISION,
                    },
                );
                param_descs.insert(quantity.clone(), quantity_description(quantity));
            }
            let result = QueryResult {
                domain: DomainDescription::PointSeries {
                    x: lon,
                    y: lat,
                    t: times.to_vec(),
                    z: Some(VerticalCoord {
                        kind: VerticalKind::ElevationAngle,
                        values: vec![level],
                    }),
                },
                parameters: param_descs,
                ranges,
            };
            (result, measured)
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Trajectory cross-section (`Section` domain)
// ---------------------------------------------------------------------------

/// Cross-section sampling parameters.
const TRAJECTORY_NODE_SPACING_M: f64 = 500.0;
/// Hard cap on along-path nodes — protects against a 1000-km path
/// allocating ~2000 columns × hundreds of z levels.
const TRAJECTORY_MAX_NODES: usize = 1024;
/// Default vertical step (metres) when `z` is absent.
const TRAJECTORY_DEFAULT_Z_STEP_M: f64 = 250.0;
/// Hard cap on z levels.
const TRAJECTORY_MAX_Z_LEVELS: usize = 100;

/// Resample a polyline `vertices` (WGS84 `(lon, lat)`) into evenly-spaced
/// nodes along the great-circle path, ~`TRAJECTORY_NODE_SPACING_M` apart,
/// with the endpoints preserved and a `TRAJECTORY_MAX_NODES` cap.
///
/// Returns an empty vec only when the polyline has < 2 vertices — the
/// caller has already validated that via `parse_linestring_coords`.
fn resample_path(vertices: &[(f64, f64)]) -> Vec<(f64, f64)> {
    if vertices.len() < 2 {
        return Vec::new();
    }
    // Per-segment ground length + bearing — cheap (one haversine call per
    // segment), cached so the sampling loop does not pay it per node.
    let mut seg_len = Vec::with_capacity(vertices.len() - 1);
    let mut seg_brg = Vec::with_capacity(vertices.len() - 1);
    let mut total = 0.0_f64;
    for w in vertices.windows(2) {
        let (lon0, lat0) = w[0];
        let (lon1, lat1) = w[1];
        let (d, b) = ground_distance_bearing(lon0, lat0, lon1, lat1);
        seg_len.push(d);
        seg_brg.push(b);
        total += d;
    }
    if total <= 0.0 {
        // Degenerate polyline (all vertices coincide). `parse_linestring_coords`
        // already rejects an all-identical LINESTRING with a 400, so this is
        // only reachable via a direct call — return a single node so the
        // caller's `path.len() < 2` guard turns it into an error rather than
        // emitting a Section with two identical (and schema-invalid)
        // composite-axis nodes.
        return vec![vertices[0]];
    }
    let n =
        ((total / TRAJECTORY_NODE_SPACING_M).ceil() as usize + 1).clamp(2, TRAJECTORY_MAX_NODES);
    let step = total / (n - 1) as f64;

    let mut out = Vec::with_capacity(n);
    out.push(vertices[0]);
    // Walk the path: track cumulative distance into the current segment.
    let mut seg = 0usize;
    let mut into = 0.0_f64;
    for i in 1..(n - 1) {
        let target = i as f64 * step;
        // Advance through segments until `target` falls inside the
        // current one. `total > 0` and `target < total` guarantees
        // termination without overflow.
        while seg + 1 < seg_len.len() && into + seg_len[seg] < target {
            into += seg_len[seg];
            seg += 1;
        }
        let remaining = target - into;
        let (start_lon, start_lat) = vertices[seg];
        out.push(destination_point(
            start_lon,
            start_lat,
            remaining,
            seg_brg[seg],
        ));
    }
    out.push(*vertices.last().unwrap());
    out
}

/// The elevation-angle window `[lo, hi]` (degrees) for a cross-section.
///
/// `z` carries the selected sweep angles (`site_trajectory` matches the
/// requested ones with [`resolve_levels`] first). `None`/empty selects the volume's
/// full sweep span. The window is clamped to the volume's actual sweep
/// range so a heterogeneous fleet (a site missing an advertised angle)
/// degrades to nodata rather than fabricating data.
///
/// Errors:
/// - `Engine` when the volume has no finite sweeps (a malformed file).
/// - `InvalidParameter` when an explicit `z` list falls **entirely**
///   outside the surveyed range, e.g. `z=40,50` on a 0.5–25° radar — the
///   clamp would otherwise invert to `(40, 25)` and silently produce an
///   all-nodata Section. `site_trajectory` passes the sweep angles
///   `resolve_levels` matched in the site's catalog, so this trips only
///   when the newest volume surveys none of them (an older scan
///   strategy's angles).
fn angle_window(z: Option<&[f64]>, volume: &PolarVolume) -> Result<(f64, f64), DataServerError> {
    let (smin, smax) = sweep_envelope(volume)
        .ok_or_else(|| DataServerError::Engine("PVOL volume has no finite sweep angles".into()))?;
    let Some(zs) = z.filter(|s| !s.is_empty()) else {
        return Ok((smin, smax));
    };
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in zs.iter().filter(|v| v.is_finite()) {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    if !lo.is_finite() {
        return Ok((smin, smax));
    }
    // Clamp into the site's surveyed range. An inverted clamp means the
    // whole request sits beyond the surveyed angles — surface that rather
    // than returning a silently empty Section.
    let (clo, chi) = (lo.max(smin), hi.min(smax));
    if clo > chi {
        return Err(DataServerError::InvalidParameter(format!(
            "requested elevation angle(s) {lo}–{hi}° are outside this radar's \
             surveyed range {smin}–{smax}°"
        )));
    }
    Ok((clo, chi))
}

/// Build the cross-section height axis (metres above antenna): a regular
/// `0..top` grid where `top` is the height of the `hi_angle` beam at the
/// path's farthest ground distance, clamped to `[step, 25 km]` and capped
/// at `TRAJECTORY_MAX_Z_LEVELS`. Selecting a lower top elevation angle (a
/// narrower `z`) therefore zooms the vertical axis onto that band.
fn height_axis(hi_angle_deg: f64, max_ground_dist_m: f64) -> Vec<f64> {
    // `slant_to_ground_height` wants a slant range, so convert the path's
    // farthest *ground* distance to slant via `ground / cos(el)` (exact
    // for a flat beam, and the dominant term at radar elevation angles).
    // Using the ground distance directly would under-size the ceiling by
    // ~cos(el) — ~3.5 % (≈ 420 m on a 100 km path) at 15°, clipping
    // real coverage near the top of the beam.
    let el = hi_angle_deg.max(0.0);
    let cos_el = el.to_radians().cos().max(1e-3);
    let r = (max_ground_dist_m / cos_el).max(1_000.0);
    let (_, h) = slant_to_ground_height(r, el);
    let top = h.clamp(TRAJECTORY_DEFAULT_Z_STEP_M, 25_000.0);
    let n =
        ((top / TRAJECTORY_DEFAULT_Z_STEP_M).ceil() as usize + 1).clamp(2, TRAJECTORY_MAX_Z_LEVELS);
    let step = top / (n - 1) as f64;
    (0..n).map(|i| i as f64 * step).collect()
}

/// Height (m above antenna) of the `elangle_deg` beam over a point
/// `ground_distance_m` from the radar — the per-node coverage-floor
/// evaluation (#514). Converts ground → slant range with the same
/// `ground / cos(el)` one-step [`height_axis`] uses (see its comment for
/// why that beats using the ground distance directly).
///
/// The angle is deliberately NOT clamped to `>= 0` (unlike `height_axis`,
/// whose clamp only sizes the axis ceiling): the sampling mask
/// ([`slant_cell`]) compares raw angles against the envelope,
/// and real networks run a slightly negative lowest tilt from
/// terrain-elevated sites — clamping here would draw the floor above
/// cells the volume actually observed. A negative-tilt floor correctly
/// dips below antenna level before effective-Earth curvature lifts it.
fn beam_height_at_ground(elangle_deg: f64, ground_distance_m: f64) -> f64 {
    ds_core::geo::beam_height_at_ground(elangle_deg, ground_distance_m)
}

/// Tolerance (degrees) for the sweep-envelope guard in
/// `sample_polar_slant`: a sampling policy, not a beam width, and the same
/// for every radar whatever width its files state. Wide enough that
/// cells slightly outside the surveyed angle still snap to the nearest
/// sweep, narrow enough that surface cells far from the radar (whose
/// 4/3-Earth-inverted el drops below the horizon) and over-cone cells
/// fall out as `None` instead of fabricating data from the closest
/// sweep.
const SWEEP_ENVELOPE_TOL_DEG: f64 = 1.0;

/// Cached `(min_elangle, max_elangle)` over a volume's finite sweep
/// angles — passed into the per-cell sampler so the envelope check
/// stays O(1) on the hot path. `None` when the volume has no finite
/// sweep angles (a malformed file).
fn sweep_envelope(volume: &PolarVolume) -> Option<(f64, f64)> {
    let (lo, hi) = volume
        .sweeps
        .iter()
        .map(|s| s.elangle)
        .filter(|v| v.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    lo.is_finite().then_some((lo, hi))
}

/// The `(sweep index, ray, bin)` gate a polar volume's *slant-range,
/// azimuth* target lands in — the cross-section variant of
/// `sample_sweep_moment`'s lookup. Picks the sweep nearest `elangle_deg`,
/// then maps `slant_range` to a range bin and `azimuth_deg` to an azimuth
/// ray. `None` when the target is unmeasured whatever the quantity: outside
/// the sweep envelope or range (the cone of silence, beyond max range,
/// below the lowest beam) or a malformed sweep. Pure geometry, no pixel
/// read: a cross-section computes it once per cell, prefetches the sweeps
/// the cells hit (#994), then samples every quantity with
/// [`sample_slant_cell`].
///
/// `envelope` is the volume's `(min_el, max_el)` precomputed by the
/// caller — required, not recomputed per call. With up to
/// `nodes × z_levels ≈ 4e4` calls per volume and ~20 sweeps each, an
/// in-function fold would burn millions of iterations per request on a
/// serving worker, breaking the CLAUDE.md hot-path rule.
///
/// Distinct from `sample_sweep_moment` so the existing ground-range
/// interim (used by position/area/Map paths) is untouched: the slant
/// range here comes from the 4/3-Earth inversion in `section_plan`,
/// not from a ground-range fixup.
///
/// `keep`, when given, is one flag per `volume.sweeps` entry: the sweeps a
/// `z` selected (EDR 1.2 `/req/edr/z-response` B). A cell whose nearest
/// sweep is not kept is `None` — never the nearest *kept* sweep, which
/// would show one sweep's data at another sweep's beam angle.
fn slant_cell(
    volume: &PolarVolume,
    envelope: (f64, f64),
    keep: Option<&[bool]>,
    slant_range_m: f64,
    azimuth_deg: f64,
    elangle_deg: f64,
) -> Option<(usize, usize, usize)> {
    let index = nearest_sweep_index(volume, elangle_deg)?;
    if keep.is_some_and(|keep| !keep.get(index).copied().unwrap_or(false)) {
        return None;
    }
    let sweep = &volume.sweeps[index];
    if sweep.nrays == 0 || sweep.nbins == 0 {
        return None;
    }
    // Reject targets outside the sweep envelope (see the constant's doc
    // for the rationale). Pre-computed envelope keeps this O(1) per cell.
    let (min_el, max_el) = envelope;
    if !elangle_deg.is_finite()
        || elangle_deg < min_el - SWEEP_ENVELOPE_TOL_DEG
        || elangle_deg > max_el + SWEEP_ENVELOPE_TOL_DEG
    {
        return None;
    }
    // A malformed sweep with `rscale <= 0` would silently mis-sample:
    // `rscale = 0` makes the divisor zero (a NaN cast to `i64` becomes
    // 0, sampling the first bin with wrong-range data); `rscale < 0`
    // flips the bin direction and can land inside `[0, nbins)` for a
    // physically wrong gate. ODIM_H5 guarantees `rscale > 0`, but a
    // defensive guard here is cheap and keeps a corrupted file from
    // ever surfacing fabricated values.
    if !sweep.rscale.is_finite() || sweep.rscale <= 0.0 {
        return None;
    }
    let bin = ((slant_range_m - sweep.rstart) / sweep.rscale).floor() as i64;
    if bin < 0 || bin >= sweep.nbins as i64 {
        return None;
    }
    let ray = (azimuth_deg / (360.0 / sweep.nrays as f64)).floor() as usize % sweep.nrays;
    Some((index, ray, bin as usize))
}

/// One cross-section cell's value: [`slant_cell`] then
/// [`sample_slant_cell`], with clear-air `Undetect` and `Masked` both
/// `None`, as `sample_section` emits them.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn sample_polar_slant(
    volume: &PolarVolume,
    file_id: &str,
    pix: Pixels,
    envelope: (f64, f64),
    keep: Option<&[bool]>,
    quantity: &str,
    slant_range_m: f64,
    azimuth_deg: f64,
    elangle_deg: f64,
) -> Result<Option<f64>, DataServerError> {
    let class = match slant_cell(
        volume,
        envelope,
        keep,
        slant_range_m,
        azimuth_deg,
        elangle_deg,
    ) {
        Some(cell) => sample_slant_cell(volume, file_id, pix, quantity, cell)?,
        None => PixelClass::Masked,
    };
    Ok(match class {
        PixelClass::Value(v) => Some(v),
        PixelClass::Undetect | PixelClass::Masked => None,
    })
}

/// The moment of `cell`'s sweep that carries `quantity`, if any.
fn slant_cell_moment<'v>(
    volume: &'v PolarVolume,
    quantity: &str,
    (index, _, _): (usize, usize, usize),
) -> Option<(&'v Sweep, &'v PolarMoment)> {
    let sweep = &volume.sweeps[index];
    let moment = sweep.moments.iter().find(|m| m.quantity == quantity)?;
    Some((sweep, moment))
}

/// Classify `quantity` at a [`slant_cell`] gate: `Masked` when the sweep
/// does not carry the quantity or its pixels are unusable.
fn sample_slant_cell(
    volume: &PolarVolume,
    file_id: &str,
    pix: Pixels,
    quantity: &str,
    cell: (usize, usize, usize),
) -> Result<PixelClass, DataServerError> {
    let Some((sweep, moment)) = slant_cell_moment(volume, quantity, cell) else {
        return Ok(PixelClass::Masked);
    };
    let Some(pixels) = pix.moment(file_id, volume, moment, sweep.nrays, sweep.nbins)? else {
        return Ok(PixelClass::Masked);
    };
    let (_, ray, bin) = cell;
    Ok(pixels.sample_class(
        ray,
        bin,
        moment.gain,
        moment.offset,
        moment.nodata,
        Some(moment.undetect),
    ))
}

/// One `Section` coverage of `entry`'s volume, as [`site_trajectory`]
/// builds it for each volume of its walk ([`section_plan`], then
/// [`sample_section`]): a one-volume walk, for tests.
#[cfg(test)]
fn volume_section(
    entry: &VolumeEntry,
    pix: Pixels,
    path: &[(f64, f64)],
    heights_m: &[f64],
    quantities: &[String],
    window: (f64, f64),
    levels: Option<&[f64]>,
) -> Result<Option<QueryResult>, DataServerError> {
    let sections = walk_volumes(
        &READ_BUDGET,
        pix,
        &[entry],
        |e| match section_plan(e, path, heights_m, quantities, window, levels) {
            Some((plan, targets)) => (targets, Some(plan)),
            None => (Vec::new(), None),
        },
        |e, plan, pix| {
            plan.map(|plan| sample_section(e, plan, pix, path, heights_m, quantities))
                .transpose()
        },
    )?;
    Ok(sections.into_iter().flatten().next())
}

/// A section's geometry in one volume, computed before its file is read, so
/// a walk can name the moments it reads ahead of reading them (#999).
struct SectionPlan {
    /// Lowest-beam coverage floor per node (#514).
    coverage_floor: Vec<f64>,
    /// Each cell's gate, row-major `[node][height]` — shared by every
    /// quantity.
    cells: Vec<Option<(usize, usize, usize)>>,
}

/// Plan one `Section` coverage of `entry`'s volume ([`sample_section`]):
/// the volume's polar field resampled on `(along-path-distance,
/// height-above-antenna)`, each cell's gate computed here, before the file
/// is read. `window` is the caller's selected elevation-angle band
/// `[lo, hi]` (from `z`) — cells whose 4/3-Earth-inverted beam angle
/// falls outside it become nodata.
///
/// The guard actually applied is `window ∩ this volume's own sweep
/// envelope`: a multi-timestep request derives `window` once from the
/// newest volume, but an older entry whose scan strategy reached a
/// lower ceiling must not have a cell that inverts to (say) 20° matched
/// to its 10° top sweep — intersecting per entry keeps each timestep
/// honest about the angles it actually surveyed.
///
/// `levels` are the advertised sweep angles a `z` selected (`None`: every
/// sweep). A cell then samples only when its nearest sweep is one of them
/// (matched as position matches a level, by [`round_elevation`]), so the
/// section shows exactly the selected sweeps' cells of the unfiltered
/// section and nothing of the sweeps between them (EDR 1.2
/// `/req/edr/z-response` B).
///
/// Returns the plan and the moments the section reads: every quantity at
/// each sweep a cell lands in (#994). `None` when the volume has no
/// section to show.
fn section_plan<'v>(
    entry: &'v VolumeEntry,
    path: &[(f64, f64)],
    heights_m: &[f64],
    quantities: &[String],
    window: (f64, f64),
    levels: Option<&[f64]>,
) -> Option<(SectionPlan, Vec<(&'v Sweep, &'v PolarMoment)>)> {
    if path.len() < 2 || heights_m.is_empty() || quantities.is_empty() {
        return None;
    }
    // Per-entry effective envelope: the selected window clamped to this
    // volume's surveyed sweep range. A volume with no finite sweeps is
    // skipped; one that doesn't cover the window yields all-nodata cells
    // (an inverted envelope rejects every beam angle).
    let entry_env = sweep_envelope(&entry.volume)?;
    let envelope = (window.0.max(entry_env.0), window.1.min(entry_env.1));
    // One flag per sweep, built once per entry so the per-cell check is O(1).
    let keep: Option<Vec<bool>> = levels.map(|levels| {
        entry
            .volume
            .sweeps
            .iter()
            .map(|s| levels.contains(&round_elevation(s.elangle)))
            .collect()
    });
    let site = &entry.volume.site;

    // Per-node geometry from the radar antenna — computed once and shared
    // across every quantity and every z level.
    let geom: Vec<(f64, f64)> = path
        .iter()
        .map(|&(lon, lat)| ground_distance_bearing(site.lon, site.lat, lon, lat))
        .collect();

    // Lowest-beam coverage floor per node (#514): the height of the
    // *effective* lowest surveyed angle (window ∩ this volume's envelope,
    // so a `z`-narrowed request gets the floor of the band actually
    // shown) over each node's ground distance. Below it the volume is
    // unobserved, not echo-free. Raw metres — a path through the radar
    // dips to 0 at the antenna and rises both ways for free.
    let coverage_floor: Vec<f64> = geom
        .iter()
        .map(|&(d, _)| beam_height_at_ground(envelope.0, d))
        .collect();

    // Each cell's gate, row-major [node][height] — geometry only, shared by
    // every quantity. The sweeps the cells land in name exactly the moments
    // the section reads, prefetched with one GET of the file (#994).
    let cells: Vec<Option<(usize, usize, usize)>> = geom
        .iter()
        .flat_map(|&(d, bearing)| {
            let keep = keep.as_deref();
            heights_m.iter().map(move |&h| {
                let (r, el) = ground_height_to_slant(d, h);
                slant_cell(&entry.volume, envelope, keep, r, bearing, el)
            })
        })
        .collect();
    let mut hit = vec![false; entry.volume.sweeps.len()];
    for &(index, _, _) in cells.iter().flatten() {
        hit[index] = true;
    }
    let volume: &'v PolarVolume = &entry.volume;
    let targets = quantities
        .iter()
        .flat_map(|quantity| {
            let hit = &hit;
            (0..volume.sweeps.len())
                .filter(move |&index| hit[index])
                .filter_map(move |index| slant_cell_moment(volume, quantity, (index, 0, 0)))
        })
        .collect();
    Some((
        SectionPlan {
            coverage_floor,
            cells,
        },
        targets,
    ))
}

/// One `Section` coverage from `plan` ([`section_plan`]): exposed via the
/// CoverageJSON composite axis `[t, lon, lat]` plus a numeric `z` axis in
/// metres, sampled from `pix`, which holds the volume's batch for the
/// plan's moments.
fn sample_section(
    entry: &VolumeEntry,
    plan: SectionPlan,
    pix: Pixels,
    path: &[(f64, f64)],
    heights_m: &[f64],
    quantities: &[String],
) -> Result<QueryResult, DataServerError> {
    let t = entry.volume.time;
    let nodes: Vec<(DateTime<Utc>, f64, f64)> =
        path.iter().map(|&(lon, lat)| (t, lon, lat)).collect();
    let mut ranges = HashMap::new();
    let mut param_descs = HashMap::new();
    let nz = heights_m.len();
    let nn = nodes.len();

    for quantity in quantities {
        let mut values: Vec<Option<f64>> = Vec::with_capacity(nn * nz);
        for cell in &plan.cells {
            let class = match *cell {
                Some(cell) => sample_slant_cell(&entry.volume, &entry.id, pix, quantity, cell)?,
                None => PixelClass::Masked,
            };
            // Only real values: clear-air `Undetect` and `Masked` are both
            // `None` (no point), unchanged from before #360.
            values.push(match class {
                PixelClass::Value(v) => Some(v),
                PixelClass::Undetect | PixelClass::Masked => None,
            });
        }
        ranges.insert(
            quantity.clone(),
            NdArray {
                shape: vec![nn, nz],
                axis_names: vec!["composite".to_string(), "z".to_string()],
                values,
                precision: VALUE_PRECISION,
            },
        );
        param_descs.insert(quantity.clone(), quantity_description(quantity));
    }

    Ok(QueryResult {
        domain: DomainDescription::Section {
            nodes,
            z: VerticalCoord {
                kind: VerticalKind::HeightAboveAntenna,
                values: heights_m.to_vec(),
            },
            coverage_floor: Some(plan.coverage_floor),
        },
        parameters: param_descs,
        ranges,
    })
}

/// Build the EDR coverages for one radar site at WGS84 `(lon, lat)`.
///
/// `(lon, lat)` is both the coverage's domain point and the sample
/// point: for a location query it is the radar site itself; for a
/// position query it is the requested point against the nearest site.
///
/// With `levels = None` the result is one `VerticalProfile` per timestep
/// (reflectivity vs. elevation angle); with `levels = Some(..)` it is one
/// `PointSeries` per requested level (a time series at that sweep).
fn site_coverages(
    volumes: &[VolumeEntry],
    pix: Pixels,
    lon: f64,
    lat: f64,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    parameters: Option<&[String]>,
    levels: Option<&[f64]>,
) -> Result<Vec<QueryResult>, DataServerError> {
    let selected: Vec<&VolumeEntry> = match datetime {
        Some((start, end)) => volumes
            .iter()
            .filter(|e| e.volume.time >= start && e.volume.time <= end)
            .collect(),
        None => volumes.iter().collect(),
    };
    if selected.is_empty() {
        return Err(DataServerError::LocationNotFound(
            "No PVOL data available for the requested time range".into(),
        ));
    }

    let quantities = resolve_quantities(volumes, &selected, parameters)?;

    match levels {
        // `flatten` drops volumes that produced no plottable profile (every
        // elangle non-finite — `sample_profile` returns `Ok(None)`); the
        // walk stops at the first deadline or transient read error and
        // returns it (#993).
        None => {
            let profiles = walk_volumes(
                &READ_BUDGET,
                pix,
                &selected,
                |e| {
                    let levels = profile_levels(&e.volume);
                    (profile_targets(&e.volume, &levels, &quantities), levels)
                },
                |e, levels, pix| sample_profile(e, pix, lon, lat, &quantities, levels),
            )?;
            Ok(profiles.into_iter().flatten().collect())
        }
        Some(lvls) => {
            let times: Vec<DateTime<Utc>> = selected.iter().map(|e| e.volume.time).collect();
            // Drop a level only when the point was never *measured* there —
            // every sample `Masked` (out of the sweep's range, or no sweep at
            // the level carries the quantity). Clear air (`undetect`) IS a
            // measurement — the radar looked and saw nothing — so an
            // all-clear-air series is kept and serves HTTP 200 with null
            // values; collapsing it into the 404 made "no rain at this point
            // for an hour" an error. With every level dropped,
            // `finalize_single_site` turns the empty result into a 404.
            Ok(
                level_series(&selected, pix, lon, lat, lvls, &quantities, &times)?
                    .into_iter()
                    .filter_map(|(qr, measured)| measured.then_some(qr))
                    .collect(),
            )
        }
    }
}

/// Resolve a requested EDR `z` selector against a `canonical` set of
/// advertised sweep angles. `None` (or an empty selector) means "every
/// level — a profile". `canonical` is the collection's (or site's)
/// advertised vertical axis; `None` there means the collection exposes no
/// sweeps to select with `z` (a 400). A requested angle keeps a sweep only
/// within [`SWEEP_MATCH_TOLERANCE_DEG`] of it; when none does, the request
/// is a 400 like a `z` interval that selects no level.
fn resolve_levels(
    canonical: Option<&[f64]>,
    z: Option<&[f64]>,
) -> Result<Option<Vec<f64>>, DataServerError> {
    let Some(zs) = z.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let canonical = canonical.ok_or_else(|| {
        DataServerError::InvalidParameter(
            "this PVOL collection has no elevation sweeps to select with `z`".into(),
        )
    })?;
    let snapped = snap_levels(zs, canonical);
    if snapped.is_empty() {
        return Err(DataServerError::InvalidParameter(format!(
            "`z` selects none of the collection's available levels: no elevation sweep \
             lies within {SWEEP_MATCH_TOLERANCE_DEG}° of a requested angle \
             (sweeps: {canonical:?})"
        )));
    }
    Ok(Some(snapped))
}

/// Run a point-style EDR query (position / single-site location) against
/// one site's `volumes`, sampling at WGS84 `(lon, lat)`: resolve the `z`
/// selector against the site's `canonical` sweep angles, build the
/// coverages, and wrap them per [`finalize_single_site`]. Shared by the
/// network engine (after it picks a site) and each per-site view.
#[allow(clippy::too_many_arguments)]
fn site_point_query(
    volumes: &[VolumeEntry],
    pix: Pixels,
    lon: f64,
    lat: f64,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    parameters: Option<&[String]>,
    z: Option<&[f64]>,
    canonical: Option<&[f64]>,
) -> Result<CoverageResponse, DataServerError> {
    let levels = resolve_levels(canonical, z)?;
    let covs = site_coverages(
        volumes,
        pix,
        lon,
        lat,
        datetime,
        parameters,
        levels.as_deref(),
    )?;
    finalize_single_site(covs, &levels)
}

/// Parse + resample a WKT `LINESTRING` into the evenly-spaced node path a
/// cross-section samples, rejecting a degenerate (< 2-node) path. Shared
/// by the network engine's and the per-site view's `query_trajectory`.
fn resample_section_path(coords: &str) -> Result<Vec<(f64, f64)>, DataServerError> {
    let vertices = parse_linestring_coords(coords)?;
    let path = resample_path(&vertices);
    if path.len() < 2 {
        return Err(DataServerError::InvalidParameter(
            "LINESTRING must trace a non-degenerate path".into(),
        ));
    }
    Ok(path)
}

/// Build the trajectory cross-section coverage(s) for one site's
/// `volumes` along an already-resampled `path`. Time-filters the volumes,
/// resolves quantities + the `z` angle window, sizes the height axis from
/// the path's farthest reach, and emits one `Section` per timestep
/// (`Single` for one step, `Collection` otherwise). Shared by the network
/// engine (after it picks the nearest site) and each per-site view.
///
/// `z` selects sweeps as on position and area ([`resolve_levels`] against
/// the site's `canonical` sweep angles, within
/// [`SWEEP_MATCH_TOLERANCE_DEG`]): a `z` matching no sweep is the same
/// 400, and the section keeps only the matched sweeps' cells.
#[allow(clippy::too_many_arguments)]
fn site_trajectory(
    volumes: &[VolumeEntry],
    pix: Pixels,
    path: &[(f64, f64)],
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    parameters: Option<&[String]>,
    z: Option<&[f64]>,
    canonical: Option<&[f64]>,
) -> Result<CoverageResponse, DataServerError> {
    // EDR 1.2 `/req/edr/z-response` B: only sweeps whose angle intersects
    // `z`. Validated before the time filter, as position does.
    let levels = resolve_levels(canonical, z)?;
    let selected: Vec<&VolumeEntry> = match datetime {
        Some((start, end)) => volumes
            .iter()
            .filter(|e| e.volume.time >= start && e.volume.time <= end)
            .collect(),
        None => volumes.iter().collect(),
    };
    if selected.is_empty() {
        return Err(DataServerError::LocationNotFound(
            "No PVOL data available for the requested time range".into(),
        ));
    }

    let quantities = resolve_quantities(volumes, &selected, parameters)?;

    // The selected sweep angles bound the angle window; derive it and the
    // matching height axis from the most recent volume. Selected angles
    // the newest volume does not survey (an older scan strategy's) surface
    // as `InvalidParameter` (400) rather than a silently empty Section.
    let ref_volume = &selected.last().unwrap().volume;
    let window = angle_window(levels.as_deref(), ref_volume)?;
    // The path's farthest ground distance from the radar sizes the
    // height-axis ceiling for the selected top angle.
    let max_ground_dist = path
        .iter()
        .map(|&(lon, lat)| {
            ground_distance_bearing(ref_volume.site.lon, ref_volume.site.lat, lon, lat).0
        })
        .fold(0.0_f64, f64::max);
    let heights = height_axis(window.1, max_ground_dist);
    if heights.is_empty() {
        return Err(DataServerError::InvalidParameter(
            "trajectory `z` resolved to an empty axis".into(),
        ));
    }

    // The first deadline or transient read error ends the walk and is the
    // response (504/503): the volumes after it are never decoded, let alone
    // marked bad (#993).
    let coverages: Vec<QueryResult> = walk_volumes(
        &READ_BUDGET,
        pix,
        &selected,
        |e| match section_plan(e, path, &heights, &quantities, window, levels.as_deref()) {
            Some((plan, targets)) => (targets, Some(plan)),
            None => (Vec::new(), None),
        },
        |e, plan, pix| {
            plan.map(|plan| sample_section(e, plan, pix, path, &heights, &quantities))
                .transpose()
        },
    )?
    .into_iter()
    .flatten()
    .collect();
    if coverages.is_empty() {
        return Err(DataServerError::LocationNotFound(
            "No PVOL volumes produced a section for the requested path".into(),
        ));
    }
    if coverages.len() == 1 {
        // Single timestep — emit one Coverage rather than a one-item
        // collection, matching the `query_location` precedent.
        Ok(CoverageResponse::Single(
            coverages.into_iter().next().unwrap(),
        ))
    } else {
        Ok(CoverageResponse::Collection(coverages))
    }
}

/// The 404 of a point query (position, location, area at the antenna)
/// whose every level was dropped: no sample was a value or clear air
/// (`PixelClass::Masked`). Names each way a sample is masked (#1046).
const NOT_MEASURED: &str = "this radar has no measurement at the sampled position for the \
     requested elevation angle(s)/parameter(s): the position is outside the selected \
     sweep's range, the sweep does not carry the parameter, the volume flags the gate as \
     nodata, or the sweep's data could not be read";

/// Wrap one site's coverages: a request pinned to exactly one level is a
/// single `PointSeries` (`Single`); every other shape is a `Collection`.
fn finalize_single_site(
    covs: Vec<QueryResult>,
    levels: &Option<Vec<f64>>,
) -> Result<CoverageResponse, DataServerError> {
    // No plottable coverage — every profile/level was dropped because the
    // radar has no measurement of the point there: out of the selected
    // sweep's range, the sweep lacks the requested quantity, the gate is
    // `nodata`, or the moment is known bad (a missing file or a failed
    // decode reads as nodata). Clear air is a measurement and is NOT
    // dropped. An empty `CoverageCollection` is invalid CoverageJSON and
    // would serve HTTP 200 for what is really "not observed", so surface a
    // 404. Checked first so it covers both the single-level and
    // multi-coverage shapes.
    if covs.is_empty() {
        return Err(DataServerError::LocationNotFound(NOT_MEASURED.into()));
    }
    if matches!(levels, Some(l) if l.len() == 1) {
        // A single pinned level yields exactly one (non-null) coverage.
        return Ok(CoverageResponse::Single(covs.into_iter().next().unwrap()));
    }
    Ok(CoverageResponse::Collection(covs))
}

// ---------------------------------------------------------------------------
// Per-site collections
// ---------------------------------------------------------------------------

impl PolarVolumeEngine {
    /// `(nod, label)` for every radar site with usable metadata, sorted by
    /// `nod`, from **one** catalog snapshot.
    ///
    /// The loader calls this after construction (one synchronous scan has
    /// already run) to expand this source config into N per-site OGC
    /// collections — one [`site_view`](Self::site_view) per entry. `label`
    /// is the site's place name (ODIM `/what` PLC) or its `nod` when none.
    ///
    /// Enumerates `by_site_meta`, **not** `by_site`: a site whose latest
    /// volume has no usable lowest sweep is absent from `by_site_meta`, so
    /// registering it would yield a collection with no parameters/extent
    /// (every WMS GetMap then 400s). Returning `(nod, label)` from a single
    /// snapshot also keeps the registered id and title consistent even if a
    /// background poll swaps the catalog mid-registration. Snapshot — the
    /// server's recovery loop compares it with the sites it registered and
    /// re-runs the expansion once a poll brings a new one (#1462); a site
    /// that leaves the catalog keeps its collection until an admin reload, or
    /// until [`Self::sites_to_forget`] names it.
    pub fn sites(&self) -> Vec<(String, String)> {
        let catalog = self.catalog.load();
        let mut sites: Vec<(String, String)> = catalog
            .by_site_meta
            .iter()
            .map(|(nod, meta)| (nod.clone(), meta.plc.clone().unwrap_or_else(|| nod.clone())))
            .collect();
        sites.sort_by(|a, b| a.0.cmp(&b.0));
        sites
    }

    /// The base collection id of this source (the `{base}` in each per-site
    /// `{base}-{nod}` collection id). Used by `/health` to key per-site
    /// temporal extents.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// Per-site `(nod, volume times)` from **one** catalog snapshot, sorted
    /// by `nod`. Lets `/health` build each site's temporal extent without
    /// allocating a `PolarVolumeSiteView` per site (one `ArcSwap` load for
    /// the whole network, not one per site) — keeping the per-request
    /// accessor O(1)-from-a-snapshot per the CLAUDE.md hot-path rule.
    pub fn site_times(&self) -> Vec<(String, Vec<DateTime<Utc>>)> {
        let catalog = self.catalog.load();
        let mut out: Vec<(String, Vec<DateTime<Utc>>)> = catalog
            .by_site_meta
            .iter()
            .map(|(nod, meta)| (nod.clone(), meta.times.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Radar sites for the storm-cell beam-geometry join (#642): one
    /// catalog snapshot, no decoding, sorted by `nod`.
    fn radar_sites_snapshot(&self) -> Vec<ds_core::radar_sites::RadarSiteInfo> {
        let catalog = self.catalog.load();
        let mut sites: Vec<ds_core::radar_sites::RadarSiteInfo> = catalog
            .by_site_meta
            .iter()
            .map(|(nod, meta)| ds_core::radar_sites::RadarSiteInfo {
                id: nod.clone(),
                name: meta.plc.clone(),
                lon: meta.lon,
                lat: meta.lat,
                antenna_height_m: meta.height_m,
                max_range_m: meta.coverage_radius_m,
                lowest_sweep_range_m: meta.lowest_sweep_range_m,
                lowest_elevation_deg: meta.vertical.as_ref().and_then(|v| {
                    v.levels
                        .iter()
                        .copied()
                        .filter(|x| x.is_finite())
                        .min_by(f64::total_cmp)
                }),
                lowest_beamwidth_v_deg: meta.beamwidth_v_deg,
            })
            .collect();
        sites.sort_by(|a, b| a.id.cmp(&b.id));
        sites
    }

    /// Build a [`PolarVolumeSiteView`] scoped to radar `nod`, sharing this
    /// engine's live catalog (`ArcSwap`) so the view tracks poll-loop
    /// updates without re-parsing. `collection_id` is the per-site OGC
    /// collection id (`{base}-{nod}`) used in the view's error messages.
    pub fn site_view(&self, nod: &str, collection_id: &str) -> PolarVolumeSiteView {
        PolarVolumeSiteView {
            catalog: self.catalog.clone(),
            source: self.source.clone(),
            nod: nod.to_string(),
            collection_id: collection_id.to_string(),
            resampling: self.resampling,
            _slot: self.hold_site(nod),
        }
    }

    /// Radar `nod`'s place in the source's cap (`[odim] max_sites`, #1619),
    /// kept until the last holder drops it. The server holds one per site it
    /// lists as registered, so a source whose `apis` names only `features`,
    /// which keeps no views, is capped too.
    pub fn hold_site(&self, nod: &str) -> Arc<SiteSlot> {
        self.parse_cache.sites.hold(nod)
    }

    /// The held sites absent from the catalog for `[odim]
    /// forget_sites_after`, for the server to drop (#1619). Empty without
    /// the setting.
    pub fn sites_to_forget(&self) -> HashSet<String> {
        let sites = &self.parse_cache.sites;
        self.rules
            .forget_after
            .map(|limit| sites.absent_for(limit))
            .unwrap_or_default()
    }

    /// Lengthen every absence the scans have counted, for tests: the least
    /// `forget_sites_after` is a day.
    #[doc(hidden)]
    pub fn lengthen_absences(&self, time: Duration) {
        self.parse_cache.sites.lengthen_absences(time);
    }
}

// ---------------------------------------------------------------------------
// FeatureEngine: network site inventory
// ---------------------------------------------------------------------------
//
// Model B freed the network-level (base) id; this serves it as an OGC API -
// Features collection — one Point Feature per radar site, projected from the
// engine's shared `by_site_meta` snapshot. The per-site EDR/Map *views* serve
// per-site data; the owning *engine* serves the network inventory. Mirrors the
// PostGIS station-as-Feature pattern (`engine-postgis/src/feature.rs`).

impl PolarVolumeEngine {
    /// Project one site's [`SiteMeta`] into an OGC Feature. `id` = ODIM NOD;
    /// geometry = the antenna point (WGS84); properties carry the site's
    /// identity, geometry, measured quantities, sweep angles, coverage, and the
    /// per-site collection id so a client can jump to its EDR/WMS layers.
    fn site_to_feature(&self, nod: &str, meta: &SiteMeta) -> Feature {
        let opt_str = |o: &Option<String>| {
            o.clone()
                .map(PropertyValue::String)
                .unwrap_or(PropertyValue::Null)
        };
        let mut props: HashMap<String, PropertyValue> = HashMap::new();
        props.insert("nod".into(), PropertyValue::String(nod.to_string()));
        props.insert("name".into(), opt_str(&meta.plc));
        props.insert("wmo".into(), opt_str(&meta.wmo));
        props.insert("longitude".into(), PropertyValue::Float(meta.lon));
        props.insert("latitude".into(), PropertyValue::Float(meta.lat));
        props.insert(
            "antenna_height_m".into(),
            PropertyValue::Float(meta.height_m),
        );
        let opt_float = |v: Option<f64>| v.map_or(PropertyValue::Null, PropertyValue::Float);
        let strings = |list: &[String]| {
            PropertyValue::List(list.iter().cloned().map(PropertyValue::String).collect())
        };
        props.insert("quantities".into(), strings(&meta.quantities));
        // What the files state of the antenna, the sweeps and their quality
        // processing (#653); null or empty where they state nothing.
        props.insert("beamwidth_h_deg".into(), opt_float(meta.beamwidth_h_deg));
        props.insert("beamwidth_v_deg".into(), opt_float(meta.beamwidth_v_deg));
        props.insert(
            "nyquist_velocities".into(),
            PropertyValue::List(
                meta.nyquist
                    .iter()
                    .map(|&(angle, ni)| {
                        PropertyValue::Object(vec![
                            ("elevation_angle".into(), PropertyValue::Float(angle)),
                            ("nyquist_velocity_ms".into(), opt_float(ni)),
                        ])
                    })
                    .collect(),
            ),
        );
        props.insert("quality_tasks".into(), strings(&meta.quality_tasks));
        let angles = meta
            .vertical
            .as_ref()
            .map(|v| v.levels.iter().copied().map(PropertyValue::Float).collect())
            .unwrap_or_default();
        props.insert("elevation_angles".into(), PropertyValue::List(angles));
        props.insert(
            "coverage_radius_m".into(),
            opt_float(meta.coverage_radius_m),
        );
        props.insert(
            "latest_volume_time".into(),
            meta.times
                .last()
                .map(|t| {
                    PropertyValue::String(t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                })
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "volume_count".into(),
            PropertyValue::Integer(meta.times.len() as i64),
        );
        let site_collection = format!("{}-{}", self.collection_id, nod);
        props.insert(
            "collection".into(),
            PropertyValue::String(site_collection.clone()),
        );
        Feature {
            id: nod.to_string(),
            geometry: Arc::new(Geometry::Point {
                x: meta.lon,
                y: meta.lat,
            }),
            properties: Arc::new(props),
            // The site's own collection, its volumes (#1143).
            related: vec![ds_core::feature::Related {
                target: ds_core::feature::RelatedTarget::Collection(site_collection),
                title: "Radar site collection".into(),
            }],
        }
    }
}

/// True if any of `times` falls within `interval` (open bounds = unbounded).
fn any_time_in_interval(times: &[DateTime<Utc>], interval: &DatetimeInterval) -> bool {
    times
        .iter()
        .any(|t| interval.start.is_none_or(|s| *t >= s) && interval.end.is_none_or(|e| *t <= e))
}

/// FNV-1a fold of `bytes` into the running hash `h`.
fn fnv1a_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Antenna-point bounding box `[w,s,e,n]` over all sites, or `None` when empty.
/// Bounds the Feature *points* (what `get_features` filters `bbox` on), NOT the
/// wider radar coverage bboxes — advertising the coverage bbox would let a
/// conformant client query a bbox the extent claims to cover yet get zero
/// results. Computed once at catalog-build time.
fn features_extent_of(by_site_meta: &HashMap<String, SiteMeta>) -> Option<[f64; 4]> {
    let mut acc: Option<[f64; 4]> = None;
    for m in by_site_meta.values() {
        let b = [m.lon, m.lat, m.lon, m.lat];
        acc = Some(match acc {
            None => b,
            Some(a) => [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ],
        });
    }
    acc
}

/// Earliest and latest volume time over all sites, or `None` without a
/// volume. Computed once at catalog-build time.
fn features_time_of(
    by_site_meta: &HashMap<String, SiteMeta>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let first = by_site_meta
        .values()
        .filter_map(|m| m.times.first())
        .min()?;
    let last = by_site_meta.values().filter_map(|m| m.times.last()).max()?;
    Some((*first, *last))
}

/// Opaque content hash of the whole site inventory — the FeatureEngine
/// `data_version`. Changes iff any Feature's serialized content changes, so a
/// poll refresh invalidates any (future) vector-tile ETag. Folds **every**
/// property-bearing field, with a delimiter after each variable-length string
/// (fixed-width numerics are self-delimiting). `nods` must be sorted for
/// determinism. Computed once at catalog-build time, not per render.
fn feature_version_of(nods: &[String], by_site_meta: &HashMap<String, SiteMeta>) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64; // FNV-1a offset basis
    for nod in nods {
        let Some(meta) = by_site_meta.get(nod) else {
            continue;
        };
        // Variable-length strings: delimit (US, 0x1f) so `nod||plc` can't alias.
        for s in [
            nod.as_str(),
            meta.plc.as_deref().unwrap_or(""),
            meta.wmo.as_deref().unwrap_or(""),
        ] {
            h = fnv1a_update(h, s.as_bytes());
            h = fnv1a_update(h, b"\x1f");
        }
        // Fixed-width numerics (self-delimiting): geometry + corrigible metadata.
        for f in [
            meta.lon,
            meta.lat,
            meta.height_m,
            meta.coverage_radius_m.unwrap_or(f64::NAN),
            meta.beamwidth_h_deg.unwrap_or(f64::NAN),
            meta.beamwidth_v_deg.unwrap_or(f64::NAN),
        ] {
            h = fnv1a_update(h, &f.to_bits().to_le_bytes());
        }
        let epoch = meta.times.last().map(|t| t.timestamp()).unwrap_or(0);
        h = fnv1a_update(h, &epoch.to_le_bytes());
        h = fnv1a_update(h, &(meta.times.len() as u64).to_le_bytes());
        // Quantities are sorted at construction; sort here too so the hash never
        // relies on that. Delimit with the same `\x1f` used for the other
        // variable-length fields (impossible in an `[A-Z0-9]+` ODIM code) to
        // avoid cross-boundary collisions.
        let mut qs: Vec<&str> = meta.quantities.iter().map(String::as_str).collect();
        qs.sort_unstable();
        for q in qs {
            h = fnv1a_update(h, q.as_bytes());
            h = fnv1a_update(h, b"\x1f");
        }
        // Sweep elevation angles (length-prefixed; fixed-width entries).
        let levels = meta
            .vertical
            .as_ref()
            .map(|v| v.levels.as_slice())
            .unwrap_or(&[]);
        h = fnv1a_update(h, &(levels.len() as u64).to_le_bytes());
        for a in levels {
            h = fnv1a_update(h, &a.to_bits().to_le_bytes());
        }
        h = fnv1a_update(h, &(meta.nyquist.len() as u64).to_le_bytes());
        for (angle, ni) in &meta.nyquist {
            h = fnv1a_update(h, &angle.to_bits().to_le_bytes());
            h = fnv1a_update(h, &ni.unwrap_or(f64::NAN).to_bits().to_le_bytes());
        }
        for task in &meta.quality_tasks {
            h = fnv1a_update(h, task.as_bytes());
            h = fnv1a_update(h, b"\x1f");
        }
    }
    h
}

impl ds_core::radar_sites::RadarSiteSource for PolarVolumeEngine {
    fn radar_sites(&self) -> Vec<ds_core::radar_sites::RadarSiteInfo> {
        self.radar_sites_snapshot()
    }
}

impl FeatureEngine for PolarVolumeEngine {
    fn filterables(&self) -> ds_core::feature::FilterableProperties {
        static NAMES: std::sync::LazyLock<ds_core::feature::FilterableProperties> =
            std::sync::LazyLock::new(|| {
                Arc::new(
                    [
                        "nod",
                        "name",
                        "wmo",
                        "longitude",
                        "latitude",
                        "antenna_height_m",
                        "quantities",
                        "elevation_angles",
                        "coverage_radius_m",
                        "beamwidth_h_deg",
                        "beamwidth_v_deg",
                        "quality_tasks",
                        "latest_volume_time",
                        "volume_count",
                        "collection",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                )
            });
        NAMES.clone()
    }

    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        let catalog = self.catalog.load();
        // `sorted_nods` is pre-sorted at catalog-build time, so paging is
        // deterministic with no per-request sort — just look up, filter, page.
        let mut filtered: Vec<(&String, &SiteMeta)> = catalog
            .sorted_nods
            .iter()
            .filter_map(|nod| catalog.by_site_meta.get(nod).map(|m| (nod, m)))
            .filter(|(_, m)| {
                query
                    .bbox
                    .as_ref()
                    .is_none_or(|b: &Bbox| b.contains(m.lon, m.lat))
            })
            // `datetime` keeps sites with a volume within the interval (issue
            // #285's chosen semantics). `m.times` spans only the retained
            // catalog window (`time_window` / `max_files`), so an interval
            // entirely before that horizon matches no site and yields an empty
            // FeatureCollection — the OGC-conformant "no data in window" result
            // (an empty 200, not a 400), not a bug.
            .filter(|(_, m)| {
                query
                    .datetime
                    .as_ref()
                    .is_none_or(|dt| any_time_in_interval(&m.times, dt))
            })
            .collect();

        if !query.property_filters.is_empty() {
            let filters = ds_core::feature::PropertyFilters::new(&query.property_filters);
            filtered.retain(|(nod, m)| filters.matches_feature(&self.site_to_feature(nod, m)));
        }
        let number_matched = filtered.len();
        let offset = query.offset.min(number_matched);
        // Mirror `CsvEngine::get_features`: `limit` is taken verbatim (`0` ⇒ an
        // empty page, not "all"), and `offset + limit` is saturating so an
        // un-capped large `limit` can't wrap in release before the clamp. The
        // API layer clamps `limit` to `[1, 1000]`, so `0` only arises from
        // internal callers.
        let end = offset.saturating_add(query.limit).min(number_matched);
        let features: Vec<Feature> = filtered[offset..end]
            .iter()
            .map(|(nod, m)| self.site_to_feature(nod, m))
            .collect();

        let number_returned = features.len();
        let next_offset = if end < number_matched {
            Some(end)
        } else {
            None
        };

        Ok(FeaturePage {
            features,
            number_matched: Some(number_matched),
            number_returned,
            next_offset,
            next_cursor: None,
        })
    }

    fn get_feature(&self, feature_id: &str) -> Result<Feature, DataServerError> {
        let catalog = self.catalog.load();
        let meta = catalog
            .by_site_meta
            .get(feature_id)
            .ok_or_else(|| DataServerError::FeatureNotFound(feature_id.to_string()))?;
        Ok(self.site_to_feature(feature_id, meta))
    }

    fn feature_count(&self) -> usize {
        self.catalog.load().by_site_meta.len()
    }

    fn spatial_extent(&self) -> Option<[f64; 4]> {
        // O(1) snapshot read — precomputed in `derive_catalog`.
        self.catalog.load().features_extent
    }

    /// The retained volumes' span, which `datetime` selects sites within
    /// (#1143). O(1) snapshot read — precomputed in `derive_catalog`.
    fn temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.catalog.load().features_time
    }

    /// The collection's description is the network's, shared with its
    /// per-site collections of volumes; its items are the sites (#1143).
    fn items_description(&self) -> Option<&'static str> {
        Some("Radar site inventory: one point per radar. Each site's volumes are in its own collection.")
    }

    fn data_version(&self) -> u64 {
        // O(1) snapshot read — precomputed in `derive_catalog`.
        self.catalog.load().feature_version
    }
}

/// A single radar site exposed as its own OGC collection.
///
/// Where [`PolarVolumeEngine`] owns the source scan, parse cache, and poll
/// loop for a whole radar *network*, a `PolarVolumeSiteView` is a thin,
/// cheap handle scoped to one site `nod`: its `MapEngine`/`EdrEngine`
/// surface advertises **bare quantity** parameters (`DBZH`, `VRADH`, …),
/// a single location (the antenna), and the one site's spatial/vertical/
/// temporal extents. Many views share one engine's `Arc<ArcSwap<Catalog>>`,
/// so they all see poll-loop refreshes for free.
///
/// The site is not a sub-resource of a network collection: there is no
/// network-level collection at all — each radar is registered
/// independently. The parse cache, poll loop, and shutdown all live on the
/// owning engine.
pub struct PolarVolumeSiteView {
    /// Live catalog shared with the owning [`PolarVolumeEngine`].
    pub(crate) catalog: Arc<ArcSwap<Catalog>>,
    /// The owning engine's file source, shared so the view can lazily
    /// re-fetch a volume's bytes to decode a moment's pixels on demand.
    pub(crate) source: Arc<Source>,
    /// ODIM NOD code this view is scoped to.
    pub(crate) nod: String,
    /// Per-site OGC collection id (`{base}-{nod}`), for error messages.
    pub(crate) collection_id: String,
    /// Resampling method for the Cartesian render (`OdimConfig.resampling`),
    /// inherited from the owning engine. WMS/Maps/Tiles only.
    pub(crate) resampling: ResamplingMethod,
    /// The site's place in the source's cap (`OdimConfig.max_sites`), kept
    /// while a view of it lives: until a reload drops its collection.
    pub(crate) _slot: Arc<SiteSlot>,
}

/// The metadata of a site view whose site has no metadata in the catalog
/// (its volumes left it, or none has moments): no layers, no times, no
/// extent. One process-wide snapshot, never rebuilt per call.
static NO_SITE_INFO: std::sync::LazyLock<Arc<RasterInfo>> = std::sync::LazyLock::new(|| {
    Arc::new(RasterInfo {
        native_crs: "CRS:84".to_string(),
        spatial_extent: None,
        times: Vec::new(),
        parameter: String::new(),
        unit: String::new(),
        parameters: Vec::new(),
        vertical: None,
        grid_size: None,
        layer_subtitle: None,
        reference_times: Vec::new(),
        native_grid: None,
    })
});

/// The map of a kept site (#1516): `width × height` of nodata, one byte a
/// pixel, which every API serves as the empty image of a view without data.
fn kept_site_tile(width: u32, height: u32) -> RasterTile {
    RasterTile {
        width,
        height,
        values: RasterValues::U8 {
            data: vec![0; width as usize * height as usize],
            nodata: Some(0),
            gain: 1.0,
            offset: 0.0,
        },
    }
}

/// The volume `get_raster_tile` renders for a requested time: nearest by
/// absolute time difference, latest when `None`. The ONLY implementation of
/// this selection — the render path and `MapEngine::resolve_time` (the
/// cache-key authority, #507) both call it, so they cannot drift.
fn select_volume_entry(
    volumes: &[VolumeEntry],
    time: Option<DateTime<Utc>>,
) -> Option<&VolumeEntry> {
    match time {
        Some(target) => volumes
            .iter()
            .min_by_key(|e| (e.volume.time - target).num_seconds().abs()),
        None => volumes.last(),
    }
}

impl PolarVolumeSiteView {
    /// The site's metadata and volumes, oldest first, while the catalog
    /// lists the site: its `by_site_meta` entry, which `sites()`, `/health`
    /// and the map metadata read. `None` for a kept site (#1516), whose
    /// volumes left the catalog, or whose newest volume has no moments: its
    /// collection stays until a reload.
    fn listed<'c>(&self, catalog: &'c Catalog) -> Option<(&'c SiteMeta, &'c [VolumeEntry])> {
        let meta = catalog.by_site_meta.get(&self.nod)?;
        let volumes = catalog.by_site.get(&self.nod)?;
        Some((meta, volumes))
    }

    /// The time of the volume a map of the site draws for `time`, through
    /// [`select_volume_entry`]; `None` for a kept site.
    fn drawn_time(&self, time: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        let catalog = self.catalog.load();
        let (_, volumes) = self.listed(&catalog)?;
        select_volume_entry(volumes, time).map(|e| e.volume.time)
    }
}

impl MapEngine for PolarVolumeSiteView {
    /// The site's map at `time`, which must be what [`Self::resolve_time`]
    /// returned (#1516): a volume's time while the catalog lists the site,
    /// `None` for a kept site, whose map is empty. Each key draws one map
    /// or fails, never another key's map, as the caches keep every map
    /// under its key. A caller that wants the latest volume passes
    /// `resolve_time(None, None)`: `None` itself never draws a volume.
    #[allow(clippy::too_many_arguments)]
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        parameter: Option<&str>,
        z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let catalog = self.catalog.load();
        let Some((meta, site_volumes)) = self.listed(&catalog) else {
            // A kept site (#1516). `resolve_time` keys its maps on no time,
            // which no volume draws under, and a map without one is empty
            // in every layer, the CELLS overlay's included: the empty image
            // in every API, cached only under that key, so a volume that
            // returns, a backfilled one at a time already asked for
            // included, draws. A time names the volume a request resolved
            // against an earlier catalog, which listed the site: that
            // render fails, and no cache keeps a failure.
            return match time {
                None => Ok(kept_site_tile(width, height)),
                Some(_) => Err(DataServerError::LocationNotFound(format!(
                    "[{}] radar site `{}` has no current volumes",
                    self.collection_id, self.nod
                ))),
            };
        };
        // A listed site resolves every request to a volume's time, so no
        // time is the kept site's key: the request resolved while the site
        // was kept, and its volumes came back before this render. Drawing
        // them would cache a real map under that key, served as current in
        // the site's next outage. A transient error instead, never cached:
        // the client's retry resolves a volume's time.
        let Some(time) = time else {
            return Err(DataServerError::ResourceExhausted);
        };

        // Derived storm-cell overlay (#367): outlines + centroid markers +
        // track polylines painted in output pixel space. Intercepted before
        // quantity resolution — CELLS is a layer, not a moment. `z` doesn't
        // apply (cells are 3-D objects, not per-sweep slices) and is
        // deliberately ignored, like the COMP engine ignores it for 2-D data.
        if parameter == Some(crate::cells::CELLS_PARAMETER) {
            drop(catalog);
            return self.cells_raster_tile(bbox, width, height, Some(time), output_crs);
        }

        // A per-site PVOL collection is still multi-parameter — one layer per
        // radar quantity (the bare quantity, no `<site>:` prefix). When no
        // quantity is named (a bare `LAYERS={site}` WMS request, or a Maps /
        // Tiles request with no `?parameter-name=`), default to the site's
        // advertised default quantity — the same as `raster_info().parameter`
        // and what the poll-time pre-warm decodes — instead of erroring,
        // matching the GRIB engine's default-parameter behaviour.
        let quantity = match parameter {
            Some(q) => q,
            None => Some(meta.volume_info.default_quantity.as_str())
                .filter(|q| !q.is_empty())
                .ok_or_else(|| {
                    DataServerError::InvalidParameter(format!(
                        "[{}] PVOL collection has no quantities to render",
                        self.collection_id
                    ))
                })?,
        };

        // Select the volume nearest `time`.
        let entry = select_volume_entry(site_volumes, Some(time)).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no volumes",
                self.collection_id, self.nod
            ))
        })?;

        // Runs inside `spawn_blocking` (api-{wms,maps,tiles} dispatch
        // `get_raster_tile` there) — drive any S3 pixel fetch on the runtime
        // handle, since `block_in_place` panics on a `spawn_blocking` thread.
        let handle = spawn_blocking_pixel_handle();
        let pix = Pixels {
            moments: None,
            source: &self.source,
            handle: handle.as_ref(),
        };
        polar_sample(
            &entry.volume,
            &entry.id,
            pix,
            quantity,
            bbox,
            width,
            height,
            output_crs,
            z,
            self.resampling,
        )
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    /// The site's metadata built with the catalog (#1485): an `Arc` clone
    /// from one `ArcSwap` load. A site whose volumes left the catalog
    /// answers with no layers until a reload drops its collection.
    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.catalog
            .load()
            .by_site_meta
            .get(&self.nod)
            .map_or_else(|| NO_SITE_INFO.clone(), |m| m.raster_info.clone())
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The cache-key authority (#507): the exact volume timestamp
        // `get_raster_tile` will render, via the SAME `select_volume_entry`
        // the render path uses. A kept site (#1516) resolves every time to
        // `None`, the one key its empty map is drawn under: no volume draws
        // under it, so a volume that returns at a time already asked for is
        // drawn, and no API pins a response to a time it did not draw.
        self.drawn_time(time)
    }

    /// 0 for a frame whose volume file is as first read, which is every
    /// frame of a source that never rewrites a file. A frame drawn from a
    /// file rewritten in place (#294) has the file's revision, so neither
    /// the rendered nor the meta-tile cache answers it with the old file's
    /// pixels, and it is not served `immutable`. `CELLS` draws its tracking
    /// window, so any rewritten volume in it counts.
    fn content_version_for(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
        _z: Option<f64>,
    ) -> u64 {
        let catalog = self.catalog.load();
        let Some((_, volumes)) = self.listed(&catalog) else {
            return 0;
        };
        let Some(entry) = select_volume_entry(volumes, time) else {
            return 0;
        };
        if parameter != Some(crate::cells::CELLS_PARAMETER) {
            return entry.volume.revision;
        }
        crate::cells::layer_window(volumes, entry.volume.time)
            .iter()
            .fold(0, |version: u64, e| match e.volume.revision {
                0 => version.rotate_left(1),
                revision => (version.rotate_left(1) ^ revision).max(1),
            })
    }

    /// The CELLS overlay (#367) draws tracked storm cells, not a moment: no
    /// position query answers it (#1064); WMS GetFeatureInfo picks its cells
    /// instead (`pick_features`, #1100).
    fn layer_shows_values(&self, parameter: &str) -> bool {
        parameter != crate::cells::CELLS_PARAMETER
    }

    /// The CELLS overlay draws its track trails at a reserved value (#410).
    fn layer_overlay(&self, parameter: &str) -> Option<LayerOverlay> {
        (parameter == crate::cells::CELLS_PARAMETER).then_some(crate::cells::CELLS_OVERLAY)
    }

    /// The CELLS overlay draws storm cells, which WMS GetFeatureInfo picks
    /// (#1100).
    fn layer_picks_features(&self, parameter: &str) -> bool {
        parameter == crate::cells::CELLS_PARAMETER
    }

    /// The tracked cell whose outline the CELLS overlay draws around the
    /// picked pixel ([`PolarVolumeSiteView::pick_cells`]).
    fn pick_features(
        &self,
        pick: &ds_core::feature_pick::FeaturePick<'_>,
    ) -> Result<ds_core::feature_pick::PickedFeatures, DataServerError> {
        if pick.parameter != Some(crate::cells::CELLS_PARAMETER) {
            return Err(DataServerError::InvalidParameter(format!(
                "[{}] only the {} layer draws features to pick",
                self.collection_id,
                crate::cells::CELLS_PARAMETER
            )));
        }
        self.pick_cells(pick)
    }

    /// The sweep angle `get_raster_tile` draws, through the SAME
    /// `select_volume_entry` and `drawn_sweep`, rounded as the advertised
    /// angles are: the sweep nearest `z`, else the lowest, among those that
    /// carry the quantity. WMS keys its caches on it, so two `ELEVATION`s
    /// drawing one sweep share their entries (#1477), and renders at it:
    /// the rounded angle draws the same sweep, the advertised angles being
    /// a tenth of a degree or more apart. GetFeatureInfo asks the position
    /// query for it (#1064). The position query matches `z` to a sweep
    /// exactly and reads only that one: on a split-cut scan whose lowest
    /// sweep lacks the quantity, the advertised first angle has no value
    /// where the map shows one, and an `ELEVATION` between sweeps would be
    /// a 400. CELLS ignores `z`; a site without volumes echoes it, and a
    /// volume none of whose sweeps carries the quantity has no sweep to
    /// draw: `None`.
    fn resolve_elevation(
        &self,
        parameter: Option<&str>,
        z: Option<f64>,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        if parameter == Some(crate::cells::CELLS_PARAMETER) {
            return z;
        }
        let catalog = self.catalog.load();
        let quantity = parameter.or_else(|| {
            catalog
                .by_site_meta
                .get(&self.nod)
                .map(|m| m.volume_info.default_quantity.as_str())
        });
        let Some((quantity, entry)) = quantity.zip(
            catalog
                .by_site
                .get(&self.nod)
                .and_then(|volumes| select_volume_entry(volumes, time)),
        ) else {
            // The render fails the same way.
            return z;
        };
        drawn_sweep(&entry.volume, quantity, z)
            .map(|sweep| round_elevation(sweep.elangle))
            .filter(|angle| angle.is_finite())
    }
}

/// Build a 3-D point cloud from one polar volume: every valid cell of every
/// sweep that carries `quantity`, placed at its true ECEF position via the
/// 4/3-Earth beam model (slant range → ground distance + height above the
/// antenna), then offset from the antenna's ECEF position.
///
/// This is the cross-section sampler ([`section_plan`]) generalized from a
/// 1-D path to the full `(sweep, ray, bin)` lattice. It uses real slant→ground
/// geometry — unlike the 2-D [`polar_sample`], which renders with the
/// ground-range interim. Azimuth is uniform `360/nrays` spacing (north-first,
/// clockwise — matching the 2-D sampler); reading per-ray `how/startazA` for
/// sector scans is a reader follow-up (#348).
fn volume_point_cloud(
    volume: &PolarVolume,
    file_id: &str,
    pix: Pixels,
    quantity: &str,
    min_value: Option<f64>,
) -> Result<VolumePointCloud, DataServerError> {
    let site = &volume.site;
    let center = geodetic_to_ecef(site.lon, site.lat, site.height);

    // Hard memory bound: a pathologically dense volume must not allocate an
    // unbounded cloud once this is reachable from an HTTP handler (#349).
    // `VolumePoint` is [f32; 3] + f64 = 24 B, so 8M points ≈ 192 MB; real
    // volumes are far smaller (the fivih demo is ~0.38M). On overflow we stop
    // and warn rather than fail the request.
    const MAX_POINTS: usize = 8_000_000;
    let mut truncated = false;

    // Reserve the true upper bound (every cell of every sweep carrying the
    // quantity), capped at MAX_POINTS, so the fill loop never reallocates.
    let upper_bound = volume
        .sweeps
        .iter()
        .filter(|s| s.moments.iter().any(|m| m.quantity == quantity))
        .map(|s| s.nrays.saturating_mul(s.nbins))
        .fold(0usize, usize::saturating_add)
        .min(MAX_POINTS);
    let mut points: Vec<VolumePoint> = Vec::with_capacity(upper_bound);
    // Geodetic region accumulators: lon/lat in radians, height in metres.
    let (mut west, mut east) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut south, mut north) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_h, mut max_h) = (f64::INFINITY, f64::NEG_INFINITY);

    'sweeps: for sweep in &volume.sweeps {
        if sweep.nrays == 0
            || sweep.nbins == 0
            || !sweep.rscale.is_finite()
            || sweep.rscale <= 0.0
            || !sweep.rstart.is_finite()
            || !sweep.elangle.is_finite()
        {
            continue;
        }
        let Some(moment) = sweep.moments.iter().find(|m| m.quantity == quantity) else {
            continue;
        };
        // A 3D render resolves its quantity up front (`volume_moments`, which
        // fails the request on a deadline or transient read), so this lookup
        // never fetches and an absent moment is unusable data. A caller
        // without that batch would read here: its deadline or storage
        // failure fails the cloud, never an empty one a cache keeps (#1046).
        let Some(pixels) = pix.moment(file_id, volume, moment, sweep.nrays, sweep.nbins)? else {
            continue;
        };
        let deg_per_ray = 360.0 / sweep.nrays as f64;
        for ray in 0..sweep.nrays {
            let bearing = (ray as f64 + 0.5) * deg_per_ray;
            for bin in 0..sweep.nbins {
                if points.len() >= MAX_POINTS {
                    truncated = true;
                    break 'sweeps;
                }
                let Some(v) = pixels.sample(
                    ray,
                    bin,
                    moment.gain,
                    moment.offset,
                    moment.nodata,
                    Some(moment.undetect),
                ) else {
                    continue;
                };
                if min_value.is_some_and(|min| v < min) {
                    continue;
                }
                let r = sweep.rstart + (bin as f64 + 0.5) * sweep.rscale;
                let (ground, h_above) = slant_to_ground_height(r, sweep.elangle);
                let (lon, lat) = destination_point(site.lon, site.lat, ground, bearing);
                let alt = site.height + h_above;
                let ecef = geodetic_to_ecef(lon, lat, alt);
                points.push(VolumePoint {
                    offset: [
                        (ecef[0] - center[0]) as f32,
                        (ecef[1] - center[1]) as f32,
                        (ecef[2] - center[2]) as f32,
                    ],
                    value: v,
                });
                let (lonr, latr) = (lon.to_radians(), lat.to_radians());
                west = west.min(lonr);
                east = east.max(lonr);
                south = south.min(latr);
                north = north.max(latr);
                min_h = min_h.min(alt);
                max_h = max_h.max(alt);
            }
        }
    }

    if truncated {
        tracing::warn!(
            "[PVOL] point cloud for site `{}` capped at {MAX_POINTS} points \
             (dense volume); remaining cells dropped",
            site.nod.as_deref().unwrap_or("?")
        );
    }

    // The region bounds the *included* points — exactly the tile's content,
    // which is what a 3D Tiles bounding volume must enclose. Correct for both
    // the full and the truncated (MAX_POINTS) cases: dropped cells are not in
    // the tile, so excluding them from the bounds is right, and a tighter
    // bound is better for frustum culling. An empty set ⇒ zeroed region, but
    // the caller maps "no points" to a 404 before encoding, so it's never used.
    let region = if points.is_empty() {
        [0.0; 6]
    } else {
        [west, south, east, north, min_h, max_h]
    };
    Ok(VolumePointCloud {
        rtc_center: center,
        region,
        points,
        quantity: quantity.to_string(),
        unit: quantities::quantity_unit(quantity).to_string(),
    })
}

/// Default voxel grid resolution `[n_radius, n_angle, n_height]`: 1° azimuth
/// bins (matching radar rays), ~2 km radial and ~420 m vertical cells over the
/// ranges below. ~2.2M cells.
pub(crate) const DEFAULT_VOXEL_DIMS: [usize; 3] = [128, 360, 48];
/// Hard cap on requested voxel-grid cell count (memory + sample-loop bound).
const MAX_VOXELS: usize = 32_000_000;
/// Height ceiling (metres above antenna) for the voxel grid — above any echo.
const VOXEL_HEIGHT_CEILING_M: f64 = 20_000.0;
/// Value written for **clear-air** (`undetect`) voxel cells (#360) — the shared
/// no-echo floor (so the engine fill and the isosurface seal use one constant,
/// not two hardcoded `-32`s). See [`ds_core::volume::NO_ECHO_FLOOR_DBZ`].
const NO_ECHO_FLOOR: f32 = ds_core::volume::NO_ECHO_FLOOR_DBZ;

/// Resample one polar volume into a regular cylindrical [`VoxelGrid`]: for each
/// `(radius, azimuth, height)` cell centre, invert to `(slant_range, elevation)`
/// via the 4/3-Earth beam model and classify the volume sample
/// ([`slant_cell`], with its sweep-envelope guard). Three outcomes
/// (#360): an echo → its value; **clear air** (`undetect`) → the finite
/// [`NO_ECHO_FLOOR`] (so an isosurface seals against it); **unmeasured**
/// (outside the beam fan — cone of silence, beyond range, below the lowest
/// beam) → `NaN` (so an isosurface leaves it open, not a fabricated cap). The
/// angle axis is azimuth `0..2π` (the encoder maps to the cylinder convention);
/// radius is ground range `0..max`, height `0..ceiling`.
/// Returns the grid plus the count of **echo** cells (clear-air floor cells are
/// not counted) — counted during the fill so the caller needn't re-scan up to
/// `MAX_VOXELS` cells.
/// One `(radius, height)` column of the voxel grid, resolved once and reused
/// across all azimuths. Everything [`slant_cell`] + [`sample_slant_cell`] derive from the
/// cell target *except* the ray index — the nearest sweep, the envelope/range
/// guards, the moment, the range bin, and the decoded pixels — depends only on
/// `(ground, height)`, never azimuth. Resolving per column turns the per-cell
/// work from "sweep scan + moment scan + pixel-cache lookup (two `Arc<str>`
/// allocations + hashes)" into a table index + one `sample_class`, a large
/// constant-factor win over `n_r × n_a × n_h` cells.
enum ColumnTarget {
    /// Outside the beam fan / unresolvable — `Masked` at every azimuth.
    Masked,
    /// Resolved to one sweep's range gate: sample `(ray(azimuth), bin)`.
    Gate {
        pixels: Arc<RawPixels>,
        nrays: usize,
        bin: usize,
        gain: f64,
        offset: f64,
        nodata: f64,
        undetect: f64,
    },
}

/// Resolve one `(slant_range, elevation)` target to its [`ColumnTarget`] —
/// the azimuth-independent prefix of [`slant_cell`] + [`sample_slant_cell`], guard for
/// guard, so the two stay behaviourally identical. A read that fails its
/// request is the error (#1046).
fn resolve_column(
    volume: &PolarVolume,
    file_id: &str,
    pix: Pixels,
    envelope: (f64, f64),
    quantity: &str,
    slant_range_m: f64,
    elangle_deg: f64,
) -> Result<ColumnTarget, DataServerError> {
    let Some(sweep) = nearest_sweep(volume, elangle_deg) else {
        return Ok(ColumnTarget::Masked);
    };
    if sweep.nrays == 0 || sweep.nbins == 0 {
        return Ok(ColumnTarget::Masked);
    }
    let (min_el, max_el) = envelope;
    if !elangle_deg.is_finite()
        || elangle_deg < min_el - SWEEP_ENVELOPE_TOL_DEG
        || elangle_deg > max_el + SWEEP_ENVELOPE_TOL_DEG
    {
        return Ok(ColumnTarget::Masked);
    }
    if !sweep.rscale.is_finite() || sweep.rscale <= 0.0 {
        return Ok(ColumnTarget::Masked);
    }
    let Some(moment) = sweep.moments.iter().find(|m| m.quantity == *quantity) else {
        return Ok(ColumnTarget::Masked);
    };
    let bin = ((slant_range_m - sweep.rstart) / sweep.rscale).floor() as i64;
    if bin < 0 || bin >= sweep.nbins as i64 {
        return Ok(ColumnTarget::Masked);
    }
    // Prefetched by `volume_moments` like the point cloud's: never a fetch,
    // and an absent moment is unusable data. Without that batch a deadline
    // or storage failure fails the grid, never an empty one (#1046).
    let Some(pixels) = pix.moment(file_id, volume, moment, sweep.nrays, sweep.nbins)? else {
        return Ok(ColumnTarget::Masked);
    };
    Ok(ColumnTarget::Gate {
        pixels,
        nrays: sweep.nrays,
        bin: bin as usize,
        gain: moment.gain,
        offset: moment.offset,
        nodata: moment.nodata,
        undetect: moment.undetect,
    })
}

fn voxel_grid_from_volume(
    volume: &PolarVolume,
    file_id: &str,
    pix: Pixels,
    quantity: &str,
    dims: Option<[usize; 3]>,
) -> Result<(VoxelGrid, usize), DataServerError> {
    let dims = dims.unwrap_or(DEFAULT_VOXEL_DIMS);
    let [n_r, n_a, n_h] = dims;
    if n_r == 0 || n_a == 0 || n_h == 0 {
        return Err(DataServerError::InvalidParameter(
            "voxel grid dimensions must all be non-zero".into(),
        ));
    }
    let total = n_r
        .checked_mul(n_a)
        .and_then(|x| x.checked_mul(n_h))
        .filter(|&t| t <= MAX_VOXELS)
        .ok_or_else(|| {
            DataServerError::InvalidParameter(format!(
                "voxel grid {n_r}×{n_a}×{n_h} exceeds the {MAX_VOXELS}-cell cap"
            ))
        })?;

    let envelope = sweep_envelope(volume)
        .ok_or_else(|| DataServerError::Engine("PVOL has no finite sweeps".into()))?;

    // Radial extent = max ground-range across sweeps (slant ≈ ground at low
    // elevation; the cell→slant inversion handles the rest). Guard `rstart`
    // too (not just `rscale`): a NaN `rstart` would otherwise drop silently
    // from `f64::max` and could under-compute the extent.
    let radius_max = volume
        .sweeps
        .iter()
        .filter(|s| s.rscale.is_finite() && s.rscale > 0.0 && s.rstart.is_finite())
        .map(|s| s.rstart + s.nbins as f64 * s.rscale)
        .fold(0.0_f64, f64::max);
    if !(radius_max.is_finite() && radius_max > 0.0) {
        return Err(DataServerError::Engine(
            "PVOL has no valid range geometry".into(),
        ));
    }
    let ceiling = VOXEL_HEIGHT_CEILING_M;
    let site = &volume.site;

    // Resolve each `(radius, height)` column once — `n_r × n_h` resolutions
    // instead of `n_r × n_a × n_h` (the geometry, sweep choice, moment, bin,
    // and pixel-cache lookup are all azimuth-independent; see [`ColumnTarget`]).
    // At `med` (256×360×56) this is 14 k resolutions vs 5.2 M.
    let columns: Vec<ColumnTarget> = (0..n_r)
        .flat_map(|i_r| {
            let ground = (i_r as f64 + 0.5) * radius_max / n_r as f64;
            (0..n_h).map(move |i_h| (ground, i_h))
        })
        .map(|(ground, i_h)| {
            let height = (i_h as f64 + 0.5) * ceiling / n_h as f64;
            let (slant, el) = ground_height_to_slant(ground, height);
            resolve_column(volume, file_id, pix, envelope, quantity, slant, el)
        })
        .collect::<Result<_, _>>()?;

    let mut values = vec![f32::NAN; total];
    let mut valid = 0usize; // counted here to avoid a second O(N) pass
    for i_r in 0..n_r {
        for i_a in 0..n_a {
            let azimuth_deg = (i_a as f64 + 0.5) * 360.0 / n_a as f64;
            for i_h in 0..n_h {
                let ColumnTarget::Gate {
                    ref pixels,
                    nrays,
                    bin,
                    gain,
                    offset,
                    nodata,
                    undetect,
                } = columns[i_r * n_h + i_h]
                else {
                    // Genuinely unmeasured (cone of silence / beyond range /
                    // below the lowest beam) → leave `NaN`, so an isosurface
                    // doesn't fabricate a cap there.
                    continue;
                };
                let ray = (azimuth_deg / (360.0 / nrays as f64)).floor() as usize % nrays;
                match pixels.sample_class(ray, bin, gain, offset, nodata, Some(undetect)) {
                    PixelClass::Value(v) => {
                        // Only a finite echo is written + counted — a non-finite
                        // gain/offset in a malformed file can yield `Value(NaN)`;
                        // writing it would leave a stray `NaN` cell counted as
                        // neither echo (`valid`) nor clear-air floor.
                        let fv = v as f32;
                        if fv.is_finite() {
                            // One source of truth for the axis order (in flux #351).
                            values[VoxelGrid::index_of(dims, i_r, i_a, i_h)] = fv;
                            valid += 1;
                        }
                    }
                    // Clear air (radar looked, saw nothing): a finite "no echo"
                    // floor so an isosurface seals against it into closed blobs.
                    // NOT counted as `valid` — it is the absence of echo, so a
                    // clear-air-only volume still yields an empty grid (→ 404).
                    PixelClass::Undetect => {
                        values[VoxelGrid::index_of(dims, i_r, i_a, i_h)] = NO_ECHO_FLOOR;
                    }
                    PixelClass::Masked => {}
                }
            }
        }
    }

    let grid = VoxelGrid {
        origin_lon: site.lon,
        origin_lat: site.lat,
        origin_height: site.height,
        dims,
        radius_range: [0.0, radius_max],
        angle_range: [0.0, std::f64::consts::TAU],
        height_range: [0.0, ceiling],
        values,
        quantity: quantity.to_string(),
        unit: quantities::quantity_unit(quantity).to_string(),
    };
    Ok((grid, valid))
}

impl PolarVolumeSiteView {
    /// Resolve the quantity (validate a named one ⇒ `InvalidParameter`/400;
    /// `None` ⇒ the advertised default) and select the volume nearest `time`
    /// (latest if `None`), with the antenna-finite guard. Shared by
    /// `read_point_cloud` and `read_voxel_grid`.
    ///
    /// `reference_time` is deliberately not a parameter: ODIM PVOL has no
    /// model-run machinery (radar volumes aren't forecasts), so both callers
    /// accept-and-ignore it — see the `ds_core::instances` engine contract.
    pub(crate) fn select_entry_and_quantity<'c>(
        &self,
        catalog: &'c Catalog,
        quantity: Option<&str>,
        time: Option<DateTime<Utc>>,
    ) -> Result<(&'c VolumeEntry, String), DataServerError> {
        let meta = catalog.by_site_meta.get(&self.nod);
        let quantity = match quantity {
            Some(q) => {
                if !meta.is_some_and(|m| m.quantities.iter().any(|x| x == q)) {
                    return Err(DataServerError::InvalidParameter(format!(
                        "[{}] unknown quantity `{q}` for radar site `{}`",
                        self.collection_id, self.nod
                    )));
                }
                q.to_string()
            }
            None => meta
                .map(|m| m.volume_info.default_quantity.clone())
                .filter(|q| !q.is_empty())
                .ok_or_else(|| {
                    DataServerError::InvalidParameter(format!(
                        "[{}] PVOL collection has no quantities to render",
                        self.collection_id
                    ))
                })?,
        };

        let site_volumes = catalog.by_site.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current volumes",
                self.collection_id, self.nod
            ))
        })?;
        // Shared selection rule — the same `select_volume_entry` used by
        // `get_raster_tile` and `resolve_time` (#507), so the CELLS overlay
        // and 3D Tiles products can't drift from the cache-key authority.
        let entry = select_volume_entry(site_volumes, time).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no volumes",
                self.collection_id, self.nod
            ))
        })?;

        // Non-finite antenna coordinates would poison the ECEF projection /
        // voxel origin; reject up front with antenna context.
        let antenna = &entry.volume.site;
        if !(antenna.lon.is_finite() && antenna.lat.is_finite() && antenna.height.is_finite()) {
            return Err(DataServerError::Engine(format!(
                "[{}] radar site `{}` has non-finite antenna coordinates \
                 (lon={}, lat={}, height={})",
                self.collection_id, self.nod, antenna.lon, antenna.lat, antenna.height
            )));
        }
        Ok((entry, quantity))
    }

    /// The [`VOXEL_GRID_CACHE`] fill for one `(volume, quantity, dims)` —
    /// the body of [`VolumeEngine::read_voxel_grid`], factored out so the
    /// storm-cell path (`cells.rs`) can drive it from **either** runtime
    /// context: `handle` is the async→sync bridge selector for a remote
    /// pixel fetch (`Some` on a `spawn_blocking` pool thread, where
    /// `block_in_place` panics; `None` on a multi-thread runtime worker, where
    /// `block_in_place` is the valid bridge — see [`Pixels::handle`]).
    ///
    /// Returns the shared grid plus its echo-cell count; the caller owns the
    /// "no echo ⇒ 404 or empty set" decision.
    pub(crate) fn voxel_grid_cached(
        &self,
        entry: &VolumeEntry,
        quantity: &str,
        dims: [usize; 3],
        handle: Option<&tokio::runtime::Handle>,
    ) -> Result<(Arc<VoxelGrid>, usize), DataServerError> {
        // One version of a volume file, which its cache id names (#294), and
        // `(quantity, dims)` fully determine the resample. The
        // 3D Tiles mesh products (isosurface, echo-top, voxels), the storm-
        // cell extractor, and repeated threshold/animation requests all share
        // one cached grid. The empty (`valid == 0`) result is cached too, so
        // the no-echo case is cheap.
        let key: VoxelGridKey = (
            Arc::from(
                pixel_cache_id(&self.source, &entry.id, entry.volume.version.as_ref()).as_ref(),
            ),
            Arc::from(quantity),
            dims,
        );
        // `get_or_insert_with_until` is the single-flight: quick_cache's
        // placeholder guard runs the closure for exactly one caller per key
        // and blocks concurrent callers until it finishes — so simultaneous
        // first-time requests for *different representations* of the same
        // grid (whose content-cache keys differ, hence separate gates there)
        // still share one polar resample (PR #378 review). Blocking the
        // calling thread is acceptable in both caller contexts (a
        // `spawn_blocking` pool thread, or a request worker that would have
        // done the resample itself), but not past the request's deadline
        // (#1399): a `CELLS` tile (3 s) can wait on a 3D Tiles request's
        // fill (30 s). It is `DeadlineExceeded` then, and the fill lands for
        // the requests after it. Past the deadline no fill starts.
        let result = VOXEL_GRID_CACHE.get_or_insert_with_until(
            &key,
            ds_core::deadline::current(),
            || {
                let pix = Pixels {
                    moments: None,
                    source: &self.source,
                    handle,
                };
                let moments = pix.volume_moments(&entry.volume, &entry.id, quantity)?;
                let pix = Pixels {
                    moments: Some(&moments),
                    ..pix
                };
                let (grid, valid) =
                    voxel_grid_from_volume(&entry.volume, &entry.id, pix, quantity, Some(dims))?;
                Ok::<_, DataServerError>((Arc::new(grid), valid))
            },
            || DataServerError::DeadlineExceeded,
        )?;
        Ok(result)
    }
}

/// [`voxel_grid_from_volume`] for a volume whose file's `bytes` are in hand:
/// the background `CELLS` warm-up (#1155). Every sweep of `quantity` is
/// decoded from them into memory of this call's own, never the pixel or
/// voxel-grid caches, so warming a network's windows evicts no pre-warmed
/// sweep (#992). A moment that does not decode is sampled as nodata, as a
/// request's batch read leaves it.
pub(crate) fn voxel_grid_from_bytes(
    source: &Source,
    file_id: &str,
    volume: &PolarVolume,
    quantity: &str,
    dims: [usize; 3],
    bytes: &Bytes,
) -> Result<(VoxelGrid, usize), DataServerError> {
    let requests = volume.sweeps.iter().flat_map(|sweep| {
        sweep
            .moments
            .iter()
            .filter(|m| m.quantity == quantity)
            .map(move |m| (m.dataset_path.as_str(), sweep.nrays, sweep.nbins))
    });
    let moments: MomentPixels = crate::pvol::read_moments_pixels(bytes, requests)
        .map_err(|e| DataServerError::Engine(format!("open volume `{file_id}`: {e}")))?
        .into_iter()
        .map(|(path, pixels)| (path, Arc::new(pixels)))
        .collect();
    let pix = Pixels {
        moments: Some(&moments),
        source,
        handle: None,
    };
    voxel_grid_from_volume(volume, file_id, pix, quantity, Some(dims))
}

impl VolumeEngine for PolarVolumeSiteView {
    fn read_point_cloud(
        &self,
        quantity: Option<&str>,
        time: Option<DateTime<Utc>>,
        min_value: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<VolumePointCloud, DataServerError> {
        let catalog = self.catalog.load();
        let (entry, quantity) = self.select_entry_and_quantity(&catalog, quantity, time)?;

        let handle = spawn_blocking_pixel_handle();
        let pix = Pixels {
            moments: None,
            source: &self.source,
            handle: handle.as_ref(),
        };
        let moments = pix.volume_moments(&entry.volume, &entry.id, &quantity)?;
        let pix = Pixels {
            moments: Some(&moments),
            ..pix
        };
        let cloud = volume_point_cloud(&entry.volume, &entry.id, pix, &quantity, min_value)?;

        // No echoes (every cell nodata, or below `min_value`) ⇒ 404, matching
        // the other engines' "no data in window" convention, so the API layer
        // never has to encode an empty tileset.
        if cloud.points.is_empty() {
            return Err(DataServerError::LocationNotFound(format!(
                "[{}] no `{}` echoes in the selected volume of site `{}`",
                self.collection_id, quantity, self.nod
            )));
        }
        Ok(cloud)
    }

    fn read_voxel_grid(
        &self,
        quantity: Option<&str>,
        time: Option<DateTime<Utc>>,
        dims: Option<[usize; 3]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<Arc<VoxelGrid>, DataServerError> {
        let catalog = self.catalog.load();
        let (entry, quantity) = self.select_entry_and_quantity(&catalog, quantity, time)?;
        // Resolve the default *before* the cache key so `None` and an explicit
        // default-dims request share one entry.
        let dims = dims.unwrap_or(DEFAULT_VOXEL_DIMS);

        // Every `read_voxel_grid` caller is on a `spawn_blocking` pool by
        // contract, so the remote pixel fetch bridges via the runtime handle.
        let handle = spawn_blocking_pixel_handle();
        let (grid, valid) = self.voxel_grid_cached(entry, &quantity, dims, handle.as_ref())?;

        // No sampled cell (every cell outside the beam fan / nodata) ⇒ 404,
        // matching the other engines' "no data in window" convention.
        if valid == 0 {
            return Err(DataServerError::LocationNotFound(format!(
                "[{}] no `{}` echoes in the selected volume of site `{}`",
                self.collection_id, quantity, self.nod
            )));
        }
        Ok(grid)
    }

    /// The volume both reads select (`select_entry_and_quantity`), through
    /// the SAME `select_volume_entry` as `MapEngine::resolve_time`: the
    /// nearest volume, the latest for `None`. For a kept site, `time` itself,
    /// as the trait asks: its reads fail, where its map is drawn empty under
    /// `None` (#1516). The 3D Tiles content cache keys on it.
    fn resolve_volume_time(
        &self,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.drawn_time(time).or(time)
    }

    fn volume_info(&self) -> Arc<VolumeInfo> {
        // O(1): clone the pre-built snapshot's `Arc`, not its `Vec`s (#211).
        // An unknown NOD (site dropped from the catalog since registration —
        // a reload race) degrades to empty metadata, matching how the query
        // methods report no data; no per-request log to avoid spam.
        self.catalog
            .load()
            .by_site_meta
            .get(&self.nod)
            .map(|m| Arc::clone(&m.volume_info))
            .unwrap_or_default()
    }

    fn read_cells(&self, query: &CellQuery) -> Result<CellProduct, DataServerError> {
        // Same runtime contract as `read_voxel_grid` (spawn_blocking callers);
        // engine-internal callers on a request worker (the Features path,
        // #367 follow-up) call `cell_product` with `handle: None` directly.
        let handle = spawn_blocking_pixel_handle();
        self.cell_product(query, handle.as_ref())
    }
}

impl EdrEngine for PolarVolumeSiteView {
    /// Exactly one EDR location — this radar site — `id` is the NOD code
    /// and the point geometry is the antenna position. A 404 (not an empty
    /// list) when the site has dropped from `by_site_meta`, so the locations
    /// list and `query_location` agree on the same data condition.
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        let catalog = self.catalog.load();
        let m = catalog
            .by_site_meta
            .get(&self.nod)
            .ok_or_else(|| DataServerError::LocationNotFound(self.nod.clone()))?;
        Ok(Arc::clone(&m.location))
    }

    /// `/locations?datetime=` (#932): the site when one of its volumes falls
    /// inside one of the intervals. The network's Features `datetime` rule
    /// (`any_time_in_interval`, #285/#682) over the same volume times that
    /// span the collection's temporal extent, and the volumes
    /// `query_location` would answer with: a window between two volumes
    /// matches nothing, as `/locations/{nod}` would answer 404 there.
    fn location_time_filter<'a>(
        &'a self,
        intervals: &'a [DatetimeInterval],
    ) -> Option<ds_core::edr_engine::LocationFilter<'a>> {
        let catalog = self.catalog.load();
        let has_volume = catalog.by_site_meta.get(&self.nod).is_some_and(|m| {
            intervals
                .iter()
                .any(|interval| any_time_in_interval(&m.times, interval))
        });
        Some(Box::new(move |location| {
            has_volume && location.id == self.nod
        }))
    }

    /// Query this radar site by NOD code. The only valid `location_id` is
    /// the view's own `nod`; any other is `LocationNotFound`.
    fn query_location(
        &self,
        location_id: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        if location_id != self.nod {
            return Err(DataServerError::LocationNotFound(location_id.to_string()));
        }
        let catalog = self.catalog.load();
        // Gate on `by_site_meta`, exactly as `get_locations` does: a site
        // whose latest volume has no usable moment data is dropped from
        // `by_site_meta` (but not `by_site`), so without this guard
        // `query_location` would fall through to `resolve_quantities` and
        // return a 400 for a location that `get_locations` reports as
        // absent. Both must agree on a clean 404.
        let meta = catalog
            .by_site_meta
            .get(&self.nod)
            .ok_or_else(|| DataServerError::LocationNotFound(self.nod.clone()))?;
        let volumes = catalog
            .by_site
            .get(&self.nod)
            .ok_or_else(|| DataServerError::LocationNotFound(self.nod.clone()))?;
        let site = &volumes
            .last()
            .ok_or_else(|| DataServerError::LocationNotFound(self.nod.clone()))?
            .volume
            .site;
        let canonical = meta.vertical.as_ref().map(|v| v.levels.as_slice());
        // EDR `query_location` runs on the executor's dedicated multi-thread
        // runtime worker (not its blocking pool), so any S3 pixel
        // fetch must use `block_in_place` (the plain `DataStore::get`) — pass
        // `None`. `handle.block_on` would panic in this async context.
        let pix = Pixels {
            moments: None,
            source: &self.source,
            handle: None,
        };
        site_point_query(
            volumes, pix, site.lon, site.lat, datetime, parameters, z, canonical,
        )
    }

    fn get_parameters(&self) -> Vec<String> {
        self.catalog
            .load()
            .by_site_meta
            .get(&self.nod)
            .map(|m| m.quantities.clone())
            .unwrap_or_default()
    }

    /// The same label and unit the query results carry, so the collection's
    /// `parameter_names` is not left with the bare code and no unit (#273):
    /// the site's snapshot, built with the catalog (#1500).
    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        // A site that has dropped out of the catalog while its collection is
        // still registered shares one empty map, never a new one per call
        // (#1500 E18).
        static NONE: std::sync::LazyLock<Arc<ParameterDescriptions>> =
            std::sync::LazyLock::new(Arc::default);
        self.catalog
            .load()
            .by_site_meta
            .get(&self.nod)
            .map_or_else(|| Arc::clone(&NONE), |m| Arc::clone(&m.descriptions))
    }

    fn get_vertical_extent(&self) -> Option<VerticalDimension> {
        self.catalog
            .load()
            .by_site_meta
            .get(&self.nod)
            .and_then(|m| m.vertical.clone())
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let catalog = self.catalog.load();
        let m = catalog.by_site_meta.get(&self.nod)?;
        Some((*m.times.first()?, *m.times.last()?))
    }

    /// Advertise the exact volume timestamps — same rationale as the
    /// network engine and the COMP engine.
    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        let catalog = self.catalog.load();
        let times = catalog
            .by_site_meta
            .get(&self.nod)
            .map(|m| m.times.clone())
            .unwrap_or_default();
        (!times.is_empty()).then_some(times)
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.catalog
            .load()
            .by_site_meta
            .get(&self.nod)
            .and_then(|m| m.spatial_extent)
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec![
            "locations".to_string(),
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
            "trajectory".to_string(),
        ]
    }

    /// Position query — same `z`-driven shape as [`query_location`](Self::query_location),
    /// but always against this one site (no nearest-radar pick).
    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let (lat, lon) = parse_point_coords(coords)?;
        let catalog = self.catalog.load();
        let meta = catalog.by_site_meta.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current metadata",
                self.collection_id, self.nod
            ))
        })?;
        // Reject a point clearly outside the radar's coverage circle with a
        // 404 rather than returning HTTP 200 all-null values — which is
        // indistinguishable from "in range, clear sky". The per-site
        // collection's advertised spatial extent *is* this coverage circle
        // (the max range across all sweeps), so a point beyond it is outside
        // the collection's domain. A point inside coverage with no echo
        // still correctly returns 200 nulls. **Fail closed**: a site with no
        // usable range geometry (`coverage_radius_m == None`, every sweep
        // has a malformed `rscale`) can only ever produce all-null samples,
        // so a position query there is a 404, not a misleading 200.
        meta.require_covered(&[(lon, lat)], "position")?;
        let volumes = catalog.by_site.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current volumes",
                self.collection_id, self.nod
            ))
        })?;
        let canonical = meta.vertical.as_ref().map(|v| v.levels.as_slice());
        // Dedicated EDR worker path — `None` selects the
        // `block_in_place` fetch; see `query_location`.
        let pix = Pixels {
            moments: None,
            source: &self.source,
            handle: None,
        };
        site_point_query(volumes, pix, lon, lat, datetime, parameters, z, canonical)
    }

    /// Area query — a `CoverageCollection` of this site's coverages, but
    /// only when the antenna falls inside the requested polygon (a per-site
    /// collection holds exactly one radar). Sampled at the antenna itself,
    /// matching the network engine's in-polygon-site semantics.
    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let polygon = parse_area_coords(coords)?;
        let catalog = self.catalog.load();
        let meta = catalog.by_site_meta.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current volumes",
                self.collection_id, self.nod
            ))
        })?;
        if !polygon.contains(meta.lon, meta.lat) {
            return Err(DataServerError::LocationNotFound(
                "the radar site is not within the requested area".into(),
            ));
        }
        let volumes = catalog.by_site.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current volumes",
                self.collection_id, self.nod
            ))
        })?;
        let canonical = meta.vertical.as_ref().map(|v| v.levels.as_slice());
        let levels = resolve_levels(canonical, z)?;
        // Dedicated EDR worker path — `None` selects the
        // `block_in_place` fetch; see `query_location`.
        let pix = Pixels {
            moments: None,
            source: &self.source,
            handle: None,
        };
        let covs = site_coverages(
            volumes,
            pix,
            meta.lon,
            meta.lat,
            datetime,
            parameters,
            levels.as_deref(),
        )?;
        // An `area` query ALWAYS returns a `CoverageCollection` per OGC EDR —
        // unlike position/location it does NOT collapse a single-`z` result
        // to a bare `Coverage`. An all-empty result is `LocationNotFound`
        // (404), not an empty collection served as HTTP 200. Empty here
        // means the antenna point was never *measured* at any requested
        // level (clear air is a measurement and survives as nulls).
        if covs.is_empty() {
            return Err(DataServerError::LocationNotFound(NOT_MEASURED.into()));
        }
        Ok(CoverageResponse::Collection(covs))
    }

    /// A radar volume answers a trajectory with the vertical cross-section
    /// under a 2-D path (a `Section`), not the along-path sampling of the
    /// gridded engines.
    fn trajectory_shape(&self) -> TrajectoryShape {
        TrajectoryShape::CrossSection
    }

    /// Trajectory cross-section along a WKT `LINESTRING`, always against
    /// this one site (no nearest-radar pick). Same `Section` output shape
    /// as the network engine's [`query_trajectory`](PolarVolumeEngine).
    fn query_trajectory(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let path = resample_section_path(coords)?;
        let catalog = self.catalog.load();
        // Gate on `by_site_meta` first, like `query_location`/`query_position`/
        // `query_area`: a site absent from `by_site_meta` (sweeps with no
        // moment datasets) is a 404, not a 400 fall-through via
        // `resolve_quantities`.
        let meta = catalog.by_site_meta.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current volumes",
                self.collection_id, self.nod
            ))
        })?;
        // A path that never enters the coverage circle has no data under it
        // (#809); one partly inside is a section, null outside.
        meta.require_covered(&path, "trajectory")?;
        let volumes = catalog.by_site.get(&self.nod).ok_or_else(|| {
            DataServerError::LocationNotFound(format!(
                "[{}] radar site `{}` has no current volumes",
                self.collection_id, self.nod
            ))
        })?;
        // Runs outside the runtime's workers: on api-edr's `spawn_blocking`
        // thread, or for a `datetime` list's instants on a query-runtime
        // worker inside `block_in_place` (#1522). Both may `handle.block_on`,
        // so drive any S3 pixel fetch on the runtime handle.
        let handle = spawn_blocking_pixel_handle();
        let pix = Pixels {
            moments: None,
            source: &self.source,
            handle: handle.as_ref(),
        };
        let canonical = meta.vertical.as_ref().map(|v| v.levels.as_slice());
        site_trajectory(volumes, pix, &path, datetime, parameters, z, canonical)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pvol::RadarSite;
    use crate::reader::RawPixels;
    use ndarray::Array2;

    /// `round_elevation` collapses a slightly-negative grazing angle to a
    /// canonical `+0.0` — otherwise `-0.0` and `+0.0` would survive dedup and
    /// the z axis would carry both as separate "0" levels.
    #[test]
    fn round_elevation_normalises_negative_zero() {
        let r = round_elevation(-0.04);
        assert_eq!(r, 0.0);
        assert!(
            r.is_sign_positive(),
            "expected +0.0 after normalisation, got {r}"
        );
        // NaN propagates (caller is responsible for filtering with retain).
        assert!(round_elevation(f64::NAN).is_nan());
    }

    /// A pixel due north of the site has bearing ≈ 0°.
    #[test]
    fn bearing_due_north_is_zero() {
        let (_d, az) = ground_distance_bearing(25.0, 60.0, 25.0, 60.5);
        // `rem_euclid(360)` keeps `az` in [0, 360), so due-north is a
        // small positive angle — assert that directly.
        assert!(az < 0.01, "due-north bearing ≈ 0°, got {az}");
    }

    /// A pixel ~10 km due east of the site has bearing ≈ 90° and
    /// distance ≈ 10 km. 10 km east at 60°N is ~0.1796° of longitude
    /// (10000 / (EARTH_RADIUS·cos60°·π/180)).
    #[test]
    fn bearing_due_east_ten_km() {
        let lat = 60.0_f64;
        let dlon =
            10_000.0 / (EARTH_RADIUS_M * lat.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        let (d, az) = ground_distance_bearing(25.0, lat, 25.0 + dlon, lat);
        assert!((d - 10_000.0).abs() < 5.0, "distance ≈ 10 km, got {d}");
        assert!((az - 90.0).abs() < 0.2, "due-east bearing ≈ 90°, got {az}");
    }

    /// Distance is symmetric and zero at the site itself.
    #[test]
    fn distance_zero_at_site() {
        let (d, _az) = ground_distance_bearing(25.0, 60.0, 25.0, 60.0);
        assert!(d < 1e-6, "distance at site ≈ 0, got {d}");
    }

    /// `destination_point` plus `ground_distance_bearing` are inverses
    /// up to spherical-trig round-off — moving 50 km along bearing 45°
    /// from a starting point gives back distance 50 km and bearing 45°.
    #[test]
    fn destination_point_roundtrips_via_distance_bearing() {
        let (lon0, lat0) = (25.0, 60.0);
        let (lon1, lat1) = destination_point(lon0, lat0, 50_000.0, 45.0);
        let (d, az) = ground_distance_bearing(lon0, lat0, lon1, lat1);
        assert!((d - 50_000.0).abs() < 1.0, "round-trip distance, got {d}");
        assert!((az - 45.0).abs() < 1e-3, "round-trip bearing, got {az}");
    }

    /// Crossing the antimeridian eastbound keeps the longitude in
    /// (−180, 180]: starting at 179.9° and travelling east must wrap to a
    /// small negative longitude, not 180.x°, so the value is valid in a
    /// CoverageJSON node.
    #[test]
    fn destination_point_normalises_longitude_across_antimeridian() {
        let (lon, _lat) = destination_point(179.9, 0.0, 50_000.0, 90.0);
        assert!(
            (-180.0..=180.0).contains(&lon),
            "lon must be normalised into (−180, 180], got {lon}"
        );
        assert!(
            lon < 0.0,
            "eastbound past 180° wraps to negative, got {lon}"
        );
    }

    /// 4/3-Earth forward + inverse are mutual inverses to sub-metre /
    /// sub-mdeg residuals over the radar-relevant envelope
    /// (≤ 250 km range, 0°–30° elevation, up to 20 km height). This is
    /// the round-trip check; the next test pins absolute values against
    /// a Doviak reference.
    #[test]
    fn four_thirds_earth_roundtrips() {
        for &r in &[1_000.0_f64, 50_000.0, 100_000.0, 200_000.0, 250_000.0] {
            for &el in &[0.5_f64, 1.5, 5.0, 15.0, 30.0] {
                let (s, h) = slant_to_ground_height(r, el);
                let (r2, el2) = ground_height_to_slant(s, h);
                assert!(
                    (r - r2).abs() < 0.5,
                    "slant round-trip residual @ r={r} el={el}: r2={r2}"
                );
                assert!(
                    (el - el2).abs() < 1e-6,
                    "elangle round-trip residual @ r={r} el={el}: el2={el2}"
                );
            }
        }
    }

    /// Absolute pins (not round-trip) against the 4/3-Earth model: at
    /// elevation 0° the beam grazes the surface, so a 100 km slant
    /// range gives ground distance ≈ 99.95 km and height ≈ 587 m
    /// (R'/(2R'+r) curvature drop). At elevation 90° the beam goes
    /// straight up: ground distance ≈ 0, height ≈ r. Both follow from
    /// the formula given in `slant_to_ground_height`.
    #[test]
    fn four_thirds_earth_absolute_reference() {
        // Zero elevation, 100 km range: height = √(r² + R'²) − R'
        //                              = √(1e10 + R'²) − R' ≈ 587 m
        let (s, h) = slant_to_ground_height(100_000.0, 0.0);
        let expected_h =
            (100_000.0_f64.powi(2) + FOUR_THIRDS_EARTH_M.powi(2)).sqrt() - FOUR_THIRDS_EARTH_M;
        assert!(
            (h - expected_h).abs() < 0.01,
            "el=0 r=100km: h={h}, expected {expected_h}"
        );
        // Ground distance for el=0 ≈ R' · atan(r/R') ≈ r at radar range.
        // The drop from r is the curvature correction (~50 m at 100 km).
        assert!((s - 99_950.0).abs() < 60.0, "el=0 r=100km: s={s}");

        // 90° elevation: everything points straight up.
        let (s, h) = slant_to_ground_height(50_000.0, 90.0);
        assert!(s.abs() < 1e-3, "el=90 r=50km: s={s} should be ~0");
        assert!(
            (h - 50_000.0).abs() < 1.0,
            "el=90 r=50km: h={h} should be ~50000"
        );

        // 1° elevation, 50 km range. Under 4/3-Earth, h ≈ 1020 m
        // (≈ r·sin(el) ≈ 873 m plus the ~147 m curvature drop). The
        // ground distance is r·cos(el) less ~10 m of curvature
        // correction — `s ≈ 49982.6 m` — looser tolerance than the
        // straight-line approximation would suggest.
        let (s, h) = slant_to_ground_height(50_000.0, 1.0);
        assert!(
            (s - 49_983.0).abs() < 5.0,
            "el=1 r=50km: s={s} should be ~49983"
        );
        assert!(
            (h - 1_020.0).abs() < 10.0,
            "el=1 r=50km: h={h} should be ~1020"
        );
    }

    /// `beam_height_at_ground` (#514, the cross-section coverage floor):
    /// zero at the antenna, strictly rising with ground distance, exactly
    /// the `ground/cos(el)` one-step over `slant_to_ground_height`, and
    /// matching the 0.3°-lowest-beam reference table from the issue
    /// (~0.4 km @ 50 km, ~1.1 km @ 100 km, ~5.0 km @ 250 km).
    #[test]
    fn ground_distance_agrees_with_ds_core_haversine() {
        // #642 review: two haversines, one hot-loop with hoisted trig, one
        // general. Pin them equal so a stability tweak to either cannot
        // drift the other (the Critical Rule 4 lesson, one formula at a time).
        for (lon0, lat0, lon1, lat1) in [
            (24.5, 60.56, 24.94, 60.17),
            (25.0, 60.0, 25.0, 61.0),
            (24.5, 60.56, 24.5, 60.56),
            (-179.9, 70.0, 179.9, 69.9),
        ] {
            let (d, _) = ground_distance_bearing(lon0, lat0, lon1, lat1);
            let g = ds_core::geo::great_circle_distance_m(lon0, lat0, lon1, lat1);
            assert!(
                (d - g).abs() < 1.0,
                "{d} vs {g} for ({lon0},{lat0})→({lon1},{lat1})"
            );
        }
    }

    #[test]
    fn beam_height_at_ground_matches_reference_and_rises() {
        assert_eq!(beam_height_at_ground(0.3, 0.0), 0.0);

        // Strictly monotonic in range.
        let mut prev = 0.0;
        for d in [10, 50, 100, 150, 200, 250] {
            let h = beam_height_at_ground(0.3, d as f64 * 1000.0);
            assert!(h > prev, "floor must rise with range: {h} at {d} km");
            prev = h;
        }

        // Absolute pins (4/3-Earth, el = 0.3°).
        let h50 = beam_height_at_ground(0.3, 50_000.0);
        let h100 = beam_height_at_ground(0.3, 100_000.0);
        let h250 = beam_height_at_ground(0.3, 250_000.0);
        assert!((h50 - 409.0).abs() < 10.0, "50 km: {h50} ≈ 409 m");
        assert!((h100 - 1_112.0).abs() < 10.0, "100 km: {h100} ≈ 1112 m");
        assert!((h250 - 4_986.0).abs() < 20.0, "250 km: {h250} ≈ 4986 m");

        // Consistency by construction with `slant_to_ground_height`.
        let el = 0.3_f64;
        let r = 100_000.0 / el.to_radians().cos();
        let (_, h_ref) = slant_to_ground_height(r, el);
        assert_eq!(h100, h_ref);

        // A negative lowest tilt (terrain-elevated site) must NOT be
        // clamped to 0° — the floor dips below antenna level near the
        // radar (≈ −115 m at 50 km for −0.3°) before effective-Earth
        // curvature lifts it (≈ +65 m at 100 km), staying strictly below
        // the 0.3° floor throughout. Clamping drew the floor above cells
        // the sampler actually observed (claude-review on PR #581).
        let hn50 = beam_height_at_ground(-0.3, 50_000.0);
        let hn100 = beam_height_at_ground(-0.3, 100_000.0);
        assert!((hn50 - -114.6).abs() < 5.0, "-0.3° @ 50 km: {hn50}");
        assert!((hn100 - 65.0).abs() < 5.0, "-0.3° @ 100 km: {hn100}");
        assert!(hn50 < h50 && hn100 < h100, "lower tilt ⇒ lower floor");
    }

    /// `sample_polar_slant` returns `None` for malformed sweep geometry
    /// (`rscale` zero, negative, or non-finite) rather than fabricating
    /// a bin-0 sample. ODIM_H5 guarantees `rscale > 0`, but a corrupted
    /// file would otherwise produce a `NaN as i64 == 0` cast and report
    /// the first bin's value at every requested range.
    #[test]
    fn sample_polar_slant_rejects_malformed_rscale() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let mut vol = synthetic_volume(site_lon, site_lat);
        seed_synthetic(TEST_FILE);
        let env = sweep_envelope(&vol).expect("synthetic volume has finite sweep");
        let azimuth = 90.0;
        let elangle = 0.5;
        let range_m = 10_000.0;

        // Baseline: well-formed sweep returns a finite sample.
        let v = sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            elangle,
        )
        .unwrap();
        assert!(v.is_some(), "well-formed sweep must sample");

        for bad in [0.0_f64, -1_000.0, f64::NAN, f64::INFINITY] {
            vol.sweeps[0].rscale = bad;
            assert!(
                sample_polar_slant(
                    &vol,
                    TEST_FILE,
                    test_pixels(),
                    env,
                    None,
                    "DBZH",
                    range_m,
                    azimuth,
                    elangle
                )
                .unwrap()
                .is_none(),
                "rscale={bad} must yield None, not fabricated data"
            );
        }
    }

    /// `sample_polar_slant` returns `None` for elevation targets outside
    /// the sweep envelope (above the highest beam or well below the
    /// lowest). This guards against the silent surface-row substitution
    /// the 4/3-Earth inversion otherwise causes: at h=0 far from the
    /// radar, the inverted target el goes slightly negative; without
    /// this guard `nearest_sweep` still picks the lowest sweep and
    /// fabricates "ground" reflectivity from a beam aimed well above.
    /// Found by claude-review on PR #275.
    #[test]
    fn sample_polar_slant_rejects_out_of_envelope_elevation() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let vol = synthetic_volume(site_lon, site_lat);
        seed_synthetic(TEST_FILE);
        let env = sweep_envelope(&vol).unwrap();
        // Synthetic fixture has one sweep at 0.5°. Tolerance is 1°, so
        // targets in [-0.5°, 1.5°] are accepted; everything outside ⇒ None.
        let azimuth = 90.0;
        let range_m = 10_000.0;

        // Inside the window — sampled.
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            0.5
        )
        .unwrap()
        .is_some());
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            1.4
        )
        .unwrap()
        .is_some());
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            -0.4
        )
        .unwrap()
        .is_some());

        // Just outside the window — None.
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            1.6
        )
        .unwrap()
        .is_none());
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            -0.6
        )
        .unwrap()
        .is_none());

        // Far outside — None (the 90° overhead case that bit the
        // h=large cells at the radar location).
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            90.0
        )
        .unwrap()
        .is_none());

        // Non-finite el — None.
        assert!(sample_polar_slant(
            &vol,
            TEST_FILE,
            test_pixels(),
            env,
            None,
            "DBZH",
            range_m,
            azimuth,
            f64::NAN
        )
        .unwrap()
        .is_none());
    }

    /// `angle_window` selects the requested elevation-angle span, clamped
    /// to the volume's actual sweep range; `None` selects the full span;
    /// a request entirely above the top sweep is a 400, not silent nodata.
    #[test]
    fn angle_window_selects_and_clamps() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let mut vol = synthetic_volume(site_lon, site_lat);
        // Give it a fan of sweeps 0.5°..15°.
        let base = vol.sweeps[0].clone();
        vol.sweeps = [0.5, 1.5, 5.0, 9.0, 15.0]
            .iter()
            .map(|&el| {
                let mut s = base.clone();
                s.elangle = el;
                s
            })
            .collect();

        // No z → full sweep span.
        assert_eq!(angle_window(None, &vol).unwrap(), (0.5, 15.0));
        // A sub-range → exactly that window.
        assert_eq!(
            angle_window(Some(&[1.5, 5.0, 9.0]), &vol).unwrap(),
            (1.5, 9.0)
        );
        // A request straddling the top sweep clamps to the surveyed range.
        assert_eq!(angle_window(Some(&[5.0, 45.0]), &vol).unwrap(), (5.0, 15.0));
        // A discrete list entirely above the top sweep would invert the
        // clamp to (40, 15) → would silently produce an all-nodata
        // Section. It must be a clear `InvalidParameter` instead.
        match angle_window(Some(&[40.0, 50.0]), &vol) {
            Err(DataServerError::InvalidParameter(_)) => {}
            other => panic!("expected InvalidParameter for out-of-range z, got {other:?}"),
        }
    }

    /// EDR 1.2 `/req/edr/z-response` B: a requested elevation angle keeps
    /// a sweep only within `SWEEP_MATCH_TOLERANCE_DEG` of it, never the
    /// nearest sweep at any distance; a `z` keeping none is a 400.
    #[test]
    fn resolve_levels_keeps_only_sweeps_within_tolerance() {
        let canonical = [0.3, 0.4, 0.7, 1.5, 2.0, 3.0, 4.0, 5.0, 9.0];
        let resolve = |z: &[f64]| resolve_levels(Some(&canonical), Some(z));
        for (z, kept) in [
            (&[0.3][..], &[0.3][..]),
            (&[0.30001], &[0.3]),
            // A list keeps its matching angles only.
            (&[0.3, 50.0], &[0.3]),
            // Both ends of the band are inclusive; one sweep is kept once.
            (&[8.95, 9.05], &[9.0]),
            // In the sweeps' order, lowest first, as the profile without
            // `z` reads, whatever the list's order (#1434).
            (&[1.55, 0.4], &[0.4, 1.5]),
            (&[5.0, 0.3, 4.0, 0.30001, 0.7], &[0.3, 0.7, 4.0, 5.0]),
        ] {
            assert_eq!(resolve(z).unwrap().as_deref(), Some(kept), "{z:?}");
        }
        // Above, below and between the sweeps: no sweep's angle intersects.
        for z in [&[50.0][..], &[-3.0], &[6.9], &[9.1], &[50.0, -3.0]] {
            match resolve(z) {
                Err(DataServerError::InvalidParameter(m)) => {
                    assert!(m.contains("selects none"), "{m}")
                }
                other => panic!("{z:?}: expected InvalidParameter, got {other:?}"),
            }
        }
        // No `z` is every sweep: a profile.
        assert_eq!(resolve_levels(Some(&canonical), None).unwrap(), None);
    }

    /// The per-site position, location and area queries apply the
    /// tolerance: `z=50` or `z=-3` on a 0.5° volume is a 400 (it used to
    /// return the 0.5° sweep), and a list keeps its matching angle only.
    #[test]
    fn site_view_z_outside_every_sweep_is_400() {
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "v")],
        );
        let view = site_view_for(by_site, "fivih");
        let dbzh = ["DBZH".to_string()];
        let point = "POINT(25.0 60.1)";
        for z in [&[50.0][..], &[-3.0]] {
            for result in [
                EdrEngine::query_position(&view, point, None, Some(&dbzh), Some(z), None),
                EdrEngine::query_location(&view, "fivih", None, Some(&dbzh), Some(z), None),
                EdrEngine::query_area(
                    &view,
                    "24.0,59.0,26.0,61.0",
                    None,
                    Some(&dbzh),
                    Some(z),
                    None,
                ),
            ] {
                assert!(
                    matches!(result, Err(DataServerError::InvalidParameter(_))),
                    "{z:?}: {result:?}"
                );
            }
        }
        let response =
            EdrEngine::query_position(&view, point, None, Some(&dbzh), Some(&[0.5, 50.0]), None)
                .unwrap();
        let CoverageResponse::Single(cov) = response else {
            panic!("one matching angle is a single PointSeries, got {response:?}");
        };
        let DomainDescription::PointSeries { z: Some(z), .. } = &cov.domain else {
            panic!("expected a PointSeries, got {:?}", cov.domain);
        };
        assert_eq!(z.values, vec![0.5]);
    }

    /// EDR 1.2 `/req/edr/z-response` B on the cross-section trajectory: a
    /// `z` selects sweeps within `SWEEP_MATCH_TOLERANCE_DEG` as position
    /// does (one between sweeps is the same 400), and the section shows
    /// only the selected sweeps' cells. It used to treat `z` as an angle
    /// band widened by ±1° and sample the nearest of *every* sweep, so
    /// `z=0.7` returned 0.3°/0.4°/1.5° data and `z=1.1` a 200.
    #[test]
    fn site_view_trajectory_z_keeps_only_matching_sweeps() {
        // Sweeps 0.3/0.4/0.7/1.5°, each a constant 3/4/7/15 so a cell
        // tells which sweep it came from.
        let base = synthetic_volume(25.0, 60.0);
        let id = unique_file_id();
        let mut vol = base.clone();
        vol.sweeps = [(0.3, 3u16), (0.4, 4), (0.7, 7), (1.5, 15)]
            .into_iter()
            .map(|(el, value)| {
                let mut sweep = base.sweeps[0].clone();
                sweep.elangle = el;
                let ds = format!("/dataset{value}/data1/data");
                sweep.moments[0].dataset_path = ds.clone();
                pixel_cache().insert(
                    &id,
                    &ds,
                    Arc::new(RawPixels::U16(Array2::from_elem(
                        (sweep.nrays, sweep.nbins),
                        value,
                    ))),
                );
                sweep
            })
            .collect();
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![VolumeEntry {
                id,
                volume: Arc::new(vol),
            }],
        );
        let view = site_view_for(by_site, "fivih");
        // Due north, 22–89 km: inside the 100 km range, low beams included.
        let line = "LINESTRING(25.0 60.2, 25.0 60.8)";
        let sources = |z: Option<&[f64]>| -> std::collections::BTreeSet<u64> {
            let response = EdrEngine::query_trajectory(&view, line, None, None, z, None).unwrap();
            let CoverageResponse::Single(cov) = response else {
                panic!("one volume is one Section, got {response:?}");
            };
            cov.ranges["DBZH"]
                .values
                .iter()
                .flatten()
                .map(|v| *v as u64)
                .collect()
        };

        let all = sources(None);
        assert!(all.len() >= 3, "no z draws every sweep in range: {all:?}");
        assert_eq!(
            sources(Some(&[0.7])),
            [7].into(),
            "z=0.7 is that sweep only"
        );
        assert_eq!(
            sources(Some(&[0.70001])),
            [7].into(),
            "within the tolerance names the same sweep"
        );
        let pair = sources(Some(&[0.3, 1.5]));
        assert!(
            !pair.is_empty() && pair.is_subset(&[3, 15].into()),
            "a list keeps its sweeps and none between them: {pair:?}"
        );
        // Between sweeps, and outside every sweep: the position wording.
        for z in [&[1.1][..], &[0.55], &[50.0]] {
            match EdrEngine::query_trajectory(&view, line, None, None, Some(z), None) {
                Err(DataServerError::InvalidParameter(m)) => {
                    assert!(m.contains("selects none"), "{z:?}: {m}")
                }
                other => panic!("{z:?}: expected InvalidParameter, got {other:?}"),
            }
        }
    }

    /// A volume in the window without a sweep at the pinned angle (an older
    /// scan strategy) has no sample there, never its nearest sweep's.
    #[test]
    fn site_coverages_level_never_samples_another_sweep() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let latest = synthetic_volume(site_lon, site_lat);
        let mut older = synthetic_volume(site_lon, site_lat);
        older.sweeps[0].elangle = 0.7;
        older.time = latest.time - chrono::Duration::minutes(5);
        let volumes = vec![entry(older, "level-older"), entry(latest, "level-latest")];
        // 10.5 km due east, mid-bin 10, as in the single-volume test above.
        let dlon = 10_500.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let covs = site_coverages(
            &volumes,
            test_pixels(),
            site_lon + dlon,
            site_lat,
            None,
            None,
            Some(&[0.5]),
        )
        .unwrap();
        assert_eq!(covs.len(), 1);
        assert_eq!(covs[0].ranges["DBZH"].values, vec![None, Some(10.0)]);
    }

    /// `height_axis` builds a monotonic 0..top grid whose ceiling tracks
    /// the selected top angle and is clamped to ≤ 25 km.
    #[test]
    fn height_axis_tracks_top_angle_and_caps() {
        // A 2° beam at 30 km ground distance reaches ~1 km up.
        let low = height_axis(2.0, 30_000.0);
        assert!(low.first() == Some(&0.0), "axis starts at 0");
        assert!(low.windows(2).all(|w| w[1] > w[0]), "monotonic ascending");
        assert!(*low.last().unwrap() <= 25_000.0);
        // A higher top angle reaches higher (taller axis ceiling).
        let high = height_axis(15.0, 30_000.0);
        assert!(*high.last().unwrap() > *low.last().unwrap());
        // The slant correction (ground/cos el) makes the 15° ceiling a
        // touch higher than using the ground distance as slant directly —
        // a few hundred metres on a 30 km path — so real coverage near the
        // top of the beam isn't clipped. (Both are well under the 25 km
        // cap at 30 km, so the correction is observable here.)
        let (_, h_ground_as_slant) = slant_to_ground_height(30_000.0, 15.0);
        assert!(*high.last().unwrap() <= 25_000.0, "below the cap at 30 km");
        assert!(
            *high.last().unwrap() > h_ground_as_slant,
            "cos-corrected ceiling {} must exceed the ground-as-slant value {}",
            high.last().unwrap(),
            h_ground_as_slant
        );
        // A near-vertical beam at long range is capped at 25 km, not
        // hundreds of km.
        let capped = height_axis(89.0, 200_000.0);
        assert!(*capped.last().unwrap() <= 25_000.0 + 1.0);
        assert!(capped.len() <= 100, "level count capped");
    }

    /// A zero-length polyline (all vertices coincident) resamples to a
    /// *single* node, so `query_trajectory`'s `path.len() < 2` guard turns
    /// it into a 400 rather than a Section with duplicate composite nodes.
    /// (`parse_linestring_coords` rejects this upstream too; this guards a
    /// direct call.)
    #[test]
    fn resample_path_degenerate_returns_single_node() {
        let coincident = vec![(25.0, 60.0), (25.0, 60.0)];
        assert_eq!(resample_path(&coincident).len(), 1);
        // A real path still resamples to ≥2 nodes.
        let real = vec![(25.0, 60.0), (25.5, 60.5)];
        assert!(resample_path(&real).len() >= 2);
    }

    /// `volume_section` clamps the caller's angle window to *this volume's*
    /// surveyed sweep range. A window wider than the volume's sweeps (as
    /// happens when the window is derived from a newer, deeper scan) must
    /// not fabricate data: a cell that inverts to an elevation the volume
    /// never scanned stays nodata rather than snapping to its top sweep.
    #[test]
    fn volume_section_clamps_window_to_per_volume_sweeps() {
        let (site_lon, site_lat) = (25.0, 60.0);
        // The synthetic volume has a single 0.5° sweep.
        let vol = synthetic_volume(site_lon, site_lat);
        let e = entry(vol, "v0");

        // A node ~10 km due east: at height 0 the beam grazes the surface
        // (el ≈ 0°, inside the 0.5° sweep envelope ±1°); at 1500 m it
        // climbs to el ≈ 8–9° — inside the *window* (0.5–25°) but outside
        // this volume's actual range, so it must be nodata.
        let dlon_10km = 10_000.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let path = vec![(site_lon, site_lat), (site_lon + dlon_10km, site_lat)];
        let heights = vec![0.0, 1500.0];
        let window = (0.5, 25.0); // wider than the volume's 0.5° sweep

        let qr = volume_section(
            &e,
            test_pixels(),
            &path,
            &heights,
            &["DBZH".to_string()],
            window,
            None,
        )
        .unwrap()
        .expect("section produced");
        let nd = qr.ranges.get("DBZH").expect("DBZH range");
        // Layout is row-major [node][height]; the far node is index 1, so
        // its first cell starts at `heights.len()`.
        let nz = heights.len();
        let far_surface = nd.values[nz]; // (10 km, 0 m)
        let far_high = nd.values[nz + 1]; // (10 km, 1500 m)
        assert!(
            far_surface.is_some(),
            "the surface cell grazes the 0.5° sweep and must sample"
        );
        assert!(
            far_high.is_none(),
            "a cell at ~8° must stay nodata — the volume never scanned that \
             angle, even though it's inside the requested window"
        );
    }

    /// Build a synthetic single-site, single-sweep, single-moment
    /// volume whose raw value at `[ray, bin]` encodes the bin index,
    /// so a rendered pixel's sampled value reveals which bin it hit.
    /// The synthetic pixel array used by every test moment: `raw[ray][bin]
    /// = bin` (360×100 u16), so `physical = bin*1.0 + 0.0 = bin`.
    fn synthetic_raw() -> RawPixels {
        let (nrays, nbins) = (360usize, 100usize);
        let mut data = Array2::<u16>::zeros((nrays, nbins));
        for ray in 0..nrays {
            for bin in 0..nbins {
                data[(ray, bin)] = bin as u16;
            }
        }
        RawPixels::U16(data)
    }

    /// Dataset path every synthetic moment advertises (one sweep, one moment).
    const SYNTHETIC_DS: &str = "/dataset1/data1/data";

    /// A file id for tests that render/sample a bare `synthetic_volume`
    /// (not wrapped via [`entry`]). Pre-seed it with [`seed_synthetic`].
    ///
    /// Safe to share across the parallel test run **only** because every
    /// seeder writes the identical deterministic [`synthetic_raw`] array under
    /// it — overwrites are no-ops. A test that needs a *different* pixel array
    /// MUST mint its own key with [`unique_file_id`]; reusing `TEST_FILE` for
    /// divergent data flakes nondeterministically against the global cache
    /// (PR #290 review).
    const TEST_FILE: &str = "test-volume.h5";

    /// Mint a process-unique file id so a test's custom pixel array occupies a
    /// distinct [`PIXEL_CACHE`] key — the cache is a global LRU shared across
    /// the parallel test run, so divergent arrays under one key clobber each
    /// other (PR #290 review).
    fn unique_file_id() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!(
            "test-volume-unique-{}.h5",
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// An in-memory-backed `Source::Remote` for tests that only need its
    /// `endpoint`/`bucket` (e.g. [`pixel_cache_id`]); the store is never read.
    fn dummy_remote(bucket: &str) -> Source {
        Source::Remote {
            store: ds_storage::DataStore::new(std::sync::Arc::new(
                ds_storage::object_store::memory::InMemory::new(),
            )),
            endpoint: "https://s3.example.com".to_string(),
            bucket: bucket.to_string(),
            prefix_pattern: "%Y/".to_string(),
            time_window: None,
        }
    }

    /// #461 — the poll-time pre-warm primes the lowest sweep's moments into
    /// the process-global pixel cache (so the first interactive render of a
    /// freshly-fetched remote volume is a cache hit, not a cold whole-`.h5`
    /// S3 re-download on a render permit), and only the lowest `n_sweeps`.
    /// Uses a real fivih volume; skipped when the fixture is absent.
    #[test]
    fn prewarm_primes_lowest_sweep_only() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
        if !fixture.exists() {
            eprintln!("skipping prewarm_primes_lowest_sweep_only: fixture absent at {fixture:?}");
            return;
        }
        if pixel_cache().capacity() == 0 {
            eprintln!("skipping prewarm_primes_lowest_sweep_only: pixel cache disabled");
            return;
        }
        let bytes = Bytes::from(std::fs::read(&fixture).expect("read fivih fixture"));
        let volume = crate::pvol::read_polar_volume(&bytes).expect("parse fivih volume");
        assert!(
            volume.sweeps.len() > 1,
            "fixture must have multiple sweeps to test the bound"
        );

        // A unique source+id so these keys can't collide with another test
        // sharing the process-global PIXEL_CACHE.
        let source = dummy_remote("prewarm-461-bucket");
        let file_id = "prewarm-461/202605191050_fivih_PVOL.h5";
        let cid = pixel_cache_id(&source, file_id, None);

        let dbzh_path = |s: &Sweep| {
            s.moments
                .iter()
                .find(|m| m.quantity == "DBZH")
                .map(|m| m.dataset_path.clone())
                .expect("fivih sweeps carry DBZH")
        };
        let lowest = dbzh_path(&volume.sweeps[0]);
        let highest = dbzh_path(volume.sweeps.last().unwrap());
        assert_ne!(lowest, highest, "sweeps must have distinct dataset paths");
        // #992: only the default quantity is pre-warmed.
        let other = volume.sweeps[0]
            .moments
            .iter()
            .find(|m| m.quantity != "DBZH")
            .map(|m| m.dataset_path.clone())
            .expect("the base sweep carries more than DBZH");

        assert!(
            !pixel_cache().contains(&cid, &lowest),
            "moment must be cold before pre-warm"
        );

        prewarm_pixels(
            &source,
            file_id,
            &volume,
            &bytes,
            &Prewarm::default_quantity(1),
        );

        assert!(
            pixel_cache().contains(&cid, &lowest),
            "lowest sweep's moment must be resident after pre-warm"
        );
        assert!(
            !pixel_cache().contains(&cid, &highest),
            "a sweep above n_sweeps must stay cold (pre-warm is bounded)"
        );
        assert!(
            !pixel_cache().contains(&cid, &other),
            "a non-default quantity of the base sweep must stay cold (#992)"
        );

        // n_sweeps = 0 is the disable switch: a fresh id warms nothing.
        let file_id0 = "prewarm-461-zero/202605191050_fivih_PVOL.h5";
        let cid0 = pixel_cache_id(&source, file_id0, None);
        prewarm_pixels(
            &source,
            file_id0,
            &volume,
            &bytes,
            &Prewarm::default_quantity(0),
        );
        assert!(
            !pixel_cache().contains(&cid0, &lowest),
            "n_sweeps = 0 must pre-warm nothing"
        );

        // Local sources pre-warm too (#472 — the remote-only guard is gone):
        // off-peak the page cache for local volumes is reclaimed, so their
        // first render paid a cold whole-file read + parse under the render
        // permit exactly like the remote case #461 fixed.
        let local = Source::Local {
            data_dir: PathBuf::from("/prewarm-472-local"),
            time_window: None,
        };
        let local_id = "/prewarm-472-local/202605191050_fivih_PVOL.h5";
        let local_cid = pixel_cache_id(&local, local_id, None);
        assert!(!pixel_cache().contains(&local_cid, &lowest));
        prewarm_pixels(
            &local,
            local_id,
            &volume,
            &bytes,
            &Prewarm::default_quantity(1),
        );
        assert!(
            pixel_cache().contains(&local_cid, &lowest),
            "a local source must pre-warm its lowest sweep (#472)"
        );
    }

    /// A synthetic volume with SMHI-like moment order: `CCORH` sorts before
    /// `DBZH`, so an alphabetical default would pick the clutter field.
    /// Two sweeps, each with `CCORH` (`/datasetN/data1/data`) and `DBZH`
    /// (`/datasetN/data2/data`).
    fn two_quantity_volume(lon: f64, lat: f64) -> PolarVolume {
        let mut volume = synthetic_volume(lon, lat);
        let base = volume.sweeps[0].clone();
        volume.sweeps = (1..=2)
            .map(|n| {
                let mut sweep = base.clone();
                sweep.elangle = if n == 1 { 0.5 } else { 1.5 };
                let dbzh = sweep.moments[0].clone();
                sweep.moments = vec![
                    PolarMoment {
                        quantity: "CCORH".to_string(),
                        dataset_path: format!("/dataset{n}/data1/data"),
                        spans: None,
                        ..dbzh.clone()
                    },
                    PolarMoment {
                        dataset_path: format!("/dataset{n}/data2/data"),
                        spans: None,
                        ..dbzh
                    },
                ];
                sweep
            })
            .collect();
        volume
    }

    /// #992: the pre-warm decodes only the default quantity of the lowest
    /// `n_sweeps` sweeps, not every moment of them.
    #[test]
    fn prewarm_requests_take_only_the_default_quantity() {
        let volume = two_quantity_volume(25.0, 60.0);
        let paths = |n| -> Vec<&str> {
            prewarm_requests(&volume, &Prewarm::default_quantity(n))
                .into_iter()
                .map(|(path, _, _)| path)
                .collect()
        };
        assert_eq!(paths(1), vec!["/dataset1/data2/data"]);
        assert_eq!(
            paths(2),
            vec!["/dataset1/data2/data", "/dataset2/data2/data"]
        );
        assert!(paths(0).is_empty());

        // Without DBZH, total reflectivity TH, else the first quantity.
        let mut th = volume.clone();
        th.sweeps[0].moments[1].quantity = "TH".to_string();
        th.sweeps[1].moments[1].quantity = "TH".to_string();
        let th_paths: Vec<&str> = prewarm_requests(&th, &Prewarm::default_quantity(1))
            .into_iter()
            .map(|(path, _, _)| path)
            .collect();
        assert_eq!(th_paths, vec!["/dataset1/data2/data"]);
        assert_eq!(default_quantity_of(&["CCORH", "VRADH"]), Some("CCORH"));
        assert_eq!(default_quantity_of::<&str>(&[]), None);
    }

    /// #1309: the pixel cache's floor is twice the entries the pre-warm
    /// puts there for every retained volume, each weighed as the cache
    /// weighs it, from the moment's shape and cell type, before any decode;
    /// its inputs name the sites, volumes, sweeps, quantities and the
    /// mean entry.
    #[test]
    fn the_prewarm_floor_is_twice_the_prewarm_set() {
        let source = Source::Local {
            data_dir: PathBuf::from("/floor-1309"),
            time_window: None,
        };
        let volume = |id: &str, f32_dbzh: bool| {
            let mut volume = two_quantity_volume(24.5, 60.3);
            if f32_dbzh {
                volume.sweeps[0].moments[1].cell_bytes = 4;
            }
            VolumeEntry {
                id: id.to_string(),
                volume: Arc::new(volume),
            }
        };
        let mut by_site = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![
                volume("/floor-1309/a.h5", false),
                volume("/floor-1309/b.h5", false),
            ],
        );
        by_site.insert("fikor".to_string(), vec![volume("/floor-1309/c.h5", true)]);
        let catalog = derive_catalog(by_site, &ParseCache::default(), None);
        // A 360 × 100 sweep of 2-byte cells, its 16-byte file id, its
        // 20-byte dataset path and 64 bytes of overhead.
        let u16_entry = 360 * 100 * 2 + 16 + 20 + 64;
        let f32_entry = 360 * 100 * 4 + 16 + 20 + 64;

        // The default quantity of the lowest sweep: one entry per volume.
        let floor = prewarm_floor(&source, &catalog, &Prewarm::default_quantity(1));
        assert!(floor.floor);
        assert_eq!(floor.setting, "[memory.caches] pvol_pixel");
        let set = 2 * u16_entry + f32_entry;
        assert_eq!(floor.bytes, 2 * set);
        assert_eq!(
            floor.inputs,
            [
                ("sites", 2),
                ("volumes", 3),
                ("sweeps", 1),
                ("quantities", 1),
                ("sweep_bytes", set / 3),
            ]
        );

        // Two quantities of two sweeps: four entries per volume.
        let prewarm = Prewarm {
            sweeps: 2,
            quantities: Some(["DBZH", "CCORH"].map(String::from).into()),
        };
        let floor = prewarm_floor(&source, &catalog, &prewarm);
        let set = 11 * u16_entry + f32_entry;
        assert_eq!(floor.bytes, 2 * set);
        assert_eq!(floor.inputs[2..4], [("sweeps", 2), ("quantities", 2)]);
        assert_eq!(floor.inputs[4], ("sweep_bytes", set / 12));

        // Pre-warm off: no floor.
        let floor = prewarm_floor(&source, &catalog, &Prewarm::default_quantity(0));
        assert_eq!(floor.bytes, 0);
    }

    /// #1046: `prewarm_quantities` names the quantities warmed, each at the
    /// lowest `prewarm_sweeps` sweeps; one a volume lacks is skipped, an
    /// empty list warms nothing, and an empty name is a load error.
    #[test]
    fn prewarm_requests_take_the_configured_quantities() {
        let volume = two_quantity_volume(25.0, 60.0);
        let paths = |sweeps: usize, quantities: &[&str]| -> Vec<&str> {
            let prewarm = Prewarm {
                sweeps,
                quantities: Some(quantities.iter().map(|q| q.to_string()).collect()),
            };
            let mut paths: Vec<&str> = prewarm_requests(&volume, &prewarm)
                .into_iter()
                .map(|(path, _, _)| path)
                .collect();
            paths.sort_unstable();
            paths
        };
        assert_eq!(paths(1, &["CCORH"]), vec!["/dataset1/data1/data"]);
        assert_eq!(
            paths(2, &["DBZH", "CCORH"]),
            vec![
                "/dataset1/data1/data",
                "/dataset1/data2/data",
                "/dataset2/data1/data",
                "/dataset2/data2/data"
            ]
        );
        assert!(paths(1, &["VRADH"]).is_empty(), "a quantity it lacks");
        assert!(paths(1, &[]).is_empty(), "an empty list");
        assert!(paths(0, &["DBZH"]).is_empty(), "`prewarm_sweeps = 0`");

        let mut config = empty_config();
        config.prewarm_quantities = Some(vec!["DBZH".into(), " ".into()]);
        assert!(matches!(
            Prewarm::from_config(&config),
            Err(EngineError::EmptyPrewarmQuantity)
        ));
        config.prewarm_quantities = None;
        let prewarm = Prewarm::from_config(&config).unwrap();
        assert!(prewarm.quantities.is_none(), "unset: the default quantity");
    }

    /// The bare-layer render (no parameter) draws the advertised default
    /// quantity, which is what the pre-warm decodes, not the alphabetically
    /// first one.
    #[test]
    fn bare_render_draws_the_advertised_default_quantity() {
        let id = unique_file_id();
        let volume = two_quantity_volume(25.0, 60.0);
        for sweep in &volume.sweeps {
            // CCORH: all zeros. DBZH: the bin index (see `synthetic_raw`).
            pixel_cache().insert(
                &id,
                &sweep.moments[0].dataset_path,
                Arc::new(RawPixels::U16(Array2::zeros((sweep.nrays, sweep.nbins)))),
            );
            pixel_cache().insert(
                &id,
                &sweep.moments[1].dataset_path,
                Arc::new(synthetic_raw()),
            );
        }
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "test".to_string(),
            vec![VolumeEntry {
                id: id.clone(),
                volume: Arc::new(volume),
            }],
        );
        let view = site_view_for(by_site, "test");
        assert_eq!(view.raster_info().parameter, "DBZH");

        let dlon =
            50_000.0 / (EARTH_RADIUS_M * 60f64.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        let bbox = [25.0, 59.999, 25.0 + dlon, 60.001];
        let latest = MapEngine::resolve_time(&view, None, None);
        let render = |parameter: Option<&str>| -> Vec<Option<f64>> {
            MapEngine::get_raster_tile(
                &view,
                bbox,
                32,
                4,
                latest,
                &OutputCrs::Wgs84,
                parameter,
                None,
                None,
            )
            .expect("render")
            .values
            .iter_values()
            .collect()
        };
        let bare = render(None);
        assert_eq!(bare, render(Some("DBZH")));
        assert_ne!(bare, render(Some("CCORH")));
    }

    /// #295: a moment stored in a type no decode accepts is reported when
    /// its file is parsed, once, with the rest of the volume kept.
    #[test]
    fn the_scan_warns_once_of_an_unsupported_pixel_type() {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log_of = |bytes: Vec<u8>| {
            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || writer.clone())
                .finish();
            let version = ObjectVersion {
                size: bytes.len() as u64,
                last_modified: None,
                e_tag: None,
            };
            let volume = tracing::subscriber::with_default(subscriber, || {
                let cache = Mutex::default();
                parse_and_cache("radar", "a.h5", &version, 0, &Bytes::from(bytes), &cache)
            })
            .expect("the volume is kept");
            assert_eq!(volume.sweeps.len(), 2);
            let text = log.0.lock().unwrap().clone();
            String::from_utf8(text).unwrap()
        };
        assert_eq!(log_of(crate::pvol::tests::COLD_BATCH.to_vec()), "");

        // Every moment's u8 type made an 8-byte integer.
        let mut bytes = crate::pvol::tests::COLD_BATCH.to_vec();
        const U8: &[u8] = &[0x10, 0, 0, 0, 1, 0, 0, 0, 0, 0, 8, 0];
        const U64: &[u8] = &[0x10, 0, 0, 0, 8, 0, 0, 0, 0, 0, 64, 0];
        assert_eq!(crate::reader::tests::replace_all(&mut bytes, U8, U64), 4);
        let log = log_of(bytes);
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(
            log.contains(
                "[radar] PVOL `a.h5`: 4 of 4 moments (DBZH, VRAD) have an unsupported pixel type"
            ),
            "{log}"
        );
    }

    #[test]
    fn pixel_cache_id_local_is_bare_path() {
        let local = Source::Local {
            data_dir: PathBuf::from("/x"),
            time_window: None,
        };
        // A local id is already an absolute path — used verbatim.
        assert_eq!(
            pixel_cache_id(&local, "/abs/file.h5", None).as_ref(),
            "/abs/file.h5"
        );
    }

    /// #294: a rewritten file has another id; the same listing always the same
    /// one, so an unchanged file stays warm over a reload.
    #[test]
    fn pixel_cache_id_names_the_listed_version() {
        let version = |size, millis, e_tag: Option<&str>| ObjectVersion {
            size,
            last_modified: DateTime::<Utc>::from_timestamp_millis(millis),
            e_tag: e_tag.map(str::to_string),
        };
        let local = Source::Local {
            data_dir: PathBuf::from("/x"),
            time_window: None,
        };
        for source in [local, dummy_remote("versions-294")] {
            let id =
                |v: &ObjectVersion| pixel_cache_id(&source, "/abs/file.h5", Some(v)).into_owned();
            let listed = version(10, 1_000, Some("a"));
            assert_eq!(id(&listed), id(&listed.clone()));
            for other in [
                version(11, 1_000, Some("a")),
                version(10, 1_001, Some("a")),
                version(10, 1_000, Some("b")),
                version(10, 1_000, None),
            ] {
                assert_ne!(id(&listed), id(&other));
            }
        }
    }

    #[test]
    fn pixel_cache_id_qualifies_remote_by_bucket() {
        let a = dummy_remote("bucket-a");
        let b = dummy_remote("bucket-b");
        let key = "2026/06/02/0000_fivih_PVOL.h5";
        // Same object key in two different buckets must NOT collide in the
        // process-global cache (PR #290 review, finding 1).
        assert_ne!(pixel_cache_id(&a, key, None), pixel_cache_id(&b, key, None));
        // Stable for the same source + key.
        assert_eq!(pixel_cache_id(&a, key, None), pixel_cache_id(&a, key, None));
    }

    /// The cold-batch fixture written to a fresh temp file, its parsed volume
    /// and its path (the local file id).
    fn local_fixture() -> (tempfile::TempDir, PolarVolume, String) {
        let bytes = include_bytes!("../../../testdata/pvol-cold-batch.h5");
        let volume = crate::pvol::read_polar_volume(&Bytes::from_static(bytes)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("volume.h5");
        std::fs::write(&path, bytes).unwrap();
        let id = path.to_str().unwrap().to_owned();
        (dir, volume, id)
    }

    /// Every moment of `volume` except `requested`, split into the requested
    /// quantity's (the sibling set) and the other quantities'.
    fn split_moments<'v>(
        volume: &'v PolarVolume,
        requested: &PolarMoment,
    ) -> (Vec<&'v PolarMoment>, Vec<&'v PolarMoment>) {
        volume
            .sweeps
            .iter()
            .flat_map(|s| &s.moments)
            .filter(|m| m.dataset_path != requested.dataset_path)
            .partition(|m| m.quantity == requested.quantity)
    }

    /// A background runtime for sibling-decode tests that outlives them all.
    fn test_background_runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> =
            std::sync::LazyLock::new(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .build()
                    .unwrap()
            });
        &RUNTIME
    }

    /// #994: a cold miss returns the requested moment having decoded only
    /// that moment. With no background runtime nothing else is decoded, so
    /// one miss inserts exactly one array.
    #[test]
    fn cold_miss_decodes_only_the_requested_moment() {
        let (_dir, volume, id) = local_fixture();
        let pixels = test_pixels();
        let requested = &volume.sweeps[0].moments[0];
        let (same, other) = split_moments(&volume, requested);
        assert!(!same.is_empty() && !other.is_empty(), "fixture shape");
        let raw = pixels
            .moment_with(&id, &volume, requested, 4, 8, None)
            .unwrap()
            .unwrap();
        assert_eq!(raw.shape(), (4, 8));
        assert!(pixel_cache().contains(&id, &requested.dataset_path));
        assert!(pixel_cache().held_bytes(&id).is_none());
        for m in same.iter().chain(&other) {
            assert!(
                !pixel_cache().contains(&id, &m.dataset_path),
                "`{}` must not be decoded on the request path",
                m.dataset_path
            );
        }
    }

    /// #994: the background decode later fills the requested quantity's other
    /// sweeps, and nothing of the other quantities.
    #[test]
    fn cold_miss_decodes_same_quantity_sweeps_in_the_background() {
        let (dir, volume, id) = local_fixture();
        let pixels = test_pixels();
        let requested = &volume.sweeps[0].moments[0];
        let (same, other) = split_moments(&volume, requested);
        let runtime = test_background_runtime().handle();
        assert!(pixels
            .moment_with(&id, &volume, requested, 4, 8, Some(runtime))
            .unwrap()
            .is_some());
        // The decode reads the downloaded bytes, never the file again.
        drop(dir);
        let start = std::time::Instant::now();
        while pixel_cache().held_bytes(&id).is_some() {
            assert!(start.elapsed() < Duration::from_secs(10), "decode stuck");
            std::thread::sleep(Duration::from_millis(5));
        }
        for m in &same {
            assert!(
                pixel_cache().contains(&id, &m.dataset_path),
                "sibling `{}` decoded in the background",
                m.dataset_path
            );
        }
        for m in &other {
            assert!(
                !pixel_cache().contains(&id, &m.dataset_path),
                "`{}` is another quantity, not decoded ahead",
                m.dataset_path
            );
        }
    }

    /// Two copies of the cold-batch fixture (sweeps at 0.5° and 1.0°, each
    /// with DBZH and VRAD) as catalog entries, with their temp dirs.
    fn fixture_entries(n: usize) -> (Vec<tempfile::TempDir>, Vec<VolumeEntry>) {
        (0..n)
            .map(|_| {
                let (dir, volume, id) = local_fixture();
                let entry = VolumeEntry {
                    id,
                    volume: Arc::new(volume),
                };
                (dir, entry)
            })
            .unzip()
    }

    /// `metres` due east of the fixture's site (24.5°E, 60.3°N).
    fn east_of_fixture_site(metres: f64) -> (f64, f64) {
        let lat: f64 = 60.3;
        let dlon =
            metres / (EARTH_RADIUS_M * lat.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        (24.5 + dlon, lat)
    }

    /// `entry`'s file was fetched once, and every moment of its first
    /// `sweeps` sweeps (all quantities) is resident.
    fn assert_one_fetch_all_resident(entry: &VolumeEntry, sweeps: usize) {
        assert_eq!(
            file_fetches::count(&entry.id),
            1,
            "`{}` must be downloaded once per request",
            entry.id
        );
        let read = entry.volume.sweeps.iter().take(sweeps);
        for moment in read.flat_map(|s| &s.moments) {
            assert!(
                pixel_cache().contains(&entry.id, &moment.dataset_path),
                "`{}` read by the walk",
                moment.dataset_path
            );
        }
    }

    /// #994: a profile over two quantities downloads its volume file once —
    /// moment-by-moment cold misses fetched it once per quantity and sweep.
    #[test]
    fn multi_quantity_profile_fetches_the_volume_file_once() {
        let (_dirs, entries) = fixture_entries(1);
        let quantities = ["DBZH".to_string(), "VRAD".to_string()];
        let (lon, lat) = east_of_fixture_site(2_500.0);
        let profile = volume_profile(&entries[0], test_pixels(), lon, lat, &quantities)
            .unwrap()
            .expect("profile");
        for q in &quantities {
            assert_eq!(profile.ranges[q].values.len(), 2, "{q}: both sweeps");
        }
        assert_one_fetch_all_resident(&entries[0], 2);
    }

    /// #994: a level series over several levels, quantities and volumes
    /// downloads each volume file once.
    #[test]
    fn multi_level_series_fetches_each_volume_file_once() {
        let (_dirs, entries) = fixture_entries(2);
        let (lon, lat) = east_of_fixture_site(2_500.0);
        let covs = site_coverages(
            &entries,
            test_pixels(),
            lon,
            lat,
            None,
            None,
            Some(&[0.5, 1.0]),
        );
        // The point may be clear air; only the reads are pinned here.
        drop(covs);
        for entry in &entries {
            assert_one_fetch_all_resident(entry, 2);
        }
    }

    /// #994: a cross-section over two quantities and two volumes downloads
    /// each volume file once.
    #[test]
    fn cross_section_fetches_each_volume_file_once() {
        let (_dirs, entries) = fixture_entries(2);
        let path = [(24.5, 60.3), east_of_fixture_site(6_000.0)];
        let section = site_trajectory(&entries, test_pixels(), &path, None, None, None, None)
            .expect("section");
        assert!(matches!(section, CoverageResponse::Collection(ref c) if c.len() == 2));
        // The low path only reaches the 0.5° sweep: both of its quantities.
        for entry in &entries {
            assert_one_fetch_all_resident(entry, 1);
        }
    }

    /// #994: a miss on a file whose bytes a sibling decode still holds reads
    /// them instead of fetching the file again.
    #[test]
    fn cold_miss_reads_held_bytes_instead_of_fetching() {
        let bytes = Bytes::from_static(include_bytes!("../../../testdata/pvol-cold-batch.h5"));
        let volume = crate::pvol::read_polar_volume(&bytes).unwrap();
        // No such file: a fetch would fail and mark the moment bad.
        let id = unique_file_id();
        let held = pixel_cache()
            .hold_bytes(&id, bytes.clone(), usize::MAX)
            .unwrap();
        let moment = &volume.sweeps[1].moments[0];
        let raw = test_pixels()
            .moment_with(&id, &volume, moment, 4, 8, None)
            .unwrap()
            .expect("decoded from the held bytes");
        assert_eq!(raw.shape(), (4, 8));
        drop(held);
        let other = &volume.sweeps[1].moments[1];
        assert!(test_pixels()
            .moment_with(&id, &volume, other, 4, 8, None)
            .unwrap()
            .is_none());
    }

    /// #994: the sibling set is the requested quantity at other sweeps,
    /// nearest elevation first, within one sweep's worth of bytes.
    #[test]
    fn sibling_requests_take_one_quantity_nearest_first_within_one_sweep() {
        let mut volume = synthetic_volume(24.5, 60.3);
        let base = volume.sweeps[0].clone();
        let sweep_at = |elangle: f64, tag: &str| {
            let mut sweep = base.clone();
            sweep.elangle = elangle;
            sweep.moments[0].dataset_path = format!("/{tag}/DBZH");
            let mut vrad = sweep.moments[0].clone();
            vrad.quantity = "VRADH".into();
            vrad.dataset_path = format!("/{tag}/VRADH");
            sweep.moments.push(vrad);
            sweep
        };
        let requested_sweep = sweep_at(1.5, "s1");
        volume.sweeps = vec![
            sweep_at(0.3, "s0"),
            requested_sweep.clone(),
            sweep_at(15.0, "s4"),
            sweep_at(3.0, "s2"),
            sweep_at(5.0, "s3"),
        ];
        let mut huge = sweep_at(2.0, "huge");
        huge.nrays = usize::MAX;
        huge.nbins = usize::MAX;
        volume.sweeps.push(huge);
        let requested = &requested_sweep.moments[0];
        let cache_id = unique_file_id();
        let paths = |requests: Vec<(String, usize, usize)>| {
            requests.into_iter().map(|(p, _, _)| p).collect::<Vec<_>>()
        };
        // Two moments per sweep ⇒ a budget of two sweeps' arrays: the two
        // nearest DBZH sweeps; the oversize one never fits.
        assert_eq!(
            paths(sibling_requests(&volume, requested, 360, 100, &cache_id)),
            vec!["/s0/DBZH", "/s2/DBZH"]
        );
        // A resident sibling is skipped and frees its share of the budget.
        pixel_cache().insert(&cache_id, "/s0/DBZH", Arc::new(synthetic_raw()));
        assert_eq!(
            paths(sibling_requests(&volume, requested, 360, 100, &cache_id)),
            vec!["/s2/DBZH", "/s3/DBZH"]
        );
        // A sweep with many moments buys a larger byte budget, but never
        // more than `MAX_SIBLING_SWEEPS` sweeps.
        for i in 0..6 {
            let mut extra = volume.sweeps[1].moments[0].clone();
            extra.quantity = format!("Q{i}");
            extra.dataset_path = format!("/s1/Q{i}");
            volume.sweeps[1].moments.push(extra);
        }
        assert_eq!(
            paths(sibling_requests(
                &volume,
                requested,
                360,
                100,
                &unique_file_id()
            )),
            vec!["/s0/DBZH", "/s2/DBZH"]
        );
    }

    #[test]
    fn moment_failure_marks_known_bad_and_returns_none() {
        // An unseeded id over the `/nonexistent` Local source → the fetch
        // fails. The failure must be negatively cached so a per-cell loop
        // short-circuits instead of re-fetching (PR #290 review, finding 4).
        let file_id = unique_file_id();
        let mom = PolarMoment {
            quantity: "DBZH".to_string(),
            gain: 1.0,
            offset: 0.0,
            nodata: 65_535.0,
            undetect: 65_534.0,
            dataset_path: SYNTHETIC_DS.to_string(),
            cell_bytes: 2,
            spans: None,
            quality: Vec::new(),
        };
        let pix = test_pixels();
        assert!(pix
            .moment(&file_id, &synthetic_volume(24.5, 60.3), &mom, 360, 100)
            .unwrap()
            .is_none());
        assert!(
            pixel_cache().is_known_bad(&file_id, &mom.dataset_path),
            "a failed read must be negatively cached"
        );
        // Repeat returns None via the negative-cache short-circuit.
        assert!(pix
            .moment(&file_id, &synthetic_volume(24.5, 60.3), &mom, 360, 100)
            .unwrap()
            .is_none());
    }

    /// A remote source over an in-memory store holding the cold-batch fixture
    /// under a fresh key, plus that key and the parsed volume (#993).
    fn remote_fixture() -> (Source, String, PolarVolume) {
        use ds_storage::object_store::{ObjectStoreExt, PutPayload};
        let bytes: &'static [u8] = include_bytes!("../../../testdata/pvol-cold-batch.h5");
        let volume = crate::pvol::read_polar_volume(&Bytes::from_static(bytes)).unwrap();
        let key = unique_file_id();
        let inner = ds_storage::object_store::memory::InMemory::new();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(inner.put(
                &ds_storage::object_store::path::Path::from(key.as_str()),
                PutPayload::from_static(bytes),
            ))
            .unwrap();
        let source = Source::Remote {
            store: ds_storage::DataStore::new(Arc::new(inner)),
            endpoint: "https://s3.example.com".to_string(),
            bucket: "deadline-test".to_string(),
            prefix_pattern: "%Y/".to_string(),
            time_window: None,
        };
        (source, key, volume)
    }

    /// A request deadline that already passed: every storage read fails with
    /// `DeadlineExceeded` before it is sent.
    fn expired_deadline() -> ds_core::deadline::Guard {
        ds_core::deadline::enter(Some(std::time::Instant::now()))
    }

    /// #993: a cold read cut off by the request deadline is the request's
    /// error, not unusable data. It marks nothing bad, so the next request
    /// fetches again and serves the moment.
    #[test]
    fn moment_deadline_is_an_error_and_a_retry_reads() {
        let (source, key, volume) = remote_fixture();
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let cache_id = pixel_cache_id(&source, &key, None).into_owned();
        let sweep = &volume.sweeps[0];
        let moment = &sweep.moments[0];
        {
            let _deadline = expired_deadline();
            let result = pix.moment(&key, &volume, moment, sweep.nrays, sweep.nbins);
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "a deadline must fail the read, got {result:?}"
            );
        }
        for s in &volume.sweeps {
            for m in &s.moments {
                assert!(
                    !pixel_cache().is_known_bad(&cache_id, &m.dataset_path),
                    "a deadline must not mark `{}` bad",
                    m.dataset_path
                );
            }
        }
        let raw = pix
            .moment(&key, &volume, moment, sweep.nrays, sweep.nbins)
            .unwrap()
            .expect("the retry reads the moment");
        assert_eq!(raw.shape(), (sweep.nrays, sweep.nbins));
    }

    /// #993: the 3D batch read fails the request on a deadline instead of
    /// returning an empty set (which the voxel-grid cache would keep).
    #[test]
    fn volume_moments_deadline_is_an_error_and_a_retry_reads() {
        let (source, key, volume) = remote_fixture();
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let quantity = volume.sweeps[0].moments[0].quantity.clone();
        {
            let _deadline = expired_deadline();
            assert!(matches!(
                pix.volume_moments(&volume, &key, &quantity),
                Err(DataServerError::DeadlineExceeded)
            ));
        }
        let moments = pix.volume_moments(&volume, &key, &quantity).unwrap();
        assert!(!moments.is_empty(), "the retry reads the quantity's sweeps");
    }

    /// #993: a missing object is unusable data (nodata, negatively cached),
    /// unlike a deadline.
    #[test]
    fn moment_missing_object_is_known_bad_nodata() {
        let (source, _, volume) = remote_fixture();
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let missing = unique_file_id();
        let sweep = &volume.sweeps[0];
        let moment = &sweep.moments[0];
        assert!(pix
            .moment(&missing, &volume, moment, sweep.nrays, sweep.nbins)
            .unwrap()
            .is_none());
        let cache_id = pixel_cache_id(&source, &missing, None);
        assert!(pixel_cache().is_known_bad(&cache_id, &moment.dataset_path));
    }

    /// The committed DMI composite padded to 4 MiB as a one-moment volume,
    /// with the spans a scan records ([`crate::layout::probe`], #1047): the
    /// moment's ranges are then a small part of the file, as in a real
    /// volume. Returns the bytes, the volume, and the whole-file decode.
    fn ranged_volume() -> (Bytes, PolarVolume, RawPixels) {
        use crate::layout::tests::{one_moment_volume, padded, COMP, COMP_DATA};
        let bytes = padded(COMP, 4 << 20);
        let mut volume = one_moment_volume(&bytes, COMP_DATA);
        assert_eq!(crate::layout::probe(&bytes, &mut volume), 1);
        let sweep = &volume.sweeps[0];
        let whole =
            crate::pvol::read_moment_pixels(&bytes, COMP_DATA, sweep.nrays, sweep.nbins).unwrap();
        (bytes, volume, whole)
    }

    /// `bytes` under a fresh key of a GET-counting in-memory remote source.
    fn counted_remote(bytes: &Bytes) -> (Arc<Source>, String, Arc<CountingStore>) {
        use ds_storage::object_store::{ObjectStoreExt, PutPayload};
        let key = unique_file_id();
        let inner = ds_storage::object_store::memory::InMemory::new();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(inner.put(
                &ds_storage::object_store::path::Path::from(key.as_str()),
                PutPayload::from(bytes.clone()),
            ))
            .unwrap();
        let counted = CountingStore::new(Arc::new(inner));
        let source = Source::Remote {
            store: ds_storage::DataStore::new(counted.clone()),
            endpoint: "https://s3.example.com".to_string(),
            bucket: "range-read-test".to_string(),
            prefix_pattern: "%Y/".to_string(),
            time_window: None,
        };
        (Arc::new(source), key, counted)
    }

    fn bytes_read(source: &Source) -> u64 {
        match source {
            Source::Remote { store, .. } => store.bytes_read(),
            Source::Local { .. } => unreachable!("a remote source"),
        }
    }

    /// #1047: a cold miss on a moment with recorded spans reads only their
    /// byte ranges, one GET per range and no whole-file GET, and decodes the
    /// whole-file pixels bit for bit; from a request worker (no handle) and
    /// from a blocking-pool worker (explicit handle) alike.
    #[test]
    fn cold_miss_reads_only_the_moments_byte_ranges() {
        use crate::layout::tests::same_pixels;
        let (bytes, volume, whole) = ranged_volume();
        let volume = Arc::new(volume);
        let moment = &volume.sweeps[0].moments[0];
        let plan = ReadPlan::new(&volume, [moment]).expect("a plan");
        assert!(plan.bytes() * 50 < bytes.len() as u64, "{plan:?}");

        let (source, key, store) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let (nrays, nbins) = (volume.sweeps[0].nrays, volume.sweeps[0].nbins);
        let raw = pix
            .moment_with(&key, &volume, moment, nrays, nbins, None)
            .unwrap()
            .expect("decoded from its ranges");
        assert!(same_pixels(&raw, &whole));
        assert_eq!(store.gets(&key), plan.ranges().len());
        assert_eq!(bytes_read(&source), plan.bytes());
        assert_eq!(file_fetches::count(&key), 0, "no whole-file read");
        assert_eq!(file_fetches::ranged(&key), 1);
        pix.moment_with(&key, &volume, moment, nrays, nbins, None)
            .unwrap()
            .expect("a cache hit");
        assert_eq!(store.gets(&key), plan.ranges().len(), "a hit reads nothing");

        let (source, key, store) = counted_remote(&bytes);
        let runtime = query_runtime();
        let handle = runtime.handle().clone();
        let (blocking_source, blocking_key, blocking_volume) =
            (source.clone(), key.clone(), volume.clone());
        let raw = runtime
            .block_on(runtime.spawn_blocking(move || {
                let pix = Pixels {
                    moments: None,
                    source: &blocking_source,
                    handle: Some(&handle),
                };
                let moment = &blocking_volume.sweeps[0].moments[0];
                pix.moment_with(&blocking_key, &blocking_volume, moment, nrays, nbins, None)
            }))
            .unwrap()
            .unwrap()
            .expect("decoded from its ranges");
        assert!(same_pixels(&raw, &whole));
        assert_eq!(store.gets(&key), plan.ranges().len());
        assert_eq!(file_fetches::count(&key), 0);
    }

    /// #1047 keeps #993: a ranged miss on a missing object is unusable data
    /// (nodata, known bad, no whole-file retry), and one cut off by the
    /// deadline is the request's error, marks nothing bad, and a retry reads.
    #[test]
    fn ranged_miss_is_classified_as_the_whole_file_read() {
        let (bytes, volume, _) = ranged_volume();
        let (source, key, _) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let sweep = &volume.sweeps[0];
        let moment = &sweep.moments[0];

        let missing = unique_file_id();
        assert!(pix
            .moment(&missing, &volume, moment, sweep.nrays, sweep.nbins)
            .unwrap()
            .is_none());
        let missing_id = pixel_cache_id(&source, &missing, None);
        assert!(pixel_cache().is_known_bad(&missing_id, &moment.dataset_path));
        assert_eq!(file_fetches::ranged(&missing), 1);
        assert_eq!(file_fetches::count(&missing), 0);

        {
            let _deadline = expired_deadline();
            let result = pix.moment(&key, &volume, moment, sweep.nrays, sweep.nbins);
            assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        }
        let cache_id = pixel_cache_id(&source, &key, None);
        assert!(!pixel_cache().is_known_bad(&cache_id, &moment.dataset_path));
        assert!(pix
            .moment(&key, &volume, moment, sweep.nrays, sweep.nbins)
            .unwrap()
            .is_some());
        assert_eq!(file_fetches::count(&key), 0);
    }

    /// #1047: a miss with no usable plan reads the whole file, and so does
    /// one whose ranged decode reads outside the fetched ranges, or whose
    /// local file no longer has the probed length; the pixels are the same
    /// and nothing is marked bad.
    #[test]
    fn misses_without_a_usable_plan_read_the_whole_file() {
        use crate::layout::tests::{same_pixels, truncate_last_span};
        let dir = tempfile::tempdir().unwrap();
        let pix = test_pixels();
        let cold_miss = |path: &std::path::Path, volume: &PolarVolume| {
            let file_id = path.to_str().unwrap().to_owned();
            let sweep = &volume.sweeps[0];
            let raw = pix
                .moment_with(
                    &file_id,
                    volume,
                    &sweep.moments[0],
                    sweep.nrays,
                    sweep.nbins,
                    None,
                )
                .unwrap()
                .expect("decoded");
            let ranged = file_fetches::ranged(&file_id);
            let whole = file_fetches::count(&file_id);
            assert!(!pixel_cache().is_known_bad(&file_id, &sweep.moments[0].dataset_path));
            (raw, ranged, whole)
        };

        // Contiguous storage: no spans, no ranged read.
        let cold_batch = include_bytes!("../../../testdata/pvol-cold-batch.h5");
        let mut contiguous =
            crate::pvol::read_polar_volume(&Bytes::from_static(cold_batch)).unwrap();
        crate::layout::probe(&Bytes::from_static(cold_batch), &mut contiguous);
        let path = dir.path().join("contiguous.h5");
        std::fs::write(&path, cold_batch).unwrap();
        let (_, ranged, whole) = cold_miss(&path, &contiguous);
        assert_eq!((ranged, whole), (0, 1));

        // The decode reads past its spans: a miss, then the whole file.
        let (bytes, mut volume, expected) = ranged_volume();
        truncate_last_span(&mut volume.sweeps[0].moments[0]);
        let path = dir.path().join("missed.h5");
        std::fs::write(&path, &bytes).unwrap();
        let (raw, ranged, whole) = cold_miss(&path, &volume);
        assert!(same_pixels(&raw, &expected));
        assert_eq!((ranged, whole), (1, 1));

        // The file grew since the scan: its length is checked, not trusted.
        let (bytes, volume, expected) = ranged_volume();
        let path = dir.path().join("grown.h5");
        std::fs::write(&path, [&bytes[..], b"more"].concat()).unwrap();
        let (raw, ranged, whole) = cold_miss(&path, &volume);
        assert!(same_pixels(&raw, &expected));
        assert_eq!((ranged, whole), (1, 1));
    }

    /// #1047: a batch (an EDR walk's prefetch, the 3D read) reads its missing
    /// moments' byte ranges when they have a plan, and the whole file when
    /// one has no spans; a moment that does not decode is left out either
    /// way.
    #[test]
    fn a_batch_reads_byte_ranges_or_the_whole_file() {
        use crate::layout::tests::same_pixels;
        let (bytes, volume, whole) = ranged_volume();
        let (source, key, store) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let quantity = volume.sweeps[0].moments[0].quantity.clone();
        let plan = ReadPlan::new(&volume, &volume.sweeps[0].moments).unwrap();
        let moments = pix.volume_moments(&volume, &key, &quantity).unwrap();
        let path = &volume.sweeps[0].moments[0].dataset_path;
        assert!(same_pixels(&moments[path], &whole));
        assert_eq!(store.gets(&key), plan.ranges().len());
        assert_eq!(
            (file_fetches::ranged(&key), file_fetches::count(&key)),
            (1, 0)
        );

        // A second sweep with no spans (and no dataset) takes the batch to
        // the whole file.
        let mut mixed = volume.clone();
        let mut absent = mixed.sweeps[0].clone();
        absent.elangle = 1.5;
        absent.moments[0].dataset_path = "/dataset9/data1/data".into();
        absent.moments[0].spans = None;
        mixed.sweeps.push(absent);
        let (source, key, _) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let moments = pix.volume_moments(&mixed, &key, &quantity).unwrap();
        assert_eq!(moments.len(), 1, "the absent dataset is left out");
        assert!(same_pixels(&moments[path], &whole));
        assert_eq!(
            (file_fetches::ranged(&key), file_fetches::count(&key)),
            (0, 1)
        );
    }

    /// #1047 on the local radar fixtures (not committed; each skips when
    /// absent): the scan records spans for every moment of the FMI, SMHI and
    /// DMI volumes; each moment decodes from exactly its recorded reads, and
    /// from its plan when it has one, bit for bit as from the whole file; and
    /// a cold miss on the base sweep's default quantity reads a small part
    /// of the file. Run with `--nocapture` for the bytes read per fixture.
    #[test]
    fn fixture_volumes_decode_identically_from_their_byte_ranges() {
        use crate::layout::tests::{decode_planned, decode_planned_batch, exact_plan, same_pixels};
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata");
        let mut found = 0;
        for dir in [
            "radar-fmi-pvol",
            "radar-smhi-pvol",
            "radar-dmi-pvol",
            "radar-fmi-vihti-h5",
        ] {
            let Some(path) = std::fs::read_dir(root.join(dir)).ok().and_then(|entries| {
                let mut paths: Vec<_> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
                paths.sort();
                paths
                    .into_iter()
                    .find(|p| p.extension().is_some_and(|e| e == "h5"))
            }) else {
                eprintln!("skipping {dir}: fixture absent");
                continue;
            };
            found += 1;
            let file_id = path.to_str().unwrap().to_owned();
            let bytes = Bytes::from(std::fs::read(&path).unwrap());
            let cache = Mutex::new(HashMap::new());
            let version = ObjectVersion::sized(bytes.len() as u64);
            let volume = parse_and_cache("fixture", &file_id, &version, 0, &bytes, &cache).unwrap();
            let mut planned = 0;
            for sweep in &volume.sweeps {
                for moment in &sweep.moments {
                    let path = moment.dataset_path.as_str();
                    assert!(moment.spans.is_some(), "{file_id}: {path} has no spans");
                    let whole =
                        crate::pvol::read_moment_pixels(&bytes, path, sweep.nrays, sweep.nbins)
                            .unwrap();
                    let exact = exact_plan(&bytes, path).unwrap();
                    let (raw, missed) =
                        decode_planned(&bytes, &exact, path, sweep.nrays, sweep.nbins);
                    assert!(!missed, "{file_id}: {path} read outside its recorded reads");
                    assert!(same_pixels(&raw.unwrap(), &whole), "{file_id}: {path}");
                    if let Some(plan) = ReadPlan::new(&volume, [moment]) {
                        planned += 1;
                        let (raw, missed) =
                            decode_planned(&bytes, &plan, path, sweep.nrays, sweep.nbins);
                        assert!(!missed && same_pixels(&raw.unwrap(), &whole), "{path}");
                    }
                }
            }

            // The base sweep's moments in one open, as an EDR profile's
            // batch reads them, when they fit a plan.
            let base = &volume.sweeps[0];
            if let Some(plan) = ReadPlan::new(&volume, &base.moments) {
                let requests: Vec<_> = base
                    .moments
                    .iter()
                    .map(|m| (m.dataset_path.as_str(), base.nrays, base.nbins))
                    .collect();
                let (decoded, missed) = decode_planned_batch(&bytes, &plan, &requests);
                assert!(!missed, "{dir}: the base sweep batch read outside its plan");
                assert_eq!(decoded.len(), requests.len());
                for (path, raw) in decoded {
                    let whole =
                        crate::pvol::read_moment_pixels(&bytes, &path, base.nrays, base.nbins)
                            .unwrap();
                    assert!(same_pixels(&raw, &whole), "{dir}: batch {path}");
                }
            }

            let quantities: Vec<String> = {
                let mut q: Vec<_> = volume.sweeps[0]
                    .moments
                    .iter()
                    .map(|m| m.quantity.clone())
                    .collect();
                q.sort();
                q
            };
            let quantity = default_quantity_of(&quantities).unwrap();
            let base = &volume.sweeps[0];
            let moment = base
                .moments
                .iter()
                .find(|m| m.quantity == quantity)
                .unwrap();
            let raw = test_pixels()
                .moment_with(&file_id, &volume, moment, base.nrays, base.nbins, None)
                .unwrap()
                .expect("the base sweep decodes");
            assert_eq!(raw.shape(), (base.nrays, base.nbins));
            let read = file_fetches::ranged_bytes(&file_id) as u64;
            let ranges = ReadPlan::new(&volume, [moment]).map_or(0, |p| p.ranges().len());
            eprintln!(
                "{dir}: cold {quantity} base-sweep miss read {read} of {} bytes ({:.2} %) \
                 in {ranges} ranges; {planned} of {} moments have a plan alone",
                bytes.len(),
                100.0 * read as f64 / bytes.len() as f64,
                volume.sweeps.iter().map(|s| s.moments.len()).sum::<usize>(),
            );
            assert_eq!(
                file_fetches::count(&file_id),
                0,
                "{dir}: no whole-file read"
            );
            assert!(read * 20 < bytes.len() as u64, "{dir}: {read} bytes");
        }
        if found == 0 {
            eprintln!("skipping fixture_volumes_decode_identically_from_their_byte_ranges");
        }
    }

    /// #993: any storage failure other than a missing object is retryable:
    /// it surfaces as 503 (`ResourceExhausted`), never as nodata, and the
    /// detail stays in the log.
    #[test]
    fn storage_failures_classify_as_retryable() {
        for (err, want_deadline) in [
            (DataServerError::DeadlineExceeded, true),
            (DataServerError::ResourceExhausted, false),
            (DataServerError::Storage("HTTP 503 SlowDown".into()), false),
            (
                DataServerError::Io(std::io::Error::other("connection reset")),
                false,
            ),
        ] {
            match PixelReadError::from_storage("k", err) {
                PixelReadError::Abort(DataServerError::DeadlineExceeded) => assert!(want_deadline),
                PixelReadError::Abort(DataServerError::ResourceExhausted) => {
                    assert!(!want_deadline)
                }
                other => panic!("expected a retryable abort, got {other:?}"),
            }
        }
    }

    /// #993: a map render whose pixel read hits the deadline fails (503)
    /// instead of returning an empty tile the tile caches would keep.
    #[test]
    fn polar_sample_deadline_fails_the_render() {
        let (source, key, volume) = remote_fixture();
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let quantity = volume.sweeps[0].moments[0].quantity.clone();
        let (lon, lat) = (volume.site.lon, volume.site.lat);
        let bbox = [lon - 0.5, lat - 0.5, lon + 0.5, lat + 0.5];
        let render = || {
            polar_sample(
                &volume,
                &key,
                pix,
                &quantity,
                bbox,
                8,
                8,
                &OutputCrs::Wgs84,
                None,
                ResamplingMethod::Nearest,
            )
        };
        {
            let _deadline = expired_deadline();
            assert!(matches!(render(), Err(DataServerError::DeadlineExceeded)));
        }
        let cache_id = pixel_cache_id(&source, &key, None);
        let path = &volume.sweeps[0].moments[0].dataset_path;
        assert!(!pixel_cache().is_known_bad(&cache_id, path));
        render().expect("the retry renders");
        assert!(
            pixel_cache().capacity() == 0 || pixel_cache().contains(&cache_id, path),
            "the retry read the moment"
        );
    }

    /// Remote site volumes nothing has read yet: each sample is a fetch.
    fn unread_remote_volumes(n: usize) -> (Source, Vec<VolumeEntry>) {
        let source = dummy_remote("deadline-walk");
        let volumes = (0..n)
            .map(|i| {
                let mut volume = synthetic_volume(25.0, 60.0);
                volume.time = Utc::now() - chrono::Duration::minutes(5 * (n - i) as i64);
                VolumeEntry {
                    id: unique_file_id(),
                    volume: Arc::new(volume),
                }
            })
            .collect();
        (source, volumes)
    }

    fn assert_none_marked_bad(source: &Source, volumes: &[VolumeEntry]) {
        for e in volumes {
            let cache_id = pixel_cache_id(source, &e.id, None);
            for s in &e.volume.sweeps {
                for m in &s.moments {
                    assert!(
                        !pixel_cache().is_known_bad(&cache_id, &m.dataset_path),
                        "`{}` of `{}` was marked bad",
                        m.dataset_path,
                        e.id
                    );
                }
            }
        }
    }

    /// #993: the cross-section walk returns the deadline (504) instead of
    /// answering empty sections and marking every remaining sweep bad.
    #[test]
    fn trajectory_deadline_stops_the_walk_without_marking_sweeps_bad() {
        let (source, volumes) = unread_remote_volumes(3);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let path = vec![(25.0, 60.0), (25.2, 60.0)];
        {
            let _deadline = expired_deadline();
            let result = site_trajectory(&volumes, pix, &path, None, None, None, None);
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "got {:?}",
                result.map(|_| ())
            );
            // The section itself propagates a read cut off by the deadline.
            let section = volume_section(
                &volumes[0],
                pix,
                &path,
                &[0.0, 500.0],
                &["DBZH".to_string()],
                (0.0, 1.0),
                None,
            );
            assert!(matches!(section, Err(DataServerError::DeadlineExceeded)));
        }
        assert_none_marked_bad(&source, &volumes);
    }

    /// #993: position queries (time series at a level, and profiles) return
    /// the deadline instead of nulls with the sweeps marked bad.
    #[test]
    fn position_deadline_is_an_error_without_marking_sweeps_bad() {
        let (source, volumes) = unread_remote_volumes(3);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let (lon, lat) = (25.1, 60.0);
        let _deadline = expired_deadline();
        for levels in [Some(&[0.5][..]), None] {
            let result = site_coverages(&volumes, pix, lon, lat, None, None, levels);
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "levels {levels:?}: got {:?}",
                result.map(|c| c.len())
            );
        }
        let series = level_series(
            &volumes.iter().collect::<Vec<_>>(),
            pix,
            lon,
            lat,
            &[0.5],
            &["DBZH".to_string()],
            &volumes.iter().map(|e| e.volume.time).collect::<Vec<_>>(),
        );
        assert!(matches!(series, Err(DataServerError::DeadlineExceeded)));
        let profile = volume_profile(&volumes[0], pix, lon, lat, &["DBZH".to_string()]);
        assert!(matches!(profile, Err(DataServerError::DeadlineExceeded)));
        assert_none_marked_bad(&source, &volumes);
    }

    /// Per-GET delay of the read-ahead tests (#999): what makes a walk's
    /// round trips visible in its wall time.
    const READ_DELAY: Duration = Duration::from_millis(200);

    /// The cold-batch fixture (sweeps at 0.5° and 1.0°, each with DBZH and
    /// VRAD; every gate a value out to 8 km).
    const COLD_BATCH: &[u8] = include_bytes!("../../../testdata/pvol-cold-batch.h5");

    /// [`counted_remote_volumes`] without the store's counts.
    fn throttled_remote_volumes(
        n: usize,
        delay: Duration,
        missing: Option<usize>,
    ) -> (Arc<Source>, Arc<Vec<VolumeEntry>>) {
        let (source, volumes, _) = counted_remote_volumes(n, delay, missing);
        (source, volumes)
    }

    /// An object store that counts the GETs of each key it is asked for
    /// (#1127), and fails the first GET of each key in `fail_first` once
    /// the store under it has answered: the read then takes its full time.
    /// A key in `forbidden` is refused as S3 refuses a key these
    /// credentials may not read, a 403 (#1046).
    #[derive(Debug)]
    struct CountingStore {
        inner: Arc<dyn ds_storage::object_store::ObjectStore>,
        gets: Mutex<HashMap<String, usize>>,
        fail_first: Mutex<std::collections::HashSet<String>>,
        forbidden: Mutex<std::collections::HashSet<String>>,
        /// Prefixes whose LIST fails (#1398).
        failing_lists: Mutex<std::collections::HashSet<String>>,
        /// The keys with a GET in flight, with how many, and the most keys
        /// there were at once.
        in_flight: Mutex<(HashMap<String, usize>, usize)>,
        /// Set by [`CountingStore::hold_rounds`].
        rounds: std::sync::OnceLock<Rounds>,
    }

    /// See [`CountingStore::hold_rounds`].
    #[derive(Debug)]
    struct Rounds {
        keys: usize,
        size: usize,
        /// The keys asked for so far, in order; watched, so a held GET wakes.
        asked: tokio::sync::watch::Sender<Vec<String>>,
        /// Set once a round stayed incomplete: nothing is held any more.
        broken: std::sync::atomic::AtomicBool,
    }

    impl Rounds {
        /// Wait until the round of `key` is complete.
        async fn join(&self, key: &str) {
            use std::sync::atomic::Ordering;
            let mut asked = self.asked.subscribe();
            self.asked.send_if_modified(|asked| {
                let new = !asked.iter().any(|k| k == key);
                if new {
                    asked.push(key.to_string());
                }
                new
            });
            let nth = asked.borrow().iter().position(|k| k == key).unwrap();
            let complete = ((nth / self.size + 1) * self.size).min(self.keys);
            if self.broken.load(Ordering::SeqCst) {
                return;
            }
            // Only a walk that does not overlap its downloads waits this
            // long, and its test then fails on `rounds_completed`.
            let whole = asked.wait_for(|asked| asked.len() >= complete);
            if tokio::time::timeout(Duration::from_secs(20), whole)
                .await
                .is_err()
            {
                self.broken.store(true, Ordering::SeqCst);
            }
        }
    }

    /// A GET counted in [`CountingStore::in_flight`] until dropped.
    struct InFlight<'a>(&'a CountingStore, String);

    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            let mut in_flight = self.0.in_flight.lock().unwrap();
            let count = in_flight.0.get_mut(&self.1).unwrap();
            *count -= 1;
            if *count == 0 {
                in_flight.0.remove(&self.1);
            }
        }
    }

    impl CountingStore {
        fn new(inner: Arc<dyn ds_storage::object_store::ObjectStore>) -> Arc<Self> {
            Arc::new(Self {
                inner,
                gets: Mutex::default(),
                fail_first: Mutex::default(),
                forbidden: Mutex::default(),
                failing_lists: Mutex::default(),
                in_flight: Mutex::default(),
                rounds: std::sync::OnceLock::new(),
            })
        }

        /// Hold the first GET of each of the `keys` files a walk reads until
        /// `size` of them, or the last ones left, are asked for: the first
        /// `size` together, then the next `size`. A walk then completes its
        /// rounds only if it has that many files in flight at once, however
        /// slow the machine is.
        fn hold_rounds(&self, keys: usize, size: usize) {
            let rounds = Rounds {
                keys,
                size,
                asked: tokio::sync::watch::Sender::new(Vec::new()),
                broken: std::sync::atomic::AtomicBool::new(false),
            };
            self.rounds.set(rounds).expect("held once");
        }

        /// Whether every round [`Self::hold_rounds`] held was completed.
        fn rounds_completed(&self) -> bool {
            let rounds = self.rounds.get().expect("rounds are held");
            rounds.asked.borrow().len() == rounds.keys
                && !rounds.broken.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// The most files that had a GET in flight at once.
        fn most_in_flight(&self) -> usize {
            self.in_flight.lock().unwrap().1
        }

        fn enter(&self, key: &str) -> InFlight<'_> {
            let mut in_flight = self.in_flight.lock().unwrap();
            *in_flight.0.entry(key.to_string()).or_default() += 1;
            in_flight.1 = in_flight.1.max(in_flight.0.len());
            InFlight(self, key.to_string())
        }

        /// The GETs of the volume file `file_id` so far.
        fn gets(&self, file_id: &str) -> usize {
            let key = ds_storage::object_store::path::Path::from(file_id).to_string();
            self.gets.lock().unwrap().get(&key).copied().unwrap_or(0)
        }

        /// Fail the next GET of the volume file `file_id`.
        fn fail_next(&self, file_id: &str) {
            let key = ds_storage::object_store::path::Path::from(file_id).to_string();
            self.fail_first.lock().unwrap().insert(key);
        }

        /// Refuse every GET of the volume file `file_id` with a 403, or stop.
        fn forbid(&self, file_id: &str, forbidden: bool) {
            let key = ds_storage::object_store::path::Path::from(file_id).to_string();
            let mut keys = self.forbidden.lock().unwrap();
            match forbidden {
                true => keys.insert(key),
                false => keys.remove(&key),
            };
        }
    }

    impl std::fmt::Display for CountingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "CountingStore({})", self.inner)
        }
    }

    #[async_trait::async_trait]
    impl ds_storage::object_store::ObjectStore for CountingStore {
        async fn put_opts(
            &self,
            location: &ds_storage::object_store::path::Path,
            payload: ds_storage::object_store::PutPayload,
            options: ds_storage::object_store::PutOptions,
        ) -> ds_storage::object_store::Result<ds_storage::object_store::PutResult> {
            self.inner.put_opts(location, payload, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ds_storage::object_store::path::Path,
            options: ds_storage::object_store::PutMultipartOptions,
        ) -> ds_storage::object_store::Result<Box<dyn ds_storage::object_store::MultipartUpload>>
        {
            self.inner.put_multipart_opts(location, options).await
        }

        async fn get_opts(
            &self,
            location: &ds_storage::object_store::path::Path,
            options: ds_storage::object_store::GetOptions,
        ) -> ds_storage::object_store::Result<ds_storage::object_store::GetResult> {
            let key = location.to_string();
            *self.gets.lock().unwrap().entry(key.clone()).or_default() += 1;
            if self.forbidden.lock().unwrap().contains(&key) {
                return Err(ds_storage::object_store::Error::PermissionDenied {
                    path: key,
                    source: "Access Denied".into(),
                });
            }
            let _in_flight = self.enter(&key);
            if let Some(rounds) = self.rounds.get() {
                rounds.join(&key).await;
            }
            let result = self.inner.get_opts(location, options).await;
            if self.fail_first.lock().unwrap().remove(&key) {
                return Err(ds_storage::object_store::Error::Generic {
                    store: "CountingStore",
                    source: "server unavailable".into(),
                });
            }
            result
        }

        fn delete_stream(
            &self,
            locations: futures::stream::BoxStream<
                'static,
                ds_storage::object_store::Result<ds_storage::object_store::path::Path>,
            >,
        ) -> futures::stream::BoxStream<
            'static,
            ds_storage::object_store::Result<ds_storage::object_store::path::Path>,
        > {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ds_storage::object_store::path::Path>,
        ) -> futures::stream::BoxStream<
            'static,
            ds_storage::object_store::Result<ds_storage::object_store::ObjectMeta>,
        > {
            use futures::StreamExt;
            let failing = prefix
                .is_some_and(|prefix| self.failing_lists.lock().unwrap().contains(prefix.as_ref()));
            if failing {
                return futures::stream::once(async {
                    Err(ds_storage::object_store::Error::Generic {
                        store: "CountingStore",
                        source: "server unavailable".into(),
                    })
                })
                .boxed();
            }
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ds_storage::object_store::path::Path>,
        ) -> ds_storage::object_store::Result<ds_storage::object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ds_storage::object_store::path::Path,
            to: &ds_storage::object_store::path::Path,
            options: ds_storage::object_store::CopyOptions,
        ) -> ds_storage::object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// A remote source whose every GET first waits `delay` (object_store's
    /// `ThrottledStore` over an in-memory store) and is counted above that
    /// ([`CountingStore`]), and `n` catalog entries five minutes apart, each
    /// the cold-batch fixture under a key of its own. The entry at `missing`
    /// is catalogued but absent from the store.
    fn counted_remote_volumes(
        n: usize,
        delay: Duration,
        missing: Option<usize>,
    ) -> (Arc<Source>, Arc<Vec<VolumeEntry>>, Arc<CountingStore>) {
        let bytes = Bytes::from_static(COLD_BATCH);
        let volume = crate::pvol::read_polar_volume(&bytes).unwrap();
        counted_remote_copies(&bytes, &volume, n, delay, missing)
    }

    /// [`counted_remote_volumes`] of the file `bytes`, parsed as `volume`.
    fn counted_remote_copies(
        bytes: &Bytes,
        volume: &PolarVolume,
        n: usize,
        delay: Duration,
        missing: Option<usize>,
    ) -> (Arc<Source>, Arc<Vec<VolumeEntry>>, Arc<CountingStore>) {
        use ds_storage::object_store::throttle::{ThrottleConfig, ThrottledStore};
        use ds_storage::object_store::{ObjectStoreExt, PutPayload};
        let inner = ds_storage::object_store::memory::InMemory::new();
        let put = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let volumes = (0..n)
            .map(|i| {
                let id = unique_file_id();
                if missing != Some(i) {
                    let key = ds_storage::object_store::path::Path::from(id.as_str());
                    put.block_on(inner.put(&key, PutPayload::from(bytes.clone())))
                        .unwrap();
                }
                let mut volume = volume.clone();
                volume.time += chrono::Duration::minutes(5 * i as i64);
                VolumeEntry {
                    id,
                    volume: Arc::new(volume),
                }
            })
            .collect();
        let config = ThrottleConfig {
            wait_get_per_call: delay,
            ..ThrottleConfig::default()
        };
        let counted = CountingStore::new(Arc::new(ThrottledStore::new(inner, config)));
        let source = Source::Remote {
            store: ds_storage::DataStore::new(counted.clone()),
            endpoint: "https://s3.example.com".to_string(),
            bucket: "read-ahead-test".to_string(),
            prefix_pattern: "%Y/".to_string(),
            time_window: None,
        };
        (Arc::new(source), Arc::new(volumes), counted)
    }

    /// A multi-thread runtime standing in for the query runtime (#1103).
    fn query_runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> =
            std::sync::LazyLock::new(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap()
            });
        &RUNTIME
    }

    /// The EDR walks over several volumes (#999).
    #[derive(Debug, Clone, Copy)]
    enum Walk {
        /// Position at two levels: `level_series`.
        Series,
        /// Position without `z`: a profile per volume.
        Profiles,
        /// A trajectory: a cross-section per volume.
        Section,
    }

    /// Run `walk` over `volumes` under `deadline` as the per-site view runs
    /// it: series and profiles (position, area, locations) on a query
    /// runtime worker with no handle, the section (trajectory) on the
    /// runtime's blocking pool with the explicit one. With no `runtime` it
    /// runs on this thread, outside any runtime: the sequential walk.
    fn run_walk(
        walk: Walk,
        source: Arc<Source>,
        volumes: Arc<Vec<VolumeEntry>>,
        runtime: Option<&tokio::runtime::Runtime>,
        deadline: Option<std::time::Instant>,
    ) -> Result<Vec<QueryResult>, DataServerError> {
        let run = move |handle: Option<&tokio::runtime::Handle>| {
            let _deadline = ds_core::deadline::enter(deadline);
            let pix = Pixels {
                moments: None,
                source: &source,
                handle,
            };
            let (lon, lat) = east_of_fixture_site(2_500.0);
            match walk {
                Walk::Series => {
                    site_coverages(&volumes, pix, lon, lat, None, None, Some(&[0.5, 1.0]))
                }
                Walk::Profiles => site_coverages(&volumes, pix, lon, lat, None, None, None),
                Walk::Section => {
                    let path = [(24.5, 60.3), east_of_fixture_site(6_000.0)];
                    site_trajectory(&volumes, pix, &path, None, None, None, None).map(|section| {
                        match section {
                            CoverageResponse::Single(coverage) => vec![coverage],
                            CoverageResponse::Collection(coverages) => coverages,
                        }
                    })
                }
            }
        };
        match (runtime, walk) {
            (None, _) => run(None),
            (Some(runtime), Walk::Section) => runtime
                .block_on(
                    runtime.spawn_blocking(move || run(Some(&tokio::runtime::Handle::current()))),
                )
                .unwrap(),
            (Some(runtime), _) => runtime
                .block_on(runtime.spawn(async move { run(None) }))
                .unwrap(),
        }
    }

    /// `results` in a form two walks can be compared by: each coverage's
    /// domain, ranges and parameters, the maps sorted.
    fn fingerprint(results: &[QueryResult]) -> Vec<String> {
        results
            .iter()
            .map(|r| {
                let ranges: std::collections::BTreeMap<_, _> = r.ranges.iter().collect();
                let parameters: std::collections::BTreeMap<_, _> = r
                    .parameters
                    .iter()
                    .map(|(k, v)| (k, format!("{v:?}")))
                    .collect();
                format!("{:?} {ranges:?} {parameters:?}", r.domain)
            })
            .collect()
    }

    /// #999: a walk over V cold remote volumes downloads them concurrently,
    /// at most `MAX_WALK_VOLUMES_IN_FLIGHT` (four) at a time, and each file
    /// is downloaded exactly once, ahead of the walk reaching it. For level
    /// series and profiles on a query runtime worker and cross-sections on
    /// its blocking pool. The store holds the downloads until four are in
    /// flight, round after round, so the walk completes the rounds only by
    /// overlapping them, and counts the most in flight at once: a fifth
    /// would start while [`READ_DELAY`] keeps the four in flight.
    #[test]
    fn walks_download_volumes_concurrently_at_most_four_at_once() {
        let n: usize = 17;
        for walk in [Walk::Series, Walk::Profiles, Walk::Section] {
            let (source, volumes, counted) = counted_remote_volumes(n, READ_DELAY, None);
            counted.hold_rounds(n, MAX_WALK_VOLUMES_IN_FLIGHT);
            let results = run_walk(
                walk,
                source.clone(),
                volumes.clone(),
                Some(query_runtime()),
                None,
            )
            .unwrap_or_else(|e| panic!("{walk:?}: {e}"));
            let coverages = match walk {
                Walk::Series => 2,
                Walk::Profiles | Walk::Section => n,
            };
            assert_eq!(results.len(), coverages, "{walk:?}");
            assert!(
                counted.rounds_completed(),
                "{walk:?}: the downloads did not overlap"
            );
            assert_eq!(
                counted.most_in_flight(),
                MAX_WALK_VOLUMES_IN_FLIGHT,
                "{walk:?}: volumes in flight at once"
            );
            for e in volumes.iter() {
                assert_eq!(file_fetches::count(&e.id), 1, "{walk:?}: `{}`", e.id);
                assert_eq!(file_fetches::ahead(&e.id), 1, "{walk:?}: `{}`", e.id);
            }
            let Source::Remote { store, .. } = &*source else {
                unreachable!("a remote source")
            };
            assert_eq!(
                store.bytes_read(),
                (n * COLD_BATCH.len()) as u64,
                "{walk:?}: one whole-file GET per volume at the store"
            );
        }
    }

    /// #999: a walk that reads ahead answers exactly what the sequential
    /// walk answers, a volume whose object is missing included: nodata
    /// there, and its moments negatively cached, as before (#993/#996).
    #[test]
    fn read_ahead_walks_answer_as_the_sequential_walk() {
        let n = 6;
        let missing = 2;
        for walk in [Walk::Series, Walk::Profiles, Walk::Section] {
            let run = |runtime| {
                let (source, volumes) = throttled_remote_volumes(n, Duration::ZERO, Some(missing));
                let results = run_walk(walk, source.clone(), volumes.clone(), runtime, None)
                    .unwrap_or_else(|e| panic!("{walk:?}: {e}"));
                let gone = &volumes[missing];
                let cache_id = pixel_cache_id(&source, &gone.id, None);
                let path = &gone.volume.sweeps[0].moments[0].dataset_path;
                assert!(
                    pixel_cache().is_known_bad(&cache_id, path),
                    "{walk:?}: the missing volume is unusable data"
                );
                let ahead: Vec<_> = volumes.iter().map(|e| file_fetches::ahead(&e.id)).collect();
                (fingerprint(&results), ahead)
            };
            let (sequential, sequential_ahead) = run(None);
            let (concurrent, concurrent_ahead) = run(Some(query_runtime()));
            assert_eq!(sequential_ahead, vec![0; n], "{walk:?}: read as it went");
            assert_eq!(
                concurrent_ahead,
                vec![1; n],
                "{walk:?}: every file read ahead"
            );
            assert_eq!(concurrent, sequential, "{walk:?}");
        }
    }

    /// #999: the request deadline still stops a walk that reads ahead, both
    /// one already past and one that passes while downloads are in flight.
    /// The walk returns the deadline, starts no download after it and marks
    /// nothing bad.
    #[test]
    fn read_ahead_walk_stops_at_the_deadline() {
        for walk in [Walk::Series, Walk::Profiles, Walk::Section] {
            let (source, volumes) = throttled_remote_volumes(12, READ_DELAY, None);
            let result = run_walk(
                walk,
                source.clone(),
                volumes.clone(),
                Some(query_runtime()),
                Some(std::time::Instant::now()),
            );
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "{walk:?}: got {:?}",
                result.map(|r| r.len())
            );
            assert!(volumes.iter().all(|e| file_fetches::count(&e.id) == 0));

            // Halfway through the second round of downloads: the third
            // round would start only after the second's first download.
            let deadline = std::time::Instant::now() + READ_DELAY * 3 / 2;
            let result = run_walk(
                walk,
                source.clone(),
                volumes.clone(),
                Some(query_runtime()),
                Some(deadline),
            );
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "{walk:?}: got {:?}",
                result.map(|r| r.len())
            );
            for e in &volumes[8..] {
                assert_eq!(file_fetches::count(&e.id), 0, "{walk:?}: `{}`", e.id);
            }
            assert_none_marked_bad(&source, &volumes);
        }
    }

    /// Decoded size of every moment of `volume` at [`sweep_bytes`]: what a
    /// cold profile of all its quantities reserves for its arrays (#1041).
    fn all_arrays_bytes(volume: &PolarVolume) -> u64 {
        volume
            .sweeps
            .iter()
            .map(|s| s.moments.len() as u64 * sweep_bytes(s.nrays, s.nbins))
            .sum()
    }

    /// A walk's profiles, and the bytes its budget held as it sampled each
    /// volume.
    type BudgetedProfiles = (Result<Vec<Option<QueryResult>>, DataServerError>, Vec<u64>);

    /// Walk `entries` with `budget` as a position query without `z` does
    /// (`site_coverages`: a profile of both fixture quantities per volume),
    /// recording the bytes `budget` holds as each volume is sampled.
    fn budgeted_profiles(
        budget: &Arc<Budget>,
        pix: Pixels,
        entries: &[&VolumeEntry],
    ) -> BudgetedProfiles {
        let quantities = ["DBZH".to_string(), "VRAD".to_string()];
        let (lon, lat) = east_of_fixture_site(2_500.0);
        let mut held = Vec::new();
        let result = walk_volumes(
            budget,
            pix,
            entries,
            |e| {
                let levels = profile_levels(&e.volume);
                (profile_targets(&e.volume, &levels, &quantities), levels)
            },
            |e, levels, pix| {
                held.push(budget.metrics().0);
                sample_profile(e, pix, lon, lat, &quantities, levels)
            },
        );
        (result, held)
    }

    /// #1041: a batch reserves its arrays and the file it reads before it
    /// reads them. One that does not fit fails at once with
    /// `ResourceExhausted`, one rejection, having read, decoded and marked
    /// nothing; one that fits holds only its arrays while the volume is
    /// sampled, and nothing once the walk is done. Moments already resident
    /// cost nothing.
    #[test]
    fn a_batch_reserves_its_arrays_and_file_before_reading_them() {
        let (_dirs, entries) = fixture_entries(1);
        let entry = &entries[0];
        let arrays = all_arrays_bytes(&entry.volume);
        // No byte ranges in this fixture: the batch reads the whole file.
        let file = entry.volume.file_len;
        assert!(arrays > 0 && file > 0, "fixture shape");

        let tight = Arc::new(Budget::new(arrays + file - 1));
        let (result, held) = budgeted_profiles(&tight, test_pixels(), &[entry]);
        assert!(
            matches!(result, Err(DataServerError::ResourceExhausted)),
            "got {:?}",
            result.map(|r| r.len())
        );
        assert!(held.is_empty(), "nothing sampled");
        assert_eq!(tight.metrics(), (0, arrays + file - 1, 1));
        assert_eq!(file_fetches::count(&entry.id), 0, "rejected before reading");
        assert_none_marked_bad(&TEST_SOURCE, &entries);
        for m in entry.volume.sweeps.iter().flat_map(|s| &s.moments) {
            assert!(!pixel_cache().contains(&entry.id, &m.dataset_path));
        }

        let fits = Arc::new(Budget::new(arrays + file));
        let (result, held) = budgeted_profiles(&fits, test_pixels(), &[entry]);
        assert_eq!(result.expect("fits").into_iter().flatten().count(), 1);
        assert_eq!(held, vec![arrays], "the file is released once decoded");
        assert_eq!(fits.metrics(), (0, arrays + file, 0));
        assert_one_fetch_all_resident(entry, 2);

        let empty = Arc::new(Budget::new(0));
        let (result, held) = budgeted_profiles(&empty, test_pixels(), &[entry]);
        assert_eq!(result.expect("all resident").len(), 1);
        assert_eq!(held, vec![0]);
        assert_eq!(empty.metrics(), (0, 0, 0));
        assert_eq!(file_fetches::count(&entry.id), 1, "nothing read again");
    }

    /// #1041: a batch with a byte-range plan (#1047) reserves the ranges it
    /// fetches, not the whole file, and is rejected before its first GET
    /// when they do not fit.
    #[test]
    fn a_ranged_batch_reserves_its_ranges_not_the_file() {
        let (bytes, volume, _) = ranged_volume();
        let (source, key, store) = counted_remote(&bytes);
        let entry = VolumeEntry {
            id: key.clone(),
            volume: Arc::new(volume),
        };
        let sweep = &entry.volume.sweeps[0];
        let plan = ReadPlan::new(&entry.volume, [&sweep.moments[0]]).expect("a plan");
        let arrays = sweep_bytes(sweep.nrays, sweep.nbins);
        assert!(plan.bytes() * 50 < entry.volume.file_len, "{plan:?}");
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let walk = |budget: &Arc<Budget>| {
            let mut held = Vec::new();
            let result = walk_volumes(
                budget,
                pix,
                &[&entry],
                |e| {
                    let sweep = &e.volume.sweeps[0];
                    (vec![(sweep, &sweep.moments[0])], ())
                },
                |e, (), pix| {
                    held.push(budget.metrics().0);
                    let sweep = &e.volume.sweeps[0];
                    let moment = &sweep.moments[0];
                    let read = pix.moment(&e.id, &e.volume, moment, sweep.nrays, sweep.nbins)?;
                    Ok(read.is_some())
                },
            );
            (result, held)
        };

        let tight = Arc::new(Budget::new(arrays + plan.bytes() - 1));
        let (result, _) = walk(&tight);
        assert!(matches!(result, Err(DataServerError::ResourceExhausted)));
        assert_eq!(store.gets(&key), 0, "rejected before any GET");
        assert_eq!(tight.metrics(), (0, arrays + plan.bytes() - 1, 1));

        let fits = Arc::new(Budget::new(arrays + plan.bytes()));
        let (result, held) = walk(&fits);
        assert_eq!(result.expect("fits"), vec![true]);
        assert_eq!(held, vec![arrays]);
        assert_eq!(fits.metrics(), (0, arrays + plan.bytes(), 0));
        assert_eq!(store.gets(&key), plan.ranges().len(), "only its ranges");
        assert_eq!(file_fetches::count(&key), 0, "no whole-file read");
    }

    /// [`budgeted_profiles`] over `n` cold remote volumes, each GET waiting
    /// `delay`, on a query runtime worker as EDR runs it, under `deadline`;
    /// and the volumes.
    fn budgeted_remote_profiles(
        n: usize,
        delay: Duration,
        budget: &Arc<Budget>,
        deadline: Option<std::time::Instant>,
    ) -> (BudgetedProfiles, Arc<Vec<VolumeEntry>>) {
        let (source, volumes) = throttled_remote_volumes(n, delay, None);
        let profiles = budgeted_profiles_on_worker(source, volumes.clone(), budget, deadline);
        (profiles, volumes)
    }

    /// [`budgeted_profiles`] over `volumes` of `source` on a query runtime
    /// worker, as EDR runs it, under `deadline`.
    fn budgeted_profiles_on_worker(
        source: Arc<Source>,
        volumes: Arc<Vec<VolumeEntry>>,
        budget: &Arc<Budget>,
        deadline: Option<std::time::Instant>,
    ) -> BudgetedProfiles {
        let (walk_budget, walk_entries) = (budget.clone(), volumes);
        let runtime = query_runtime();
        runtime
            .block_on(runtime.spawn(async move {
                let _deadline = ds_core::deadline::enter(deadline);
                let pix = Pixels {
                    moments: None,
                    source: &source,
                    handle: None,
                };
                let entries: Vec<&VolumeEntry> = walk_entries.iter().collect();
                budgeted_profiles(&walk_budget, pix, &entries)
            }))
            .unwrap()
    }

    /// #1041: a walk reading ahead (#999) reserves each volume's file and
    /// arrays when its download starts, so it holds at most four volumes'
    /// worth. With room for one volume only it reads them one at a time and
    /// still answers in full, rejecting nothing; with less, the front
    /// volume's own read does not fit and the walk is a 503 before any
    /// download. A walk the deadline ends with downloads in flight releases
    /// them all.
    #[test]
    fn read_ahead_walks_read_no_further_ahead_than_the_budget_holds() {
        let n = 6;
        let volume = crate::pvol::read_polar_volume(&Bytes::from_static(COLD_BATCH)).unwrap();
        let (file, arrays) = (volume.file_len, all_arrays_bytes(&volume));
        let one = file + arrays;

        let budget = Arc::new(Budget::new(1 << 30));
        let ((result, held), volumes) = budgeted_remote_profiles(n, Duration::ZERO, &budget, None);
        assert_eq!(result.expect("fits").len(), n);
        // The volume sampled holds its arrays; up to three more hold theirs
        // and their downloads.
        let ahead = |k: u64| arrays + k * one;
        assert_eq!(
            held,
            [3, 3, 3, 2, 1, 0].map(ahead).to_vec(),
            "at most {MAX_WALK_VOLUMES_IN_FLIGHT} volumes reserved"
        );
        assert_eq!(budget.metrics(), (0, 1 << 30, 0));
        assert!(volumes.iter().all(|e| file_fetches::ahead(&e.id) == 1));

        let budget = Arc::new(Budget::new(one));
        let ((result, held), volumes) = budgeted_remote_profiles(n, Duration::ZERO, &budget, None);
        assert_eq!(result.expect("one volume at a time").len(), n);
        assert_eq!(held, vec![arrays; n], "nothing read ahead behind it");
        assert_eq!(budget.metrics(), (0, one, 0), "no rejection counted");
        for e in volumes.iter() {
            assert_eq!(file_fetches::count(&e.id), 1, "`{}`", e.id);
            assert_eq!(file_fetches::ahead(&e.id), 1, "`{}`", e.id);
        }

        let budget = Arc::new(Budget::new(one - 1));
        let ((result, held), volumes) = budgeted_remote_profiles(n, Duration::ZERO, &budget, None);
        assert!(
            matches!(result, Err(DataServerError::ResourceExhausted)),
            "got {:?}",
            result.map(|r| r.len())
        );
        assert!(held.is_empty());
        assert_eq!(budget.metrics(), (0, one - 1, 1));
        assert!(volumes.iter().all(|e| file_fetches::count(&e.id) == 0));

        // Halfway through the second round of downloads.
        let deadline = std::time::Instant::now() + READ_DELAY * 3 / 2;
        let budget = Arc::new(Budget::new(1 << 30));
        let ((result, _), _) = budgeted_remote_profiles(12, READ_DELAY, &budget, Some(deadline));
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert_eq!(budget.metrics(), (0, 1 << 30, 0));
    }

    /// `n` remote copies of [`ranged_volume`], counted and each GET waiting
    /// `delay` ([`counted_remote_copies`]), sited where the cold-batch
    /// fixture is so that [`run_walk`]'s points and paths sample it, every
    /// gate a value; and the plan of its one moment.
    fn ranged_remote_volumes(
        n: usize,
        delay: Duration,
    ) -> (
        Arc<Source>,
        Arc<Vec<VolumeEntry>>,
        Arc<CountingStore>,
        ReadPlan,
    ) {
        let (bytes, mut volume, _) = ranged_volume();
        (volume.site.lon, volume.site.lat) = (24.5, 60.3);
        volume.time = DateTime::UNIX_EPOCH;
        let moment = &mut volume.sweeps[0].moments[0];
        (moment.nodata, moment.undetect) = (-2.0, -1.0);
        let plan = ReadPlan::new(&volume, &volume.sweeps[0].moments).expect("a plan");
        let (source, volumes, store) = counted_remote_copies(&bytes, &volume, n, delay, None);
        (source, volumes, store, plan)
    }

    /// #1261: a walk over volumes whose moments have a byte-range plan reads
    /// ahead only those ranges, never the whole file: a GET per range, as
    /// many bytes as the plan, each volume read ahead once, and still at
    /// most four volumes at a time, round after round, as in
    /// `walks_download_volumes_concurrently_at_most_four_at_once`. The
    /// answers are the sequential walk's, which reads the same ranges as it
    /// reaches each volume.
    #[test]
    fn walks_read_ahead_only_their_moments_byte_ranges() {
        for walk in [Walk::Series, Walk::Profiles, Walk::Section] {
            let n = 6;
            let (source, volumes, _, plan) = ranged_remote_volumes(n, Duration::ZERO);
            let sequential = run_walk(walk, source, volumes.clone(), None, None)
                .unwrap_or_else(|e| panic!("{walk:?}: {e}"));
            assert!(!sequential.is_empty(), "{walk:?}: the walk samples data");
            for e in volumes.iter() {
                assert_eq!(file_fetches::ranged(&e.id), 1, "{walk:?}");
                assert_eq!(file_fetches::ahead(&e.id), 0, "{walk:?}: read as it went");
            }

            let (source, volumes, store, _) = ranged_remote_volumes(n, Duration::ZERO);
            let results = run_walk(
                walk,
                source.clone(),
                volumes.clone(),
                Some(query_runtime()),
                None,
            )
            .unwrap_or_else(|e| panic!("{walk:?}: {e}"));
            assert_eq!(fingerprint(&results), fingerprint(&sequential), "{walk:?}");
            for e in volumes.iter() {
                assert_eq!(file_fetches::ahead(&e.id), 1, "{walk:?}: read ahead");
                assert_eq!(file_fetches::ranged(&e.id), 1, "{walk:?}: its ranges");
                assert_eq!(file_fetches::count(&e.id), 0, "{walk:?}: no whole file");
                assert_eq!(store.gets(&e.id), plan.ranges().len(), "{walk:?}");
            }
            assert_eq!(bytes_read(&source), n as u64 * plan.bytes(), "{walk:?}");

            let n: usize = 17;
            let (source, volumes, store, _) = ranged_remote_volumes(n, READ_DELAY);
            store.hold_rounds(n, MAX_WALK_VOLUMES_IN_FLIGHT);
            run_walk(walk, source, volumes, Some(query_runtime()), None)
                .unwrap_or_else(|e| panic!("{walk:?}: {e}"));
            assert!(
                store.rounds_completed(),
                "{walk:?}: the ranged reads did not overlap"
            );
            assert_eq!(
                store.most_in_flight(),
                MAX_WALK_VOLUMES_IN_FLIGHT,
                "{walk:?}: volumes in flight at once"
            );
        }
    }

    /// #1261 within #1041: a ranged read ahead reserves the ranges it
    /// fetches and its moments' arrays, not the whole file. With room for
    /// one volume's ranges and arrays every volume is still read ahead, one
    /// at a time, rejecting nothing; with less, nothing is read ahead, the
    /// front volume's own read does not fit either, and the walk is a 503
    /// before any GET.
    #[test]
    fn a_ranged_read_ahead_reserves_its_ranges_not_the_file() {
        let n = 6;
        let (_, volumes, _, plan) = ranged_remote_volumes(1, Duration::ZERO);
        let sweep = &volumes[0].volume.sweeps[0];
        let arrays = sweep_bytes(sweep.nrays, sweep.nbins);
        let one = plan.bytes() + arrays;
        assert!(plan.bytes() * 50 < volumes[0].volume.file_len, "{plan:?}");

        let budget = Arc::new(Budget::new(1 << 30));
        let (source, volumes, _, _) = ranged_remote_volumes(n, Duration::ZERO);
        let (result, held) = budgeted_profiles_on_worker(source, volumes.clone(), &budget, None);
        assert_eq!(result.expect("fits").len(), n);
        let ahead = |k: u64| arrays + k * one;
        assert_eq!(held, [3, 3, 3, 2, 1, 0].map(ahead).to_vec());
        assert_eq!(budget.metrics(), (0, 1 << 30, 0));

        let budget = Arc::new(Budget::new(one));
        let (source, volumes, store, _) = ranged_remote_volumes(n, Duration::ZERO);
        let (result, held) = budgeted_profiles_on_worker(source, volumes.clone(), &budget, None);
        assert_eq!(result.expect("one volume at a time").len(), n);
        assert_eq!(held, vec![arrays; n], "nothing read ahead behind it");
        assert_eq!(budget.metrics(), (0, one, 0), "no rejection counted");
        for e in volumes.iter() {
            assert_eq!(file_fetches::ahead(&e.id), 1, "`{}`", e.id);
            assert_eq!(file_fetches::count(&e.id), 0, "`{}`", e.id);
            assert_eq!(store.gets(&e.id), plan.ranges().len(), "`{}`", e.id);
        }

        let budget = Arc::new(Budget::new(one - 1));
        let (source, volumes, store, _) = ranged_remote_volumes(n, Duration::ZERO);
        let (result, held) = budgeted_profiles_on_worker(source, volumes.clone(), &budget, None);
        assert!(
            matches!(result, Err(DataServerError::ResourceExhausted)),
            "got {:?}",
            result.map(|r| r.len())
        );
        assert!(held.is_empty());
        assert_eq!(budget.metrics(), (0, one - 1, 1));
        for e in volumes.iter() {
            assert_eq!(file_fetches::ahead(&e.id), 0, "`{}`", e.id);
            assert_eq!(store.gets(&e.id), 0, "`{}`", e.id);
        }
    }

    /// #1261: ranges read ahead that no longer cover a moment the batch
    /// misses (one evicted since the read started) are not used, and the
    /// batch reads as one with nothing read ahead; unusable ranges, a file
    /// changed since its scan or a decode outside them, are answered with
    /// the whole file. The pixels are the whole-file decode's either way,
    /// and nothing is marked bad.
    #[test]
    fn a_batch_answers_unusable_ranges_read_ahead_from_its_own_read() {
        use crate::layout::tests::{same_pixels, truncate_last_span};
        let (bytes, volume, whole) = ranged_volume();
        let sweep = &volume.sweeps[0];
        let moment = &sweep.moments[0];
        let plan = ReadPlan::new(&volume, [moment]).expect("a plan");
        let path = moment.dataset_path.as_str();
        let spans_of = |plan: &ReadPlan| {
            let parts = plan
                .ranges()
                .iter()
                .map(|r| bytes.slice(r.start as usize..r.end as usize))
                .collect();
            let spans = SpanStorage::new(plan, parts).map(Arc::new);
            assert!(spans.is_some());
            spans
        };
        let batch = |fetched: Fetched| {
            let (source, key, store) = counted_remote(&bytes);
            let pix = Pixels {
                moments: None,
                source: &source,
                handle: None,
            };
            let budget = Arc::new(Budget::new(1 << 30));
            let (pixels, _) = pix
                .load_moments_from(
                    &key,
                    &volume,
                    [(sweep, moment)],
                    Some(fetched),
                    Some(&budget),
                )
                .unwrap();
            assert!(same_pixels(&pixels[path], &whole));
            assert!(!pixel_cache().is_known_bad(&pixel_cache_id(&source, &key, None), path));
            (key, store)
        };

        // Usable ranges: decoded from them, nothing more read.
        let (key, store) = batch(Fetched::Ranges {
            covers: vec![path.to_owned()],
            spans: Ok(spans_of(&plan)),
        });
        assert_eq!(store.gets(&key), 0);

        // Ranges of other moments: the batch reads its own ranges.
        let (key, store) = batch(Fetched::Ranges {
            covers: vec!["/another/moment".to_owned()],
            spans: Ok(spans_of(&plan)),
        });
        assert_eq!(store.gets(&key), plan.ranges().len());
        assert_eq!(file_fetches::count(&key), 0);

        // The file changed since its scan: the whole file.
        let (key, store) = batch(Fetched::Ranges {
            covers: vec![path.to_owned()],
            spans: Ok(None),
        });
        assert_eq!((store.gets(&key), file_fetches::count(&key)), (1, 1));

        // A decode outside the ranges: the whole file.
        let mut truncated = volume.clone();
        truncate_last_span(&mut truncated.sweeps[0].moments[0]);
        let short = ReadPlan::new(&truncated, &truncated.sweeps[0].moments).expect("a plan");
        let (key, store) = batch(Fetched::Ranges {
            covers: vec![path.to_owned()],
            spans: Ok(spans_of(&short)),
        });
        assert_eq!((store.gets(&key), file_fetches::count(&key)), (1, 1));
    }

    /// #1041: the EDR walks charge the process-wide budget, sized by
    /// `MC_PVOL_READ_MEMORY_MB`. At `0` a profile, a level series and a
    /// cross-section over cold volumes are each `ResourceExhausted` (503)
    /// before reading anything, one rejection apiece; at the default they
    /// answer.
    #[test]
    fn edr_walks_charge_the_budget_mc_pvol_read_memory_mb_sizes() {
        const CHILD: &str = "MC_PVOL_READ_BUDGET_TEST_CHILD";
        let (_dirs, entries) = fixture_entries(2);
        let (lon, lat) = east_of_fixture_site(2_500.0);
        let path = [(24.5, 60.3), east_of_fixture_site(6_000.0)];
        let walks = || {
            [
                site_coverages(&entries, test_pixels(), lon, lat, None, None, None).map(|_| ()),
                site_coverages(
                    &entries,
                    test_pixels(),
                    lon,
                    lat,
                    None,
                    None,
                    Some(&[0.5, 1.0]),
                )
                .map(|_| ()),
                site_trajectory(&entries, test_pixels(), &path, None, None, None, None).map(|_| ()),
            ]
        };
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "volume_engine::tests::edr_walks_charge_the_budget_mc_pvol_read_memory_mb_sizes",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("MC_PVOL_READ_MEMORY_MB", "0")
                .status()
                .unwrap();
            assert!(status.success(), "the zero-budget run failed");
            if std::env::var_os("MC_PVOL_READ_MEMORY_MB").is_none() {
                assert_eq!(crate::read_budget::metrics().1, 1024 * 1024 * 1024);
            }
            for result in walks() {
                result.expect("fits the default budget");
            }
            return;
        }
        for result in walks() {
            assert!(
                matches!(result, Err(DataServerError::ResourceExhausted)),
                "got {result:?}"
            );
        }
        assert_eq!(crate::read_budget::metrics(), (0, 0, 3));
        for e in &entries {
            assert_eq!(file_fetches::count(&e.id), 0, "`{}`", e.id);
        }
    }

    /// #1127: concurrent cold walks over the same remote volumes download
    /// each file once at the store: two walks reading ahead, which join each
    /// other's downloads, and a one-volume walk, whose miss inside the
    /// per-file lock joins theirs or is joined. For level series and
    /// profiles on query runtime workers and cross-sections on the blocking
    /// pool. Both full walks answer as a sequential walk alone.
    #[test]
    fn concurrent_cold_walks_download_each_volume_once() {
        let n = 6;
        for walk in [Walk::Series, Walk::Profiles, Walk::Section] {
            let (source, volumes) = throttled_remote_volumes(n, Duration::ZERO, None);
            let alone = run_walk(walk, source, volumes, None, None)
                .unwrap_or_else(|e| panic!("{walk:?}: {e}"));

            let (source, volumes, store) = counted_remote_volumes(n, READ_DELAY, None);
            let first = Arc::new(vec![volumes[0].clone()]);
            let start = std::sync::Barrier::new(3);
            let [a, b, single] = std::thread::scope(|scope| {
                [volumes.clone(), volumes.clone(), first]
                    .map(|volumes| {
                        let (source, start) = (source.clone(), &start);
                        scope.spawn(move || {
                            start.wait();
                            run_walk(walk, source, volumes, Some(query_runtime()), None)
                        })
                    })
                    .map(|walk| walk.join().unwrap())
            });
            for result in [&a, &b] {
                let result = result.as_ref().unwrap_or_else(|e| panic!("{walk:?}: {e}"));
                assert_eq!(fingerprint(result), fingerprint(&alone), "{walk:?}");
            }
            single.unwrap_or_else(|e| panic!("{walk:?}, one volume: {e}"));
            for e in volumes.iter() {
                assert_eq!(store.gets(&e.id), 1, "{walk:?}: GETs of `{}`", e.id);
                assert_eq!(file_fetches::count(&e.id), 1, "{walk:?}: `{}`", e.id);
            }
            let Source::Remote { store, .. } = &*source else {
                unreachable!("a remote source")
            };
            assert_eq!(
                store.bytes_read(),
                (n * COLD_BATCH.len()) as u64,
                "{walk:?}: one whole-file GET per volume at the store"
            );
        }
    }

    /// #1127: a download that fails is the failure of the request that
    /// started it. A walk that joined it reads the file once more and
    /// answers in full, starting a read of its own, since a failed read is
    /// not joined; the request that started it gets its error; and nothing
    /// is marked bad.
    #[test]
    fn a_joined_download_that_fails_is_read_again() {
        let n = 2;
        let (source, volumes) = throttled_remote_volumes(n, Duration::ZERO, None);
        let alone = run_walk(Walk::Profiles, source, volumes, None, None).unwrap();

        let (source, volumes, counted) = counted_remote_volumes(n, READ_DELAY, None);
        let Source::Remote { store, .. } = &*source else {
            unreachable!("a remote source")
        };
        let failing = &volumes[0].id;
        counted.fail_next(failing);
        let runtime = query_runtime().handle();
        let cache_id = pixel_cache_id(&source, failing, None).into_owned();
        let mut other = RemoteRead::start(store, cache_id, failing, runtime.clone());
        assert!(!other.read.joined);

        let results = run_walk(
            Walk::Profiles,
            source.clone(),
            volumes.clone(),
            Some(query_runtime()),
            None,
        )
        .expect("the joiner reads again");
        assert_eq!(fingerprint(&results), fingerprint(&alone));
        assert_eq!(file_fetches::ahead(failing), 0, "the walk joined the read");
        assert_eq!(
            counted.gets(failing),
            2,
            "the failed GET and the walk's own"
        );
        assert_eq!(file_fetches::count(failing), 2);
        assert_eq!(counted.gets(&volumes[1].id), 1);
        assert!(matches!(
            other.wait(
                Some(runtime),
                Finish {
                    runtime: None,
                    wanted: &[]
                }
            ),
            Err(PixelReadError::Abort(DataServerError::ResourceExhausted))
        ));
        assert_none_marked_bad(&source, &volumes);
    }

    /// The cumulative aborted reads for `reason` (#1046), process-wide:
    /// other tests running at once count too, so compare with `>=`.
    fn aborts(reason: AbortReason) -> u64 {
        PIXEL_READ_ABORTS[reason as usize].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Use `runtime` as the background runtime of the reads on this thread
    /// until the guard drops (#1046): a pooled thread must not keep it.
    struct TestBackground;

    impl TestBackground {
        fn enter(runtime: &tokio::runtime::Handle) -> Self {
            TEST_BACKGROUND_RUNTIME.with(|test| *test.borrow_mut() = Some(runtime.clone()));
            TestBackground
        }
    }

    impl Drop for TestBackground {
        fn drop(&mut self) {
            TEST_BACKGROUND_RUNTIME.with(|test| *test.borrow_mut() = None);
        }
    }

    /// How long a read of the #1046 tests takes at the store, against the
    /// request deadline that cuts it off.
    const SLOW_READ: Duration = Duration::from_millis(400);
    const CUT_OFF: Duration = Duration::from_millis(50);

    /// Wait until `done`, at most ten seconds.
    fn eventually(what: &str, done: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}: never");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A map render's cold read of `entry`'s first moment, as
    /// `get_raster_tile` runs it: on the query runtime's blocking pool with
    /// the explicit handle, with `background` finishing what its `deadline`
    /// (from now) cuts off.
    fn render_read(
        source: &Arc<Source>,
        entry: &VolumeEntry,
        deadline: Option<Duration>,
        background: Option<&tokio::runtime::Handle>,
    ) -> Result<Option<Arc<RawPixels>>, DataServerError> {
        let runtime = query_runtime();
        let handle = runtime.handle().clone();
        let (source, entry) = (source.clone(), entry.clone());
        let background = background.cloned();
        runtime
            .block_on(runtime.spawn_blocking(move || {
                let _deadline =
                    ds_core::deadline::enter(deadline.map(|d| std::time::Instant::now() + d));
                let pix = Pixels {
                    moments: None,
                    source: &source,
                    handle: Some(&handle),
                };
                let sweep = &entry.volume.sweeps[0];
                let moment = &sweep.moments[0];
                pix.moment_with(
                    &entry.id,
                    &entry.volume,
                    moment,
                    sweep.nrays,
                    sweep.nbins,
                    background.as_ref(),
                )
            }))
            .unwrap()
    }

    /// #1046: a map render's whole-file read that the request deadline cuts
    /// off goes on in the background, which decodes the moment the render
    /// wanted: the retry finds it without a second download, where before
    /// every retry started the same read again and a frame whose download
    /// outlasts the deadline never rendered. The cut-off read counts as a
    /// deadline abort and marks nothing bad.
    #[test]
    fn a_read_the_deadline_cuts_off_is_finished_for_the_retry() {
        let (source, volumes, store) = counted_remote_volumes(1, SLOW_READ, None);
        let entry = &volumes[0];
        let cache_id = pixel_cache_id(&source, &entry.id, None).into_owned();
        let path = entry.volume.sweeps[0].moments[0].dataset_path.clone();
        let background = test_background_runtime().handle();
        let cut_off = aborts(AbortReason::Deadline);
        let read = render_read(&source, entry, Some(CUT_OFF), Some(background));
        assert!(
            matches!(read, Err(DataServerError::DeadlineExceeded)),
            "{read:?}"
        );
        assert!(
            aborts(AbortReason::Deadline) > cut_off,
            "counted as a deadline abort"
        );
        assert!(!pixel_cache().is_known_bad(&cache_id, &path));
        eventually("the finished read's moment", || {
            pixel_cache().contains(&cache_id, &path)
        });
        eventually("the finish let go of the file", || {
            pixel_cache().held_bytes(&cache_id).is_none()
        });
        let raw = render_read(&source, entry, None, None).unwrap();
        assert!(raw.is_some(), "the retry reads the moment");
        assert_eq!(file_fetches::count(&entry.id), 1, "one download");
        assert_eq!(store.gets(&entry.id), 1, "one GET at the store");
    }

    /// #1046: a retry while the cut-off read is still downloading joins it
    /// (#1127) instead of downloading the file again, and with no
    /// background runtime the cut-off read is dropped as before.
    #[test]
    fn a_retry_joins_the_read_the_deadline_cut_off() {
        let (source, volumes, store) = counted_remote_volumes(2, SLOW_READ, None);
        let background = test_background_runtime().handle();
        let finished = &volumes[0];
        let read = render_read(&source, finished, Some(CUT_OFF), Some(background));
        assert!(
            matches!(read, Err(DataServerError::DeadlineExceeded)),
            "{read:?}"
        );
        assert!(render_read(&source, finished, None, None)
            .unwrap()
            .is_some());
        assert_eq!(store.gets(&finished.id), 1, "the retry joined the read");

        let dropped = &volumes[1];
        let read = render_read(&source, dropped, Some(CUT_OFF), None);
        assert!(
            matches!(read, Err(DataServerError::DeadlineExceeded)),
            "{read:?}"
        );
        assert!(render_read(&source, dropped, None, None).unwrap().is_some());
        assert_eq!(
            store.gets(&dropped.id),
            2,
            "no background runtime: read again"
        );
    }

    /// #1046: a cold read of a moment's byte ranges (#1047) that the
    /// deadline cuts off is finished the same way: the retry is a cache hit,
    /// with no second ranged read and no whole-file read.
    #[test]
    fn a_ranged_read_the_deadline_cuts_off_is_finished_for_the_retry() {
        let (bytes, volume, whole) = ranged_volume();
        let (source, volumes, store) = counted_remote_copies(&bytes, &volume, 1, SLOW_READ, None);
        let entry = &volumes[0];
        let moment = &entry.volume.sweeps[0].moments[0];
        let plan = ReadPlan::new(&entry.volume, [moment]).expect("a plan");
        let cache_id = pixel_cache_id(&source, &entry.id, None).into_owned();
        let background = test_background_runtime().handle();
        let read = render_read(&source, entry, Some(CUT_OFF), Some(background));
        assert!(
            matches!(read, Err(DataServerError::DeadlineExceeded)),
            "{read:?}"
        );
        eventually("the finished ranged read's moment", || {
            pixel_cache().contains(&cache_id, &moment.dataset_path)
        });
        let raw = render_read(&source, entry, None, None).unwrap().unwrap();
        assert!(crate::layout::tests::same_pixels(&raw, &whole));
        assert_eq!(file_fetches::ranged(&entry.id), 1, "one ranged read");
        assert_eq!(file_fetches::count(&entry.id), 0, "no whole-file read");
        assert_eq!(store.gets(&entry.id), plan.ranges().len());
    }

    /// #1046: a batch read (the 3D read; an EDR walk's batch is the same
    /// loader) that the deadline cuts off is finished for every moment the
    /// batch wanted, with the background runtime the poll loop registers.
    #[test]
    fn a_batch_read_the_deadline_cuts_off_is_finished_for_the_retry() {
        let (source, volumes, store) = counted_remote_volumes(1, SLOW_READ, None);
        let entry = volumes[0].clone();
        let quantity = entry.volume.sweeps[0].moments[0].quantity.clone();
        let cache_id = pixel_cache_id(&source, &entry.id, None).into_owned();
        let runtime = query_runtime();
        let handle = runtime.handle().clone();
        let batch = move |deadline: Option<Duration>| {
            let (source, entry, quantity, handle) = (
                source.clone(),
                entry.clone(),
                quantity.clone(),
                handle.clone(),
            );
            move || {
                let _background = TestBackground::enter(test_background_runtime().handle());
                let _deadline =
                    ds_core::deadline::enter(deadline.map(|d| std::time::Instant::now() + d));
                let pix = Pixels {
                    moments: None,
                    source: &source,
                    handle: Some(&handle),
                };
                pix.volume_moments(&entry.volume, &entry.id, &quantity)
                    .map(|moments| moments.len())
            }
        };
        let read = runtime
            .block_on(runtime.spawn_blocking(batch(Some(CUT_OFF))))
            .unwrap();
        assert!(
            matches!(read, Err(DataServerError::DeadlineExceeded)),
            "{read:?}"
        );
        let wanted: Vec<_> = volumes[0]
            .volume
            .sweeps
            .iter()
            .flat_map(|s| &s.moments)
            .filter(|m| m.quantity == volumes[0].volume.sweeps[0].moments[0].quantity)
            .map(|m| m.dataset_path.clone())
            .collect();
        assert_eq!(wanted.len(), 2, "fixture shape");
        eventually("the finished batch's moments", || {
            wanted.iter().all(|p| pixel_cache().contains(&cache_id, p))
        });
        let read = runtime
            .block_on(runtime.spawn_blocking(batch(None)))
            .unwrap();
        assert_eq!(read.unwrap(), 2);
        assert_eq!(store.gets(&volumes[0].id), 1, "one GET at the store");
    }

    /// #993, #1046: a store failure a retry can heal (a 5xx) fails the read
    /// end to end, through `Pixels::moment` and through `polar_sample`, as a
    /// counted storage abort (503), marks nothing bad, and the retry reads.
    #[test]
    fn storage_failures_fail_reads_end_to_end_and_a_retry_reads() {
        let bytes = Bytes::from_static(COLD_BATCH);
        let volume = crate::pvol::read_polar_volume(&bytes).unwrap();
        let sweep = &volume.sweeps[0];
        let moment = &sweep.moments[0];

        let (source, key, store) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        store.fail_next(&key);
        let failed = aborts(AbortReason::Storage);
        let read = pix.moment(&key, &volume, moment, sweep.nrays, sweep.nbins);
        assert!(
            matches!(read, Err(DataServerError::ResourceExhausted)),
            "{read:?}"
        );
        assert!(
            aborts(AbortReason::Storage) > failed,
            "counted as a storage abort"
        );
        let cache_id = pixel_cache_id(&source, &key, None);
        assert!(!pixel_cache().is_known_bad(&cache_id, &moment.dataset_path));
        let read = pix.moment(&key, &volume, moment, sweep.nrays, sweep.nbins);
        assert!(read.unwrap().is_some(), "the retry reads");
        assert_eq!(store.gets(&key), 2);

        let (source, key, store) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let (lon, lat) = (volume.site.lon, volume.site.lat);
        let render = || {
            polar_sample(
                &volume,
                &key,
                pix,
                &moment.quantity,
                [lon - 0.5, lat - 0.5, lon + 0.5, lat + 0.5],
                8,
                8,
                &OutputCrs::Wgs84,
                None,
                ResamplingMethod::Nearest,
            )
        };
        store.fail_next(&key);
        assert!(matches!(render(), Err(DataServerError::ResourceExhausted)));
        let cache_id = pixel_cache_id(&source, &key, None);
        assert!(!pixel_cache().is_known_bad(&cache_id, &moment.dataset_path));
        render().expect("the retry renders");
        assert_eq!(store.gets(&key), 2);
    }

    /// #1046: a store that refuses a volume file for good (an S3 403, also
    /// what S3 answers for a missing key without `s3:ListBucket`) fails the
    /// read as a storage failure, never as nodata a tile cache would keep,
    /// and is not asked again for `REFUSAL_RETRY_AFTER`: the renders
    /// meanwhile fail at once. Once it passes, the file is read again.
    #[test]
    fn a_refused_volume_fails_at_once_until_the_refusal_expires() {
        let bytes = Bytes::from_static(COLD_BATCH);
        let volume = crate::pvol::read_polar_volume(&bytes).unwrap();
        let sweep = &volume.sweeps[0];
        let moment = &sweep.moments[0];
        let (source, key, store) = counted_remote(&bytes);
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let cache_id = pixel_cache_id(&source, &key, None).into_owned();
        store.forbid(&key, true);
        let read = pix.moment(&key, &volume, moment, sweep.nrays, sweep.nbins);
        assert!(
            matches!(read, Err(DataServerError::ResourceExhausted)),
            "{read:?}"
        );
        assert!(!pixel_cache().is_known_bad(&cache_id, &moment.dataset_path));
        assert!(pixel_cache().is_refused(&cache_id));
        assert_eq!(store.gets(&key), 1);
        let (lon, lat) = (volume.site.lon, volume.site.lat);
        let render = polar_sample(
            &volume,
            &key,
            pix,
            &moment.quantity,
            [lon - 0.5, lat - 0.5, lon + 0.5, lat + 0.5],
            8,
            8,
            &OutputCrs::Wgs84,
            None,
            ResamplingMethod::Nearest,
        );
        assert!(matches!(render, Err(DataServerError::ResourceExhausted)));
        assert_eq!(store.gets(&key), 1, "a refused file is not asked again");

        store.forbid(&key, false);
        assert!(!pixel_cache().refuse(&cache_id, std::time::Instant::now()));
        let read = pix.moment(&key, &volume, moment, sweep.nrays, sweep.nbins);
        assert!(
            read.unwrap().is_some(),
            "read again once the refusal expired"
        );
        assert_eq!(store.gets(&key), 2);

        // A local file this process may not read, here a directory, alike.
        let dir = tempfile::tempdir().unwrap();
        let local = Source::Local {
            data_dir: dir.path().to_path_buf(),
            time_window: None,
        };
        let pix = Pixels {
            moments: None,
            source: &local,
            handle: None,
        };
        let not_a_file = dir.path().to_str().unwrap().to_owned();
        let read = pix.moment(&not_a_file, &volume, moment, sweep.nrays, sweep.nbins);
        assert!(
            matches!(read, Err(DataServerError::ResourceExhausted)),
            "{read:?}"
        );
        assert!(pixel_cache().is_refused(&not_a_file));
        assert!(!pixel_cache().is_known_bad(&not_a_file, &moment.dataset_path));
    }

    /// #1046: the 3D samplers read their moments from the batch
    /// `volume_moments` resolved; without it a read cut off by the deadline
    /// fails the point cloud and the voxel grid instead of leaving them
    /// empty (an empty grid would be cached).
    #[test]
    fn three_d_samplers_fail_on_a_read_error_without_their_batch() {
        let (source, key, volume) = remote_fixture();
        let pix = Pixels {
            moments: None,
            source: &source,
            handle: None,
        };
        let quantity = volume.sweeps[0].moments[0].quantity.clone();
        let _deadline = expired_deadline();
        let cloud = volume_point_cloud(&volume, &key, pix, &quantity, None);
        assert!(matches!(cloud, Err(DataServerError::DeadlineExceeded)));
        // 50 m height cells: the low ones reach the fixture's 8 km sweeps.
        let grid = voxel_grid_from_volume(&volume, &key, pix, &quantity, Some([8, 4, 400]));
        assert!(matches!(grid, Err(DataServerError::DeadlineExceeded)));
    }

    /// A runtime of `workers` workers that is never dropped (#1200): a test
    /// whose tasks stall it then fails at its watchdog, where dropping it
    /// would wait on them for good.
    fn leaked_runtime(workers: usize) -> &'static tokio::runtime::Runtime {
        Box::leak(Box::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(workers)
                .enable_all()
                .build()
                .unwrap(),
        ))
    }

    /// Run `walk` over `volumes` on `runtime` under `deadline` on a thread of
    /// its own, sending its result and wall time to `done`.
    fn spawn_walk(
        runtime: &'static tokio::runtime::Runtime,
        source: &Arc<Source>,
        volumes: &Arc<Vec<VolumeEntry>>,
        deadline: Option<Duration>,
        start: Option<Arc<std::sync::Barrier>>,
        done: &std::sync::mpsc::Sender<(Result<Vec<QueryResult>, DataServerError>, Duration)>,
    ) {
        let (source, volumes, done) = (source.clone(), volumes.clone(), done.clone());
        std::thread::spawn(move || {
            if let Some(start) = start {
                start.wait();
            }
            let started = std::time::Instant::now();
            let deadline = deadline.map(|deadline| started + deadline);
            let result = run_walk(Walk::Profiles, source, volumes, Some(runtime), deadline);
            let _ = done.send((result, started.elapsed()));
        });
    }

    /// How long a #1200 test waits for a walk before it calls the runtime
    /// stalled.
    const STALL_WATCHDOG: Duration = Duration::from_secs(20);

    /// #1200: more concurrent one-volume walks on one cold remote file than
    /// the runtime has workers all answer, and the file is downloaded once.
    /// The first takes the per-file lock and downloads the file as a task on
    /// the runtime; the rest wait for the lock without holding a worker, so
    /// that task runs. Waiting on the workers would park both of them and
    /// stall the runtime for good, every deadline timer with it.
    #[test]
    fn one_volume_walks_waiting_on_a_cold_file_leave_the_runtime_running() {
        let workers = 2;
        let walks = workers + 2;
        let (source, volumes) = throttled_remote_volumes(1, Duration::ZERO, None);
        let alone = run_walk(Walk::Profiles, source, volumes, None, None).unwrap();

        let runtime = leaked_runtime(workers);
        let (source, volumes, store) = counted_remote_volumes(1, READ_DELAY, None);
        let start = Arc::new(std::sync::Barrier::new(walks));
        let (done, finished) = std::sync::mpsc::channel();
        for _ in 0..walks {
            let deadline = Some(Duration::from_secs(10));
            spawn_walk(
                runtime,
                &source,
                &volumes,
                deadline,
                Some(start.clone()),
                &done,
            );
        }
        for _ in 0..walks {
            let (result, _) = finished
                .recv_timeout(STALL_WATCHDOG)
                .expect("the runtime stalled");
            assert_eq!(fingerprint(&result.unwrap()), fingerprint(&alone));
        }
        assert_eq!(store.gets(&volumes[0].id), 1, "one download, read by all");
    }

    /// #1200: walks waiting for another request's load of a cold file give
    /// up at their own deadline, not when that load ends, and download
    /// nothing. More of them than the runtime has workers.
    #[test]
    fn walks_waiting_on_a_cold_file_stop_at_their_deadline() {
        let workers = 2;
        let download = Duration::from_secs(2);
        let deadline = Duration::from_millis(300);
        let runtime = leaked_runtime(workers);
        let (source, volumes, store) = counted_remote_volumes(1, download, None);
        let (done, finished) = std::sync::mpsc::channel();
        spawn_walk(runtime, &source, &volumes, None, None, &done);
        // The walk takes the lock before it asks the store for the file.
        let asked = std::time::Instant::now();
        while store.gets(&volumes[0].id) == 0 {
            assert!(
                asked.elapsed() < STALL_WATCHDOG,
                "the first walk never read"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let (waited, waits) = std::sync::mpsc::channel();
        for _ in 0..workers + 1 {
            spawn_walk(runtime, &source, &volumes, Some(deadline), None, &waited);
        }
        for _ in 0..workers + 1 {
            let (result, took) = waits
                .recv_timeout(STALL_WATCHDOG)
                .expect("the runtime stalled");
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "got {:?}",
                result.map(|r| r.len())
            );
            assert!(took < download / 2, "a waiter took {took:?}");
        }
        let (first, _) = finished
            .recv_timeout(STALL_WATCHDOG)
            .expect("the runtime stalled");
        first.expect("the first walk downloads and answers");
        assert_eq!(store.gets(&volumes[0].id), 1);
        assert_none_marked_bad(&source, &volumes);
    }

    /// A dummy file source for the lazy-pixel context; never actually read,
    /// because tests pre-seed the cache (see [`seed_synthetic`]).
    static TEST_SOURCE: std::sync::LazyLock<Source> = std::sync::LazyLock::new(|| Source::Local {
        data_dir: PathBuf::from("/nonexistent-test-pvol"),
        time_window: None,
    });

    /// A `Pixels` context over the dummy source — pairs with [`seed_synthetic`].
    /// `handle: None` so the remote-fetch path (never hit, since the source is
    /// `Local` and the cache is pre-seeded) would take the worker bridge.
    fn test_pixels() -> Pixels<'static> {
        Pixels {
            moments: None,
            source: &TEST_SOURCE,
            handle: None,
        }
    }

    /// Seed the global pixel cache with the synthetic array under `file_id`
    /// so the lazy fetch hits the cache (no file I/O). Call before any
    /// sampler that resolves pixels for a volume with this `file_id`.
    fn seed_synthetic(file_id: &str) {
        pixel_cache().insert(file_id, SYNTHETIC_DS, std::sync::Arc::new(synthetic_raw()));
    }

    fn synthetic_volume(lon: f64, lat: f64) -> PolarVolume {
        let nrays = 360usize;
        let nbins = 100usize;
        let moment = PolarMoment {
            quantity: "DBZH".to_string(),
            gain: 1.0,
            offset: 0.0,
            // 65535 is an unused raw value — nothing masks.
            nodata: 65_535.0,
            undetect: 65_534.0,
            dataset_path: SYNTHETIC_DS.to_string(),
            cell_bytes: 2,
            spans: None,
            quality: Vec::new(),
        };
        let sweep = Sweep {
            elangle: 0.5,
            nbins,
            nrays,
            rscale: 1_000.0, // 1 km per bin
            rstart: 0.0,
            a1gate: 0,
            how: Default::default(),
            quality: Vec::new(),
            moments: vec![moment],
        };
        PolarVolume {
            site: RadarSite {
                lon,
                lat,
                height: 100.0,
                nod: Some("test".to_string()),
                plc: Some("Test Site".to_string()),
                wmo: None,
            },
            time: Utc::now(),
            object: "PVOL".to_string(),
            sweeps: vec![sweep],
            file_len: 0,
            version: None,
            revision: 0,
        }
    }

    /// #641: compare native gates with the actual serving sampler. A narrow
    /// radial peak is missed by coarse point sampling, then recovered when
    /// radius/height centres resolve it. This pins the diagnostic, not a claim
    /// that finer grids always converge monotonically on arbitrary radar data.
    #[test]
    fn voxel_diagnostics_exposes_narrow_peak_loss_and_beam_extension() {
        use crate::voxel_diagnostics::{compare, NativeSweep};
        let vol = synthetic_volume(25.0, 60.0);
        let s = &vol.sweeps[0];
        let mut data = Array2::<u16>::from_elem((s.nrays, s.nbins), 20);
        data.column_mut(10).fill(60);
        let pixels = std::sync::Arc::new(RawPixels::U16(data));
        let fid = unique_file_id();
        pixel_cache().insert(&fid, SYNTHETIC_DS, pixels.clone());
        let native = [NativeSweep {
            sweep: s,
            moment: &s.moments[0],
            pixels: &pixels,
        }];
        let report = |dims| {
            let (grid, _) =
                voxel_grid_from_volume(&vol, &fid, test_pixels(), "DBZH", Some(dims)).unwrap();
            compare(&grid, &native, 1.0).unwrap()
        };
        let coarse = report([10, 4, 48]);
        let fine = report([100, 4, 2000]);
        assert_eq!(coarse[0].native_peak_dbz, Some(60.0));
        assert_eq!(fine[0].native_peak_dbz, Some(60.0));
        assert_eq!(coarse[0].voxel_peak_dbz, Some(20.0));
        assert_eq!(fine[0].voxel_peak_dbz, Some(60.0));
        assert!(fine[0].finite_without_beam_support > 0);
        assert!(fine[0].max_abs_integral_difference_kg_m2 > 0.0);
    }

    /// #360: the voxel grid fills clear air (`undetect`) with the finite
    /// [`NO_ECHO_FLOOR`] (so an isosurface seals against it) while leaving
    /// genuinely-unmeasured cells (outside the single sweep's envelope) as
    /// `NaN`. An all-`undetect` volume therefore yields a grid that has both
    /// finite floor cells and NaN cells, and ZERO echo cells (floor is not
    /// counted as echo, so a clear-air-only volume still reads as empty → 404).
    #[test]
    fn voxel_grid_fills_clear_air_floor_and_leaves_unmeasured_nan() {
        // The radar looked across its whole fan and saw nothing (all undetect).
        let (nrays, nbins) = (360usize, 100usize);
        let data = Array2::<u16>::from_elem((nrays, nbins), 65_534u16); // 65534 = undetect
        let fid = unique_file_id();
        pixel_cache().insert(
            &fid,
            SYNTHETIC_DS,
            std::sync::Arc::new(RawPixels::U16(data)),
        );
        let vol = synthetic_volume(25.0, 60.0);

        let (grid, echoes) =
            voxel_grid_from_volume(&vol, &fid, test_pixels(), "DBZH", Some([64, 90, 48]))
                .expect("voxel grid builds");

        let floor = grid.values.iter().filter(|v| **v == NO_ECHO_FLOOR).count();
        let nan = grid.values.iter().filter(|v| v.is_nan()).count();
        // Clear air inside the surveyed fan → finite floor; outside it → NaN.
        assert!(floor > 0, "clear air is filled with the no-echo floor");
        assert!(
            nan > 0,
            "unmeasured cells (cone of silence / beyond fan) stay NaN"
        );
        // No reflectivity anywhere → no echo cells, and the floor cells are NOT
        // counted as echo (the returned count and `valid_count` disagree: the
        // former is echoes, the latter is all finite = the floor cells).
        assert_eq!(echoes, 0, "floor cells are not counted as echo");
        assert_eq!(
            grid.valid_count(),
            floor,
            "valid_count (finite) == the clear-air floor cells"
        );
    }

    /// Polar→Cartesian: a pixel at a known bearing/range must sample
    /// the bin matching its ground distance. The output bbox is a
    /// small box just east of the site; the rightmost pixels are
    /// farther out, so they sample higher bin indices.
    #[test]
    fn polar_sample_maps_distance_to_bin() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let vol = synthetic_volume(site_lon, site_lat);
        seed_synthetic(TEST_FILE);

        // A box from the site eastward ~50 km. With 1 km bins the
        // sampled value at each pixel equals its ground-distance / 1000.
        let dlon_50km = 50_000.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let bbox = [
            site_lon,
            site_lat - 0.001,
            site_lon + dlon_50km,
            site_lat + 0.001,
        ];
        let tile = polar_sample(
            &vol,
            TEST_FILE,
            test_pixels(),
            "DBZH",
            bbox,
            50,
            1,
            &OutputCrs::Wgs84,
            None,
            ResamplingMethod::Bilinear,
        )
        .unwrap();

        assert_eq!(tile.values.len(), 50);
        // Leftmost pixel ≈ at the site → bin 0.
        let first = tile
            .values
            .value_at(0)
            .expect("near-site pixel should sample");
        assert!(first < 2.0, "near-site pixel ≈ bin 0, got {first}");
        // Rightmost pixel ≈ 50 km out → bin ≈ 49.
        let last = tile.values.value_at(49).expect("far pixel should sample");
        assert!(
            (45.0..=50.0).contains(&last),
            "far pixel ≈ bin 49, got {last}"
        );
        // Values increase monotonically with eastward distance.
        for w in tile
            .values
            .iter_values()
            .flatten()
            .collect::<Vec<_>>()
            .windows(2)
        {
            assert!(w[0] <= w[1], "bin index must rise with distance");
        }
    }

    /// The coarse ENU-offset grid (#268) reproduces the per-pixel reference
    /// sampler within its sub-bin error budget — the projection optimisation is
    /// numerically faithful, not merely "renders something". The synthetic raw
    /// value equals the bin index, so a ≤ 0.2-bin position error bounds the
    /// value error. Checked on both the linear `Wgs84` axes and the non-linear
    /// `WebMercator` axes (the production web-client CRS, where `out_to_world`
    /// curves and the adaptive grid has to refine hardest).
    #[test]
    fn polar_sample_grid_matches_per_pixel_reference() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let vol = synthetic_volume(site_lon, site_lat);
        seed_synthetic(TEST_FILE);
        let sweep = &vol.sweeps[0];
        let moment = &sweep.moments[0];
        let raw = synthetic_raw();
        let origin = OriginTrig::new(site_lon, site_lat);

        // A box NE of the site, within the 100 km sweep, spanning many rays/bins.
        let bbox = [
            site_lon + 0.05,
            site_lat + 0.05,
            site_lon + 0.5,
            site_lat + 0.5,
        ];
        let (w, h) = (40u32, 40u32);

        for (label, output_crs) in [
            ("Wgs84", OutputCrs::Wgs84),
            ("WebMercator", OutputCrs::WebMercator),
        ] {
            let tile = polar_sample(
                &vol,
                TEST_FILE,
                test_pixels(),
                "DBZH",
                bbox,
                w,
                h,
                &output_crs,
                None,
                // Compared against the bilinear per-pixel reference below.
                ResamplingMethod::Bilinear,
            )
            .unwrap();

            let mut max_diff = 0.0_f64;
            let mut compared = 0usize;
            // Pixels the per-pixel reference samples but the grid drops: a coarse
            // grid must not shrink coverage (beyond a ≤ 1-bin boundary slop).
            let mut grid_dropped = 0usize;
            for oy in 0..h {
                for ox in 0..w {
                    let frac_x = (ox as f64 + 0.5) / w as f64;
                    let frac_y = (oy as f64 + 0.5) / h as f64;
                    let (lon, lat) = output_crs.project_node(bbox, frac_x, frac_y);
                    let reference =
                        sample_sweep_moment_bilinear(sweep, moment, &raw, &origin, lon, lat);
                    let grid = tile.values.value_at((oy * w + ox) as usize);
                    match (grid, reference) {
                        (Some(g), Some(r)) => {
                            max_diff = max_diff.max((g - r).abs());
                            compared += 1;
                        }
                        (None, Some(_)) => grid_dropped += 1,
                        _ => {}
                    }
                }
            }
            assert!(
                compared > 100,
                "{label}: most pixels should sample in both paths, got {compared}"
            );
            assert!(
                max_diff < 0.5,
                "{label}: grid vs per-pixel reference max value diff {max_diff} exceeds budget"
            );
            assert!(
                grid_dropped <= 2,
                "{label}: grid dropped {grid_dropped} pixels the reference sampled"
            );
        }
    }

    /// A pixel beyond the sweep's maximum range samples `None`.
    #[test]
    fn polar_sample_beyond_range_is_none() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let vol = synthetic_volume(site_lon, site_lat); // 100 bins × 1 km = 100 km
        seed_synthetic(TEST_FILE);

        // 300 km east — well past the 100 km sweep.
        let dlon = 300_000.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let bbox = [
            site_lon + dlon - 0.01,
            site_lat - 0.001,
            site_lon + dlon + 0.01,
            site_lat + 0.001,
        ];
        let tile = polar_sample(
            &vol,
            TEST_FILE,
            test_pixels(),
            "DBZH",
            bbox,
            4,
            1,
            &OutputCrs::Wgs84,
            None,
            ResamplingMethod::Nearest,
        )
        .unwrap();
        assert!(
            tile.values.iter_values().all(|v| v.is_none()),
            "pixels past max range must be None"
        );
    }

    /// Build a single moment (metadata) plus its raw `[ray, bin]` pixel
    /// array, where each cell is `set(ray, bin)`.
    fn moment_with(
        nrays: usize,
        nbins: usize,
        set: impl Fn(usize, usize) -> u16,
    ) -> (PolarMoment, RawPixels) {
        let mut data = Array2::<u16>::zeros((nrays, nbins));
        for r in 0..nrays {
            for b in 0..nbins {
                data[(r, b)] = set(r, b);
            }
        }
        let moment = PolarMoment {
            quantity: "DBZH".to_string(),
            gain: 1.0,
            offset: 0.0,
            nodata: 65_535.0,
            undetect: 65_534.0,
            dataset_path: SYNTHETIC_DS.to_string(),
            cell_bytes: 2,
            spans: None,
            quality: Vec::new(),
        };
        (moment, RawPixels::U16(data))
    }

    /// Bilinear blends across the two straddling rays (the anti-spoke
    /// fix, #186): a point halfway between ray 0 (20) and ray 1 (40) at
    /// bin 10 samples the mean, 30 — not one ray's value.
    #[test]
    fn bilinear_cell_blends_adjacent_rays() {
        let (m, px) = moment_with(360, 20, |r, b| match (r, b) {
            (0, 10) => 20,
            (1, 10) => 40,
            _ => 0,
        });
        let v = bilinear_cell(&px, &m, 360, 20, 1.0, 10.5).unwrap();
        assert!((v - 30.0).abs() < 1e-9, "ray blend (20+40)/2, got {v}");
    }

    /// The azimuth axis wraps at the 0°/360° seam: ray 359 and ray 0
    /// blend for a point on either side of it.
    #[test]
    fn bilinear_cell_wraps_azimuth_seam() {
        let (m, px) = moment_with(360, 20, |r, b| match (r, b) {
            (359, 10) => 10,
            (0, 10) => 30,
            _ => 0,
        });
        for (ray_f, expected) in [(359.75, 15.0), (0.0, 20.0), (0.25, 25.0)] {
            let v = bilinear_cell(&px, &m, 360, 20, ray_f, 10.5).unwrap();
            assert!((v - expected).abs() < 1e-9, "ray {ray_f}: got {v}");
        }
    }

    /// A `nodata`/`undetect` neighbour is dropped and the weights are
    /// renormalised over the valid cells — so a masked ray never darkens
    /// valid output (a 50/50 blend with a masked cell returns the valid
    /// value, not half of it).
    #[test]
    fn bilinear_cell_renormalises_over_masked_neighbours() {
        let (m, px) = moment_with(360, 20, |r, b| match (r, b) {
            (0, 10) => 20,
            (1, 10) => 65_535, // nodata
            _ => 0,
        });
        let v = bilinear_cell(&px, &m, 360, 20, 1.0, 10.5).unwrap();
        assert!(
            (v - 20.0).abs() < 1e-9,
            "masked neighbour renormalised away, got {v}"
        );
    }

    /// Every contributing neighbour masked → `None` (transparent).
    #[test]
    fn bilinear_cell_all_masked_is_none() {
        let (m, px) = moment_with(360, 20, |_, b| if b == 10 { 65_535 } else { 0 });
        assert!(bilinear_cell(&px, &m, 360, 20, 1.0, 10.5).is_none());
    }

    /// A range-edge neighbour (bin -1, or bin `nbins`) is dropped, not read
    /// out of bounds: the half bin next to the radar reads bin 0 and the
    /// outermost half bin the last one, blended across rays only.
    #[test]
    fn bilinear_cell_drops_range_edge_neighbour() {
        let (m, px) = moment_with(360, 20, |r, b| match b {
            0 => 10 + r as u16,
            19 => 40 + r as u16,
            _ => 0,
        });
        for (bin_f, base) in [(0.0, 10.0), (0.25, 10.0), (19.75, 40.0), (19.999, 40.0)] {
            let v = bilinear_cell(&px, &m, 360, 20, 5.5, bin_f).unwrap();
            assert!((v - (base + 5.0)).abs() < 1e-9, "bin {bin_f}: got {v}");
            let v = bilinear_cell(&px, &m, 360, 20, 6.0, bin_f).unwrap();
            assert!((v - (base + 5.5)).abs() < 1e-9, "bin {bin_f}: got {v}");
        }
    }

    /// The centre of a cell reads that cell's own value, on every ray and
    /// bin, the seam and range edges included.
    #[test]
    fn bilinear_cell_centre_is_the_cell() {
        let (m, px) = moment_with(36, 20, |r, b| (r * 100 + b) as u16);
        for ray in 0..36 {
            for bin in 0..20 {
                let v = bilinear_cell(&px, &m, 36, 20, ray as f64 + 0.5, bin as f64 + 0.5);
                assert_eq!(v, Some((ray * 100 + bin) as f64), "ray {ray} bin {bin}");
            }
        }
    }

    /// The bilinear render is registered as the nearest one: a pixel whose
    /// centre is a cell's centre draws that cell's value under both.
    #[test]
    fn polar_sample_bilinear_and_nearest_agree_at_a_cell_centre() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let vol = synthetic_volume(site_lon, site_lat); // 1° rays, 1 km bins
        let (_, px) = moment_with(360, 100, |r, b| (r * 100 + b) as u16);
        let file_id = unique_file_id();
        pixel_cache().insert(&file_id, SYNTHETIC_DS, std::sync::Arc::new(px));
        for (ray, bin) in [(0usize, 10usize), (90, 0), (200, 50), (359, 99)] {
            // The great-circle destination at the cell's centre.
            let az = (ray as f64 + 0.5).to_radians();
            let d = (bin as f64 + 0.5) * 1_000.0 / EARTH_RADIUS_M;
            let lat1 = site_lat.to_radians();
            let lat = (lat1.sin() * d.cos() + lat1.cos() * d.sin() * az.cos()).asin();
            let lon = site_lon
                + (az.sin() * d.sin() * lat1.cos())
                    .atan2(d.cos() - lat1.sin() * lat.sin())
                    .to_degrees();
            let lat = lat.to_degrees();
            let bbox = [lon - 1e-6, lat - 1e-6, lon + 1e-6, lat + 1e-6];
            for method in [ResamplingMethod::Nearest, ResamplingMethod::Bilinear] {
                let tile = polar_sample(
                    &vol,
                    &file_id,
                    test_pixels(),
                    "DBZH",
                    bbox,
                    1,
                    1,
                    &OutputCrs::Wgs84,
                    None,
                    method,
                )
                .unwrap();
                let v = tile.values.value_at(0).expect("in range");
                let expected = (ray * 100 + bin) as f64;
                assert!(
                    (v - expected).abs() < 0.1,
                    "{method:?} ray {ray} bin {bin}: expected {expected}, got {v}"
                );
            }
        }
    }

    /// End-to-end: the bilinear sampler returns a *fractional* bin value
    /// where the nearest-neighbour sampler floors — confirming the
    /// interpolation is wired into the render path. A bin's value sits at
    /// its centre: bin 10's at 10.5 km.
    #[test]
    fn sample_sweep_moment_bilinear_vs_nearest() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let vol = synthetic_volume(site_lon, site_lat); // raw[ray][bin]=bin, 1 km bins
        let sweep = &vol.sweeps[0];
        let moment = &sweep.moments[0];
        // 10.75 km due east: a quarter of the way from bin 10's centre to
        // bin 11's.
        let dlon = 10_750.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let (lon, lat) = (site_lon + dlon, site_lat);
        let bilinear = sample_sweep_moment_bilinear(
            sweep,
            moment,
            &synthetic_raw(),
            &OriginTrig::new(site_lon, site_lat),
            lon,
            lat,
        )
        .expect("bilinear sample");
        let nearest = sample_sweep_moment(
            sweep,
            moment,
            &synthetic_raw(),
            site_lon,
            site_lat,
            lon,
            lat,
        )
        .expect("nn sample");
        assert!(
            (bilinear - 10.25).abs() < 0.05,
            "bilinear interpolates to ≈ 10.25, got {bilinear}"
        );
        assert_eq!(nearest, 10.0, "nearest floors to bin 10");
    }

    /// The bilinear sampler carries the same malformed-`rscale` guard as
    /// `sample_polar_slant`: a zero / negative / non-finite `rscale`
    /// yields `None`, not a sample from the wrong (or NaN) range gate.
    #[test]
    fn sample_sweep_moment_bilinear_rejects_malformed_rscale() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let mut vol = synthetic_volume(site_lon, site_lat);
        let dlon = 10_000.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let (lon, lat) = (site_lon + dlon, site_lat);
        // Baseline: well-formed sweep samples.
        assert!(sample_sweep_moment_bilinear(
            &vol.sweeps[0],
            &vol.sweeps[0].moments[0],
            &synthetic_raw(),
            &OriginTrig::new(site_lon, site_lat),
            lon,
            lat
        )
        .is_some());
        for bad in [0.0_f64, -1_000.0, f64::NAN, f64::INFINITY] {
            vol.sweeps[0].rscale = bad;
            assert!(
                sample_sweep_moment_bilinear(
                    &vol.sweeps[0],
                    &vol.sweeps[0].moments[0],
                    &synthetic_raw(),
                    &OriginTrig::new(site_lon, site_lat),
                    lon,
                    lat
                )
                .is_none(),
                "rscale={bad} must yield None"
            );
        }
    }

    /// The nearest-neighbour EDR sampler carries the malformed-`rscale`
    /// guard too: `rscale = 0`/NaN must not slip a `NaN as i64 == 0` cast
    /// past the bounds check and return bin-0 data for every point.
    #[test]
    fn sample_sweep_moment_rejects_malformed_rscale() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let mut vol = synthetic_volume(site_lon, site_lat);
        let dlon = 10_000.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let (lon, lat) = (site_lon + dlon, site_lat);
        assert!(sample_sweep_moment(
            &vol.sweeps[0],
            &vol.sweeps[0].moments[0],
            &synthetic_raw(),
            site_lon,
            site_lat,
            lon,
            lat
        )
        .is_some());
        for bad in [0.0_f64, -1_000.0, f64::NAN, f64::INFINITY] {
            vol.sweeps[0].rscale = bad;
            assert!(
                sample_sweep_moment(
                    &vol.sweeps[0],
                    &vol.sweeps[0].moments[0],
                    &synthetic_raw(),
                    site_lon,
                    site_lat,
                    lon,
                    lat
                )
                .is_none(),
                "rscale={bad} must yield None"
            );
        }
    }

    /// End-to-end ray-blending guard (#186). The fixture's value depends
    /// only on the *ray* (`raw[ray][bin] = ray`), so nearest-neighbour
    /// sampling can only return integer ray indices — the bilinear render
    /// blends adjacent rays into fractional values. A regression of
    /// `polar_sample` back to `sample_sweep_moment` would make every
    /// output pixel integer-valued; this catches that.
    #[test]
    fn polar_sample_blends_across_rays_end_to_end() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let (nrays, nbins) = (360usize, 100usize);
        let mut data = Array2::<u16>::zeros((nrays, nbins));
        for r in 0..nrays {
            for b in 0..nbins {
                data[(r, b)] = r as u16; // value = ray index, constant across bins
            }
        }
        // This test uses a custom pixel array (value = ray index), divergent
        // from the standard `synthetic_raw()`. It MUST live under a unique key
        // so it neither clobbers nor is clobbered by the default-seed tests
        // sharing the global cache (PR #290 review).
        let file_id = unique_file_id();
        pixel_cache().insert(
            &file_id,
            SYNTHETIC_DS,
            std::sync::Arc::new(RawPixels::U16(data)),
        );
        let moment = PolarMoment {
            quantity: "DBZH".to_string(),
            gain: 1.0,
            offset: 0.0,
            nodata: 65_535.0,
            undetect: 65_534.0,
            dataset_path: SYNTHETIC_DS.to_string(),
            cell_bytes: 2,
            spans: None,
            quality: Vec::new(),
        };
        let sweep = Sweep {
            elangle: 0.5,
            nbins,
            nrays,
            rscale: 1_000.0,
            rstart: 0.0,
            a1gate: 0,
            how: Default::default(),
            quality: Vec::new(),
            moments: vec![moment],
        };
        let vol = PolarVolume {
            site: RadarSite {
                lon: site_lon,
                lat: site_lat,
                height: 100.0,
                nod: Some("test".to_string()),
                plc: None,
                wmo: None,
            },
            time: Utc::now(),
            object: "PVOL".to_string(),
            sweeps: vec![sweep],
            file_len: 0,
            version: None,
            revision: 0,
        };
        // A box NE of the site spanning many azimuths within range.
        let bbox = [
            site_lon + 0.02,
            site_lat + 0.02,
            site_lon + 0.25,
            site_lat + 0.25,
        ];
        let tile = polar_sample(
            &vol,
            &file_id,
            test_pixels(),
            "DBZH",
            bbox,
            24,
            24,
            &OutputCrs::Wgs84,
            None,
            ResamplingMethod::Bilinear,
        )
        .unwrap();
        // Value varies only by ray, so any fractional pixel proves the
        // render blended across rays — impossible for nearest-neighbour.
        let fractional = tile
            .values
            .iter_values()
            .flatten()
            .any(|v| (v - v.round()).abs() > 1e-6);
        assert!(
            fractional,
            "bilinear render must blend adjacent rays into fractional values"
        );
    }

    /// Companion to `polar_sample_blends_across_rays_end_to_end`: with the
    /// **default** [`ResamplingMethod::Nearest`], the same ray-only field
    /// (`raw[ray][bin] = ray`) must render with **no** blending — every
    /// sampled value is an exact integer ray index (the discrete bins stay
    /// visible). This locks in the nearest default and guards against an
    /// accidental flip back to unconditional bilinear (#186).
    #[test]
    fn polar_sample_nearest_does_not_blend_rays() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let (nrays, nbins) = (360usize, 100usize);
        let mut data = Array2::<u16>::zeros((nrays, nbins));
        for r in 0..nrays {
            for b in 0..nbins {
                data[(r, b)] = r as u16; // value = ray index, constant across bins
            }
        }
        let file_id = unique_file_id();
        pixel_cache().insert(
            &file_id,
            SYNTHETIC_DS,
            std::sync::Arc::new(RawPixels::U16(data)),
        );
        let moment = PolarMoment {
            quantity: "DBZH".to_string(),
            gain: 1.0,
            offset: 0.0,
            nodata: 65_535.0,
            undetect: 65_534.0,
            dataset_path: SYNTHETIC_DS.to_string(),
            cell_bytes: 2,
            spans: None,
            quality: Vec::new(),
        };
        let sweep = Sweep {
            elangle: 0.5,
            nbins,
            nrays,
            rscale: 1_000.0,
            rstart: 0.0,
            a1gate: 0,
            how: Default::default(),
            quality: Vec::new(),
            moments: vec![moment],
        };
        let vol = PolarVolume {
            site: RadarSite {
                lon: site_lon,
                lat: site_lat,
                height: 100.0,
                nod: Some("test".to_string()),
                plc: None,
                wmo: None,
            },
            time: Utc::now(),
            object: "PVOL".to_string(),
            sweeps: vec![sweep],
            file_len: 0,
            version: None,
            revision: 0,
        };
        let bbox = [
            site_lon + 0.02,
            site_lat + 0.02,
            site_lon + 0.25,
            site_lat + 0.25,
        ];
        let tile = polar_sample(
            &vol,
            &file_id,
            test_pixels(),
            "DBZH",
            bbox,
            24,
            24,
            &OutputCrs::Wgs84,
            None,
            ResamplingMethod::Nearest,
        )
        .unwrap();
        // Every sampled value is the raw ray index — an exact integer. A
        // single fractional value would mean the render blended rays.
        let sampled = tile.values.iter_values().flatten().count();
        assert!(sampled > 0, "expected some in-range pixels to sample");
        assert!(
            tile.values
                .iter_values()
                .flatten()
                .all(|v| (v - v.round()).abs() < 1e-9),
            "nearest render must return raw cell values with no blending"
        );
    }

    /// An absent quantity is an `InvalidParameter` error, not a panic.
    #[test]
    fn polar_sample_unknown_quantity_errors() {
        let vol = synthetic_volume(25.0, 60.0);
        seed_synthetic(TEST_FILE);
        // `RasterTile` has no `Debug`, so match rather than `unwrap_err`.
        match polar_sample(
            &vol,
            TEST_FILE,
            test_pixels(),
            "VRADH",
            [24.0, 59.0, 26.0, 61.0],
            4,
            4,
            &OutputCrs::Wgs84,
            None,
            ResamplingMethod::Nearest,
        ) {
            Err(DataServerError::InvalidParameter(_)) => {}
            Err(other) => panic!("expected InvalidParameter, got {other:?}"),
            Ok(_) => panic!("expected an error for an absent quantity"),
        }
    }

    /// `site_coverage_bbox` brackets the centre and widens with radius.
    #[test]
    fn site_coverage_bbox_brackets_centre() {
        let [w, s, e, n] = site_coverage_bbox(25.0, 60.0, 250_000.0);
        assert!(w < 25.0 && e > 25.0 && s < 60.0 && n > 60.0);
        // ~250 km ≈ 2.25° of latitude.
        assert!((n - s - 4.5).abs() < 0.5, "lat span ≈ 4.5°, got {}", n - s);
    }

    // -----------------------------------------------------------------
    // build_source — source selection + config validation
    // -----------------------------------------------------------------

    /// Minimal `OdimConfig` with every field defaulted; tests override
    /// only the fields they exercise.
    fn empty_config() -> ds_core::config::OdimConfig {
        ds_core::config::OdimConfig {
            filename_template: None,
            filename_pattern: None,
            timestamp_format: None,
            parameter: None,
            unit: None,
            nodata: None,
            gain: None,
            offset: None,
            poll_interval_secs: 30,
            max_files: None,
            endpoint: None,
            bucket: None,
            prefix_pattern: None,
            time_window: None,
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

    /// With no `endpoint`/`bucket`, `build_source` selects a local
    /// directory source from `data_path`.
    #[test]
    fn build_source_selects_local_when_no_s3_fields() {
        let config = empty_config();
        match build_source("c", Some("/some/dir"), &config).unwrap() {
            Source::Local { data_dir, .. } => assert_eq!(data_dir, PathBuf::from("/some/dir")),
            Source::Remote { .. } => panic!("expected a Local source"),
        }
    }

    /// A missing `data_path` with no S3 fields is `NoSource`.
    #[test]
    fn build_source_no_path_no_s3_is_no_source() {
        let config = empty_config();
        assert!(matches!(
            build_source("c", None, &config),
            Err(EngineError::NoSource)
        ));
    }

    /// `endpoint` + `bucket` + `prefix_pattern` selects a remote source.
    #[test]
    fn build_source_selects_remote_with_full_s3_config() {
        let mut config = empty_config();
        config.endpoint = Some("https://s3-eu-west-1.amazonaws.com".into());
        config.bucket = Some("fmi-opendata-radar-volume-hdf5".into());
        config.prefix_pattern = Some("%Y/%m/%d/fivih/".into());
        config.time_window = Some("-PT3H".into());
        match build_source("c", None, &config).unwrap() {
            Source::Remote {
                bucket,
                prefix_pattern,
                time_window,
                ..
            } => {
                assert_eq!(bucket, "fmi-opendata-radar-volume-hdf5");
                assert_eq!(prefix_pattern, "%Y/%m/%d/fivih/");
                assert!(time_window.is_some());
            }
            Source::Local { .. } => panic!("expected a Remote source"),
        }
    }

    /// An S3 source without `prefix_pattern` is rejected — it would
    /// otherwise list the whole bucket on every poll.
    #[test]
    fn build_source_s3_without_prefix_pattern_errors() {
        let mut config = empty_config();
        config.endpoint = Some("https://s3-eu-west-1.amazonaws.com".into());
        config.bucket = Some("fmi-opendata-radar-volume-hdf5".into());
        assert!(matches!(
            build_source("c", None, &config),
            Err(EngineError::MissingPrefixPattern)
        ));
    }

    /// A `prefix_pattern` discovery cannot expand is a load error, not a
    /// panic on the first poll: hourly templates need a `time_window`.
    #[test]
    fn build_source_validates_prefix_pattern() {
        let s3 = |prefix: &str, time_window: Option<&str>| {
            let mut config = empty_config();
            config.endpoint = Some("https://s3-eu-west-1.amazonaws.com".into());
            config.bucket = Some("fmi-opendata-radar-volume-hdf5".into());
            config.prefix_pattern = Some(prefix.into());
            config.time_window = time_window.map(Into::into);
            build_source("c", None, &config)
        };
        assert!(s3("%Y/%m/%d/%H/fivih/", Some("-PT3H")).is_ok());
        assert!(matches!(
            s3("%Y/%m/%d/%H/fivih/", None),
            Err(EngineError::Storage(_))
        ));
        assert!(matches!(
            s3("%Y/%m/%d/%M/", Some("-PT3H")),
            Err(EngineError::Storage(_))
        ));
    }

    /// Setting exactly one of `endpoint` / `bucket` is a config error,
    /// not a silent fallback to the local source.
    #[test]
    fn build_source_endpoint_xor_bucket_errors() {
        let mut endpoint_only = empty_config();
        endpoint_only.endpoint = Some("https://s3.example.com".into());
        assert!(matches!(
            build_source("c", Some("/dir"), &endpoint_only),
            Err(EngineError::IncompleteS3Config)
        ));

        let mut bucket_only = empty_config();
        bucket_only.bucket = Some("some-bucket".into());
        assert!(matches!(
            build_source("c", Some("/dir"), &bucket_only),
            Err(EngineError::IncompleteS3Config)
        ));
    }

    /// `ScanDepth::Bootstrap` returns the newest object per site (one
    /// volume per radar), while `Full` returns every in-window file.
    /// Drives the real remote enumeration over a `LocalFileSystem`-backed
    /// `DataStore` (the offline-remote trick); `enumerate_remote` only
    /// lists keys and parses filename timestamps — it does not open the
    /// HDF5 — so plain placeholder files exercise the reduction without a
    /// real fixture, and the test runs in CI.
    ///
    /// Crucially, `fikor`'s newest upload (00:05) *lags* `fivih`'s (00:10):
    /// a "latest N slots" rule would miss `fikor`, but newest-per-site must
    /// still discover it — the staggered-upload case from the live test.
    #[test]
    fn enumerate_remote_bootstrap_keeps_newest_volume_per_site() {
        let dir = tempfile::tempdir().unwrap();
        // fivih: 3 slots (newest 00:10). fikor: 2 slots (newest 00:05, lags).
        for slot in ["202605150000", "202605150005", "202605150010"] {
            std::fs::write(dir.path().join(format!("{slot}_fivih_PVOL.h5")), b"x").unwrap();
        }
        for slot in ["202605150000", "202605150005"] {
            std::fs::write(dir.path().join(format!("{slot}_fikor_PVOL.h5")), b"x").unwrap();
        }
        let (store, _) =
            ds_storage::build_store(dir.path().canonicalize().unwrap().to_str().unwrap()).unwrap();

        // Full: every file. `time_window: None` so `Utc::now()`-relative
        // filtering doesn't drop the (necessarily past-dated) fixtures.
        let full = enumerate_remote("t", &store, "", &None, ScanDepth::Full)
            .unwrap()
            .pending;
        assert_eq!(full.len(), 5, "Full scan must enumerate every volume");

        // Bootstrap: exactly one (the newest) per site.
        let boot = enumerate_remote("t", &store, "", &None, ScanDepth::Bootstrap)
            .unwrap()
            .pending;
        let mut ids: Vec<&str> = boot.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec![
                "202605150005_fikor_PVOL.h5", // fikor's newest, even though it lags
                "202605150010_fivih_PVOL.h5", // fivih's newest
            ],
            "Bootstrap keeps exactly the newest volume per site"
        );
    }

    /// A publisher's in-progress volume (`.name.h5`, truncated) and
    /// temp-suffixed copies next to a finished volume: both enumerations
    /// return only the finished one, so the partial file is never fetched
    /// or HDF5-parsed (#1009).
    #[test]
    fn enumerations_skip_in_progress_volumes() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "202605150000_fivih_PVOL.h5",
            ".202605150005_fivih_PVOL.h5",
            "202605150010_fivih_PVOL.h5.part",
            "202605150010_fivih_PVOL.H5.tmp",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let root = dir.path().canonicalize().unwrap();
        let basename = |id: &str| id.rsplit('/').next().unwrap().to_string();

        let local = enumerate_local("t", &root).unwrap();
        let local: Vec<String> = local.iter().map(|p| basename(&p.id)).collect();
        assert_eq!(local, ["202605150000_fivih_PVOL.h5"]);

        let (store, _) = ds_storage::build_store(root.to_str().unwrap()).unwrap();
        let remote = enumerate_remote("t", &store, "", &None, ScanDepth::Full)
            .unwrap()
            .pending;
        let remote: Vec<String> = remote.iter().map(|p| basename(&p.id)).collect();
        assert_eq!(remote, ["202605150000_fivih_PVOL.h5"]);
    }

    /// rsync `--delay-updates` stages volumes under their final names in a
    /// `.~tmp~/` folder, and the remote LIST is recursive: a volume there,
    /// at any depth below the prefix, is never fetched. The prefix's own dot
    /// folder and a normal subfolder hide nothing; the local enumeration
    /// never descends (#1029).
    #[test]
    fn enumerations_skip_volumes_in_hidden_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let base = root.join(".archive/pvol");
        for name in [
            "202605150000_fivih_PVOL.h5",
            "fivih/202605150005_fivih_PVOL.h5",
            ".~tmp~/202605150010_fivih_PVOL.h5",
            "fivih/.~tmp~/202605150015_fivih_PVOL.h5",
        ] {
            let path = base.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let basename = |id: &str| id.rsplit('/').next().unwrap().to_string();

        let (store, _) = ds_storage::build_store(root.to_str().unwrap()).unwrap();
        let remote = enumerate_remote("t", &store, ".archive/pvol", &None, ScanDepth::Full)
            .unwrap()
            .pending;
        let mut remote: Vec<String> = remote.iter().map(|p| basename(&p.id)).collect();
        remote.sort();
        assert_eq!(
            remote,
            ["202605150000_fivih_PVOL.h5", "202605150005_fivih_PVOL.h5"]
        );

        let local = enumerate_local("t", &base).unwrap();
        let local: Vec<String> = local.iter().map(|p| basename(&p.id)).collect();
        assert_eq!(local, ["202605150000_fivih_PVOL.h5"]);
    }

    #[test]
    fn volume_names_are_h5_files_that_are_not_temporary() {
        assert!(is_volume_name("202605150000_fivih_PVOL.h5"));
        assert!(is_volume_name("dkste_202512150405.vol.H5"));
        assert!(!is_volume_name(".202605150000_fivih_PVOL.h5"));
        assert!(!is_volume_name("202605150000_fivih_PVOL.h5.part"));
        assert!(!is_volume_name("202605150000_fivih_PVOL.hdf"));
        assert!(!is_volume_name("h5"));
    }

    /// The pre-fetch window filter hinges on reading a timestamp from
    /// the object key — for both the FMI (timestamp-leading) and DMI
    /// (timestamp-trailing) filename layouts.
    #[test]
    fn parse_key_timestamp_handles_fmi_and_dmi_layouts() {
        // FMI: timestamp leads the basename.
        let fmi = parse_key_timestamp("2026/05/15/fivih/202605150000_fivih_PVOL.h5")
            .expect("FMI key timestamp");
        assert_eq!(fmi.to_rfc3339(), "2026-05-15T00:00:00+00:00");

        // DMI: timestamp follows the station code.
        let dmi = parse_key_timestamp("dkste_202512150405.vol.h5").expect("DMI key timestamp");
        assert_eq!(dmi.to_rfc3339(), "2025-12-15T04:05:00+00:00");

        // No ≥12-digit run, or an unparseable stamp → None (the file
        // then falls through to the post-parse window filter).
        assert!(parse_key_timestamp("radar_volume.h5").is_none());
        assert!(parse_key_timestamp("999999999999_x.h5").is_none());
    }

    // --- EdrEngine helpers -------------------------------------------------

    /// Wrap a synthetic volume in a `VolumeEntry` for catalog tests, and
    /// seed the lazy-pixel cache for it so samplers over this entry resolve
    /// the synthetic array without touching the (nonexistent) source.
    fn entry(volume: PolarVolume, id: &str) -> VolumeEntry {
        seed_synthetic(id);
        VolumeEntry {
            id: id.to_string(),
            volume: Arc::new(volume),
        }
    }

    /// With a pinned `z` level, `site_coverages` yields one `PointSeries`
    /// at the queried point, with one time-aligned range per quantity.
    #[test]
    fn site_coverages_level_yields_point_series() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let volumes = vec![entry(synthetic_volume(site_lon, site_lat), "v0")];
        // 10.5 km due east — safely mid-bin 10 of the 1 km-spaced sweep,
        // so the sampled bin index is robust against rounding.
        let dlon = 10_500.0 / (EARTH_RADIUS_M * site_lat.to_radians().cos()) * 180.0
            / std::f64::consts::PI;
        let covs = site_coverages(
            &volumes,
            test_pixels(),
            site_lon + dlon,
            site_lat,
            None,
            None,
            Some(&[0.5]),
        )
        .unwrap();
        assert_eq!(covs.len(), 1);
        match &covs[0].domain {
            DomainDescription::PointSeries { x, y, t, z } => {
                assert!((x - (site_lon + dlon)).abs() < 1e-9);
                assert!((y - site_lat).abs() < 1e-9);
                assert_eq!(t.len(), 1);
                assert_eq!(z.as_ref().expect("z axis").values, vec![0.5]);
            }
            _ => panic!("expected PointSeries"),
        }
        let dbzh = covs[0].ranges.get("DBZH").expect("DBZH range");
        assert_eq!(dbzh.shape, vec![1]);
        assert_eq!(dbzh.axis_names, vec!["t".to_string()]);
        // raw[ray][bin] = bin, gain 1 → the sampled value is the bin
        // index, i.e. ground distance / 1 km.
        assert_eq!(dbzh.values[0], Some(10.0));
        assert!(covs[0].parameters.contains_key("DBZH"));
    }

    /// With no `z`, `site_coverages` yields one `VerticalProfile` per
    /// timestep, with the sweep angles as the `z` axis.
    #[test]
    fn site_coverages_no_z_yields_vertical_profile() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let volumes = vec![entry(synthetic_volume(site_lon, site_lat), "v0")];
        let covs = site_coverages(
            &volumes,
            test_pixels(),
            site_lon,
            site_lat,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(covs.len(), 1);
        match &covs[0].domain {
            DomainDescription::VerticalProfile { z, .. } => {
                assert_eq!(z.values, vec![0.5]);
            }
            _ => panic!("expected VerticalProfile"),
        }
        assert_eq!(
            covs[0].ranges.get("DBZH").expect("DBZH range").shape,
            vec![1]
        );
    }

    /// A radar running split cuts has two sweeps at the same nominal
    /// elevation angle. The `VerticalProfile` `z` axis must collapse
    /// them to distinct values — CoverageJSON axis values are
    /// `uniqueItems` — and the per-quantity range must shrink to match,
    /// sampling each angle from whichever sweep carries the quantity.
    #[test]
    fn volume_profile_dedups_split_cut_elevation_angles() {
        let (site_lon, site_lat) = (25.0, 60.0);
        // A real FMI scan strategy: two sweeps at 2.0° (a surveillance
        // cut carrying DBZH, a Doppler cut carrying VRADH).
        let mut vol = synthetic_volume(site_lon, site_lat);
        let make_sweep = |elangle: f64, quantity: &str| {
            let mut s = vol.sweeps[0].clone();
            s.elangle = elangle;
            s.moments[0].quantity = quantity.to_string();
            s
        };
        vol.sweeps = vec![
            make_sweep(0.5, "DBZH"),
            make_sweep(2.0, "DBZH"),
            make_sweep(2.0, "VRADH"),
            make_sweep(5.0, "DBZH"),
        ];

        // Sample a point ~2.8 km from the site, well within every sweep's
        // range, querying both quantities at once.
        let profile = volume_profile(
            &entry(vol, "v0"),
            test_pixels(),
            site_lon + 0.05,
            site_lat,
            &["DBZH".to_string(), "VRADH".to_string()],
        )
        .unwrap()
        .expect("finite sweeps must produce a coverage");
        match &profile.domain {
            DomainDescription::VerticalProfile { z, .. } => {
                assert_eq!(z.values, vec![0.5, 2.0, 5.0], "z axis must be deduped");
            }
            _ => panic!("expected VerticalProfile"),
        }

        // DBZH lives on a cut at every angle → a sample at each z level.
        let dbzh = profile.ranges.get("DBZH").expect("DBZH range");
        assert_eq!(
            dbzh.shape,
            vec![3],
            "range shape follows the deduped z axis"
        );
        assert!(
            dbzh.values.iter().all(Option::is_some),
            "DBZH sampled at every level, got {:?}",
            dbzh.values
        );

        // VRADH lives only on the Doppler cut at 2.0°. Even though a DBZH cut
        // shares that angle, the per-angle search must pick the VRADH-carrying
        // sibling — so only the z=2.0 entry is populated, proving split-cut
        // selection is per-quantity (not "first sweep at the angle wins").
        let vradh = profile.ranges.get("VRADH").expect("VRADH range");
        assert_eq!(vradh.shape, vec![3]);
        assert!(vradh.values[0].is_none(), "no VRADH cut at 0.5°");
        assert!(
            vradh.values[1].is_some(),
            "VRADH cut at 2.0° must be sampled"
        );
        assert!(vradh.values[2].is_none(), "no VRADH cut at 5.0°");
    }

    /// A malformed sweep with a NaN elevation must be dropped from the z
    /// axis — a NaN there serialises to JSON `null` and breaks CoverageJSON's
    /// numeric axis.
    #[test]
    fn volume_profile_drops_nan_elevation() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let mut vol = synthetic_volume(site_lon, site_lat);
        let mut nan_sweep = vol.sweeps[0].clone();
        nan_sweep.elangle = f64::NAN;
        vol.sweeps.push(nan_sweep);

        let profile = volume_profile(
            &entry(vol, "v0"),
            test_pixels(),
            site_lon,
            site_lat,
            &["DBZH".to_string()],
        )
        .unwrap()
        .expect("one finite sweep remains, so a coverage is produced");
        match &profile.domain {
            DomainDescription::VerticalProfile { z, .. } => {
                assert!(
                    z.values.iter().all(|v| v.is_finite()),
                    "z axis must contain no NaN, got {:?}",
                    z.values
                );
                assert_eq!(z.values, vec![0.5], "only the finite sweep survives");
            }
            _ => panic!("expected VerticalProfile"),
        }
    }

    /// A volume where *every* sweep has a non-finite elevation angle
    /// (severely malformed) returns no coverage rather than emitting a
    /// `VerticalProfile` with an empty z axis (`numericValuesAxis.values`
    /// has `minItems: 1`).
    #[test]
    fn volume_profile_all_nan_returns_none() {
        let (site_lon, site_lat) = (25.0, 60.0);
        let mut vol = synthetic_volume(site_lon, site_lat);
        for s in &mut vol.sweeps {
            s.elangle = f64::NAN;
        }
        let result = volume_profile(
            &entry(vol, "v0"),
            test_pixels(),
            site_lon,
            site_lat,
            &["DBZH".to_string()],
        )
        .unwrap();
        assert!(result.is_none(), "expected None, got {result:?}");
    }

    /// An out-of-window `datetime` range yields `LocationNotFound`.
    #[test]
    fn site_coverages_empty_window_errors() {
        let volumes = vec![entry(synthetic_volume(25.0, 60.0), "v0")];
        let past = DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        match site_coverages(
            &volumes,
            test_pixels(),
            25.0,
            60.0,
            Some((past, past)),
            None,
            None,
        ) {
            Err(DataServerError::LocationNotFound(_)) => {}
            other => panic!("expected LocationNotFound, got {other:?}"),
        }
    }

    /// A `parameters` filter naming no real quantity is rejected.
    #[test]
    fn site_coverages_unknown_parameter_errors() {
        let volumes = vec![entry(synthetic_volume(25.0, 60.0), "v0")];
        let filter = ["NONESUCH".to_string()];
        match site_coverages(
            &volumes,
            test_pixels(),
            25.0,
            60.0,
            None,
            Some(&filter),
            None,
        ) {
            Err(DataServerError::InvalidParameter(_)) => {}
            other => panic!("expected InvalidParameter, got {other:?}"),
        }
    }

    /// Build a [`PolarVolumeSiteView`] over a synthetic catalog scoped to
    /// `nod` — mirrors what `PolarVolumeEngine::site_view` produces, but
    /// without a real source scan.
    fn site_view_for(by_site: HashMap<String, Vec<VolumeEntry>>, nod: &str) -> PolarVolumeSiteView {
        let catalog = derive_catalog(by_site, &ParseCache::default(), None);
        PolarVolumeSiteView {
            catalog: Arc::new(ArcSwap::from_pointee(catalog)),
            source: Arc::new(Source::Local {
                data_dir: PathBuf::from("/nonexistent-test-pvol"),
                time_window: None,
            }),
            nod: nod.to_string(),
            collection_id: format!("test-{nod}"),
            resampling: ResamplingMethod::default(),
            _slot: Arc::default(),
        }
    }

    /// #1399: a request waiting for another's fill of a voxel grid (a
    /// `CELLS` tile behind a 3D Tiles request, say) waits no longer than
    /// its deadline, and the fill still lands for the next request. Without
    /// a deadline the waiter gets the filled grid.
    #[test]
    fn a_wait_for_another_voxel_grid_fill_ends_at_the_deadline() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        let id = unique_file_id();
        let volume = entry(synthetic_volume(25.0, 60.0), &id);
        let mut by_site = HashMap::new();
        by_site.insert("fivih".to_string(), vec![volume.clone()]);
        let view = site_view_for(by_site, "fivih");
        let dims = [16, 36, 8];
        let read = |deadline: Option<Instant>| {
            let _deadline = ds_core::deadline::enter(deadline);
            view.voxel_grid_cached(&volume, "DBZH", dims, None)
                .map(|(grid, _)| grid)
        };
        let built = view
            .voxel_grid_cached(&volume, "DBZH", dims, None)
            .expect("builds");
        let key: VoxelGridKey = (
            Arc::from(pixel_cache_id(&view.source, &id, None).as_ref()),
            Arc::from("DBZH"),
            dims,
        );
        // Another request's fill of the grid, held until released.
        let fill = |release: mpsc::Receiver<()>, started: mpsc::Sender<()>| {
            VOXEL_GRID_CACHE.get_or_insert_with(&key, || {
                started.send(()).unwrap();
                release.recv().unwrap();
                Ok::<_, DataServerError>(built.clone())
            })
        };

        VOXEL_GRID_CACHE.remove(&key).expect("resident");
        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::channel();
            let (started_tx, started_rx) = mpsc::channel();
            let filler = scope.spawn(|| fill(release_rx, started_tx));
            started_rx.recv().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            scope.spawn(move || {
                let start = Instant::now();
                let grid = read(Some(start + Duration::from_millis(200)));
                done_tx.send((grid, start.elapsed())).unwrap();
            });
            let waited = done_rx.recv_timeout(Duration::from_secs(3));
            release_tx.send(()).unwrap();
            let (grid, elapsed) = waited.expect("the request waited past its deadline");
            assert!(
                matches!(grid, Err(DataServerError::DeadlineExceeded)),
                "{:?}",
                grid.err()
            );
            assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
            assert!(filler.join().unwrap().is_ok());
        });
        let landed = read(None).expect("the fill landed");
        assert!(Arc::ptr_eq(&landed, &built.0));

        VOXEL_GRID_CACHE.remove(&key).expect("resident");
        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::channel();
            let (started_tx, started_rx) = mpsc::channel();
            let filler = scope.spawn(|| fill(release_rx, started_tx));
            started_rx.recv().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            scope.spawn(move || done_tx.send(read(None)).unwrap());
            assert!(
                done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "without a deadline the request waits for the fill"
            );
            release_tx.send(()).unwrap();
            let grid = done_rx.recv().unwrap().expect("the filled grid");
            assert!(Arc::ptr_eq(&grid, &built.0));
            assert!(filler.join().unwrap().is_ok());
        });
    }

    /// #1485: a site view's metadata is its site's snapshot, built with the
    /// catalog: one `Arc` across calls and across the views of one site,
    /// each site its own, and a new one in a catalog that replaces it, with
    /// what the site's volumes say. A site the catalog lacks answers with
    /// the one empty snapshot.
    #[test]
    fn site_views_share_their_sites_metadata_snapshot() {
        let at = |minute: u32| -> DateTime<Utc> {
            format!("2026-06-17T12:{minute:02}:00Z").parse().unwrap()
        };
        let volume = |lon: f64, lat: f64, minute: u32, id: &str| {
            let mut volume = synthetic_volume(lon, lat);
            volume.time = at(minute);
            entry(volume, id)
        };
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".into(), vec![volume(25.0, 60.0, 0, "snap-v0")]);
        by_site.insert("fianj".into(), vec![volume(27.0, 60.9, 0, "snap-a0")]);
        let view = site_view_for(by_site.clone(), "fivih");
        let view_of = |nod: &str| PolarVolumeSiteView {
            catalog: view.catalog.clone(),
            source: view.source.clone(),
            nod: nod.to_string(),
            collection_id: format!("test-{nod}"),
            resampling: view.resampling,
            _slot: Arc::default(),
        };

        let first = view.raster_info_shared();
        assert!(Arc::ptr_eq(&first, &view.raster_info_shared()));
        assert!(
            Arc::ptr_eq(&first, &view_of("fivih").raster_info_shared()),
            "the views of one site share its snapshot"
        );
        assert!(!Arc::ptr_eq(&first, &view_of("fianj").raster_info_shared()));
        let meta = view.catalog.load().by_site_meta["fivih"].clone();
        assert_eq!(first.native_crs, "CRS:84");
        assert_eq!(first.times, meta.times);
        assert_eq!(first.times, [at(0)]);
        assert_eq!(first.spatial_extent, meta.spatial_extent);
        assert_eq!(first.vertical, meta.vertical);
        assert_eq!(first.parameter, meta.volume_info.default_quantity);
        assert_eq!(first.unit, meta.volume_info.default_unit);
        assert_eq!(first.layer_subtitle.as_deref(), Some("Test Site"));
        assert_eq!(first.grid_size, None);
        assert!(first.reference_times.is_empty() && first.native_grid.is_none());
        assert_eq!(
            MapEngine::raster_info(&view).times,
            first.times,
            "raster_info clones the snapshot"
        );

        by_site
            .get_mut("fivih")
            .unwrap()
            .push(volume(25.0, 60.0, 5, "snap-v1"));
        view.catalog.store(Arc::new(derive_catalog(
            by_site.clone(),
            &ParseCache::default(),
            None,
        )));
        let next = view.raster_info_shared();
        assert!(!Arc::ptr_eq(&first, &next), "a new catalog, a new snapshot");
        assert!(Arc::ptr_eq(&next, &view.raster_info_shared()));
        assert_eq!(next.times, [at(0), at(5)]);
        assert_eq!(first.times, [at(0)], "a snapshot never changes");

        by_site.remove("fivih");
        view.catalog.store(Arc::new(derive_catalog(
            by_site,
            &ParseCache::default(),
            None,
        )));
        let gone = view.raster_info_shared();
        assert!(Arc::ptr_eq(&gone, &view.raster_info_shared()));
        assert!(Arc::ptr_eq(&gone, &NO_SITE_INFO));
        assert_eq!(gone.native_crs, "CRS:84");
        assert!(gone.parameters.is_empty() && gone.times.is_empty());
        assert_eq!((gone.parameter.as_str(), gone.unit.as_str()), ("", ""));
        assert!(gone.spatial_extent.is_none() && gone.vertical.is_none());
        assert!(gone.layer_subtitle.is_none());
    }

    /// #1485: a poll publishes each site's snapshot in the catalog it
    /// stores, every poll (its change check would miss a moment added at
    /// a volume time already held); a view built by the engine reads it,
    /// and a poll that finds the same file builds the same metadata again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_poll_publishes_the_site_snapshot_with_its_catalog() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.h5"), COLD_BATCH).unwrap();
        let config = ds_core::config::OdimConfig {
            prewarm_sweeps: 0,
            ..empty_config()
        };
        let engine =
            PolarVolumeEngine::new("pvol-snapshot-1485", dir.path().to_str(), &config).unwrap();
        let (nod, _) = engine.sites().into_iter().next().expect("one site");
        let view = engine.site_view(&nod, "pvol-snapshot-1485-site");
        let first = view.raster_info_shared();
        assert!(Arc::ptr_eq(&first, &view.raster_info_shared()));
        assert!(!first.parameters.is_empty() && !first.times.is_empty());

        engine.poll_once().await;
        let next = view.raster_info_shared();
        assert!(Arc::ptr_eq(
            &next,
            &engine.catalog.load().by_site_meta[&nod].raster_info
        ));
        assert_eq!(format!("{first:?}"), format!("{next:?}"), "the same file");

        std::fs::remove_file(dir.path().join("a.h5")).unwrap();
        engine.poll_once().await;
        assert!(Arc::ptr_eq(&view.raster_info_shared(), &NO_SITE_INFO));
    }

    /// A per-site view advertises **bare** quantities (no
    /// `<nod>:` prefix), a single EDR location (the antenna), and the
    /// site's own coverage extent — even when the catalog holds other
    /// sites.
    #[test]
    fn site_view_advertises_bare_quantities_and_single_location() {
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "v")],
        );
        by_site.insert(
            "fianj".to_string(),
            vec![entry(synthetic_volume(27.0, 60.9), "a")],
        );
        let view = site_view_for(by_site, "fivih");

        // Map/WMS parameters are the bare quantity — no `fivih:` prefix —
        // plus the derived CELLS overlay layer (appended last, after the
        // real quantities, because the site carries a dBZ moment).
        let info = MapEngine::raster_info(&view);
        let names: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["DBZH", crate::cells::CELLS_PARAMETER],
            "per-site layers are the bare quantity + the CELLS overlay, got {names:?}"
        );
        assert!(
            info.spatial_extent.is_some(),
            "a per-site view reports its own coverage bbox"
        );
        assert!(
            info.vertical.is_some(),
            "a per-site view reports its own elevation axis"
        );

        // EDR parameter list is bare too.
        assert_eq!(
            EdrEngine::get_parameters(&view),
            vec!["DBZH".to_string()],
            "EDR parameter list is the bare quantity"
        );
        // Every map layer the position query answers shows its values; the
        // CELLS overlay, which it does not, is no WMS GetFeatureInfo layer
        // (#1064).
        for &name in &names {
            assert_eq!(
                MapEngine::layer_shows_values(&view, name),
                EdrEngine::get_parameters(&view).iter().any(|p| p == name),
                "{name}"
            );
        }

        // Only the CELLS overlay paints track trails (#410).
        for name in names {
            assert_eq!(
                MapEngine::layer_overlay(&view, name).map(|o| (o.sentinel, o.color)),
                (name == crate::cells::CELLS_PARAMETER).then_some((
                    crate::cells::CELLS_TRACK_SENTINEL,
                    crate::cells::CELLS_TRACK_COLOR,
                )),
                "{name}"
            );
        }

        // Exactly one EDR location — this radar.
        let locs = EdrEngine::get_locations(&view).expect("locations");
        assert_eq!(locs.len(), 1, "a per-site collection has one location");
        assert_eq!(locs[0].id, "fivih");
        assert_eq!(locs[0].label, "Test Site");
        // Pre-built with the catalog: requests share it (#1083).
        assert!(Arc::ptr_eq(
            &locs,
            &EdrEngine::get_locations(&view).expect("locations")
        ));
        assert_eq!(
            locs.by_id("fivih").map(|l| l.label.as_str()),
            Some("Test Site")
        );
    }

    /// `/locations?datetime=` on a per-site view (#932): the site is listed
    /// when one of its volumes falls inside an interval — inside the
    /// collection's temporal extent alone is not enough — and each instant of
    /// a list must be a volume time.
    #[test]
    fn site_view_location_time_filter_matches_volume_times() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let mut early = synthetic_volume(25.0, 60.0);
        early.time = t("2026-07-05T00:00:00Z");
        let mut late = synthetic_volume(25.0, 60.0);
        late.time = t("2026-07-05T06:00:00Z");
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(early, "e"), entry(late, "l")],
        );
        let view = site_view_for(by_site, "fivih");
        assert_eq!(
            EdrEngine::get_temporal_extent(&view),
            Some((t("2026-07-05T00:00:00Z"), t("2026-07-05T06:00:00Z")))
        );
        let site = EdrEngine::get_locations(&view).unwrap()[0].clone();
        let other = Location {
            id: "fianj".into(),
            ..site.clone()
        };
        let window = |start: Option<&str>, end: Option<&str>| DatetimeInterval {
            start: start.map(t),
            end: end.map(t),
        };
        let at = |s: &str| window(Some(s), Some(s));
        let listed = |intervals: &[DatetimeInterval]| {
            let keep = EdrEngine::location_time_filter(&view, intervals).expect("a site has times");
            assert!(!keep(&other), "only the view's own site");
            keep(&site)
        };
        assert!(listed(&[at("2026-07-05T06:00:00Z")]));
        assert!(!listed(&[at("2026-07-05T03:00:00Z")]), "between volumes");
        assert!(listed(&[window(
            Some("2026-07-05T05:00:00Z"),
            Some("2026-07-05T07:00:00Z")
        )]));
        assert!(!listed(&[window(
            Some("2026-07-05T01:00:00Z"),
            Some("2026-07-05T05:00:00Z")
        )]));
        assert!(listed(&[window(None, Some("2026-07-05T00:00:00Z"))]));
        assert!(!listed(&[window(Some("2026-07-05T06:00:01Z"), None)]));
        assert!(listed(&[window(None, None)]));
        assert!(listed(&[
            at("2026-07-05T03:00:00Z"),
            at("2026-07-05T00:00:00Z")
        ]));
        assert!(!listed(&[
            at("2026-07-05T03:00:00Z"),
            at("2026-07-05T09:00:00Z")
        ]));
    }

    /// The per-site view renders with a bare-quantity parameter, and
    /// errors cleanly (not a panic) on a missing parameter or a site that
    /// has no current volumes.
    #[test]
    fn site_view_get_raster_tile_uses_bare_quantity() {
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "v")],
        );
        let view = site_view_for(by_site, "fivih");

        let dlon =
            50_000.0 / (EARTH_RADIUS_M * 60f64.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        let bbox = [25.0, 59.999, 25.0 + dlon, 60.001];
        let latest = MapEngine::resolve_time(&view, None, None);
        let tile = MapEngine::get_raster_tile(
            &view,
            bbox,
            32,
            4,
            latest,
            &OutputCrs::Wgs84,
            Some("DBZH"),
            None,
            None,
        )
        .expect("render with a bare quantity");
        assert_eq!(tile.values.len(), 32 * 4);
        assert!(
            tile.values.iter_values().any(|v| v.is_some()),
            "a render over the radar's own coverage samples some echoes"
        );

        // No parameter named → render the site's primary (first) quantity,
        // not a 400, so a bare `LAYERS={site}` WMS / Maps request works.
        assert!(
            MapEngine::get_raster_tile(
                &view,
                bbox,
                32,
                4,
                latest,
                &OutputCrs::Wgs84,
                None,
                None,
                None
            )
            .is_ok(),
            "a bare (no-parameter) render must default to the primary quantity"
        );

        // A view over a site absent from the catalog reports no data at a
        // time, not a 500; without one it draws an empty map (#1516,
        // `a_kept_site_draws_an_empty_map_under_no_time`).
        let ghost = site_view_for(HashMap::new(), "ghost");
        assert!(matches!(
            MapEngine::get_raster_tile(
                &ghost,
                bbox,
                4,
                4,
                Some("2026-06-17T12:00:00Z".parse().unwrap()),
                &OutputCrs::Wgs84,
                Some("DBZH"),
                None,
                None,
            ),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    /// #1516: a kept site, whose volumes left the catalog, resolves every
    /// time to `None` and draws an empty map for it in every layer: the
    /// default quantity, a named one, the CELLS overlay, at any level. A
    /// render at a time, which a request resolved against a catalog that
    /// still listed the site, fails instead: an empty map cached under a
    /// time would be served for the volume that comes back at it. Once the
    /// volume is back, that time resolves to it and draws it.
    #[test]
    fn a_kept_site_draws_an_empty_map_under_no_time() {
        let at: DateTime<Utc> = "2026-06-17T12:00:00Z".parse().unwrap();
        let mut volume = synthetic_volume(25.0, 60.0);
        volume.time = at;
        let by_site = HashMap::from([("fivih".to_string(), vec![entry(volume, "kept-1516")])]);
        let view = site_view_for(by_site.clone(), "fivih");
        let dlon =
            50_000.0 / (EARTH_RADIUS_M * 60f64.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        let bbox = [25.0, 59.999, 25.0 + dlon, 60.001];
        let render = |time, parameter, z| {
            MapEngine::get_raster_tile(
                &view,
                bbox,
                32,
                4,
                time,
                &OutputCrs::Wgs84,
                parameter,
                z,
                None,
            )
        };
        let layers = [None, Some("DBZH"), Some(crate::cells::CELLS_PARAMETER)];

        view.catalog.store(Arc::new(derive_catalog(
            HashMap::new(),
            &ParseCache::default(),
            None,
        )));
        for requested in [None, Some(at), Some(at + chrono::Duration::minutes(5))] {
            assert_eq!(MapEngine::resolve_time(&view, requested, None), None);
        }
        for parameter in layers {
            for z in [None, Some(0.5)] {
                let tile = render(None, parameter, z).expect("an empty map");
                assert_eq!((tile.width, tile.height), (32, 4));
                assert_eq!(tile.values.len(), 32 * 4);
                assert!(tile.is_empty(), "{parameter:?} at {z:?}");
            }
            let error = render(Some(at), parameter, None).err();
            assert!(
                matches!(error, Some(DataServerError::LocationNotFound(_))),
                "{parameter:?}: {error:?}"
            );
        }

        view.catalog.store(Arc::new(derive_catalog(
            by_site,
            &ParseCache::default(),
            None,
        )));
        assert_eq!(MapEngine::resolve_time(&view, Some(at), None), Some(at));
        assert_eq!(MapEngine::resolve_time(&view, None, None), Some(at));
        let tile = render(Some(at), Some("DBZH"), None).expect("the volume back");
        assert!(!tile.is_empty(), "the volume at the time asked for draws");
    }

    /// #1516: a map keyed while the site was kept, whose volumes come back
    /// before it renders, never draws them under the kept site's key, or
    /// the next outage would serve them as current. A listed site resolves
    /// every time to a volume's, before every volume and past them
    /// included, so no time reaches its render only in that race, which
    /// answers the transient `ResourceExhausted`, never cached. The retry
    /// resolves the volume's time and draws it.
    #[test]
    fn a_map_keyed_while_the_site_was_kept_never_draws_its_returning_volumes() {
        let at: DateTime<Utc> = "2026-06-17T12:00:00Z".parse().unwrap();
        let mut volume = synthetic_volume(25.0, 60.0);
        volume.time = at;
        let by_site = HashMap::from([("fivih".to_string(), vec![entry(volume, "kept-race-1516")])]);
        let view = site_view_for(HashMap::new(), "fivih");
        let dlon =
            50_000.0 / (EARTH_RADIUS_M * 60f64.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        let bbox = [25.0, 59.999, 25.0 + dlon, 60.001];
        let render = |time, parameter| {
            MapEngine::get_raster_tile(
                &view,
                bbox,
                32,
                4,
                time,
                &OutputCrs::Wgs84,
                parameter,
                None,
                None,
            )
        };

        // Resolved while the site is kept; its volume comes back.
        let key = MapEngine::resolve_time(&view, Some(at), None);
        assert_eq!(key, None);
        view.catalog.store(Arc::new(derive_catalog(
            by_site,
            &ParseCache::default(),
            None,
        )));
        for parameter in [None, Some("DBZH"), Some(crate::cells::CELLS_PARAMETER)] {
            let error = render(key, parameter).err();
            assert!(
                matches!(error, Some(DataServerError::ResourceExhausted)),
                "{parameter:?}: {error:?}"
            );
        }
        assert!(DataServerError::ResourceExhausted.class().is_transient());

        let hour = chrono::Duration::hours(1);
        for requested in [None, Some(at - hour), Some(at), Some(at + hour)] {
            assert_eq!(
                MapEngine::resolve_time(&view, requested, None),
                Some(at),
                "{requested:?}"
            );
        }
        let retry = render(MapEngine::resolve_time(&view, Some(at), None), Some("DBZH"))
            .expect("the retry draws");
        assert!(!retry.is_empty());
    }

    /// The shared `time_window` filter: drops volumes outside the
    /// inclusive range, keeps everything on `None`. The local scan arm now
    /// applies it too (#465 — previously local silently ignored
    /// `time_window`).
    #[test]
    fn retain_within_filters_by_volume_time() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let mut old = synthetic_volume(25.0, 60.0);
        old.time = t("2026-07-05T00:00:00Z");
        let mut recent = synthetic_volume(25.0, 60.0);
        recent.time = t("2026-07-05T06:00:00Z");
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".into(), vec![entry(old, "a"), entry(recent, "b")]);

        let mut unfiltered = by_site.clone();
        let mut left_out = HashMap::new();
        retain_within(&mut unfiltered, None, &mut left_out);
        assert_eq!(unfiltered["fivih"].len(), 2, "None keeps everything");
        assert!(left_out.is_empty());

        retain_within(
            &mut by_site,
            Some((t("2026-07-05T05:00:00Z"), t("2026-07-05T07:00:00Z"))),
            &mut left_out,
        );
        let kept: Vec<_> = by_site["fivih"].iter().map(|e| e.volume.time).collect();
        assert_eq!(
            kept,
            [t("2026-07-05T06:00:00Z")],
            "volumes outside the window are dropped"
        );
        assert_eq!(left_out.len(), 1, "and remembered: {left_out:?}");
        assert_eq!(left_out["a"].nod, "fivih");
        assert_eq!(left_out["a"].time, t("2026-07-05T00:00:00Z"));
    }

    /// The pre-parse filename filter (review finding on #471): a file whose
    /// NAME timestamps outside the window is dropped before it is ever
    /// opened/parsed. Unparseable names and no-filter pass through (the
    /// post-parse filter is the authority).
    #[test]
    fn within_window_by_name_drops_only_parseable_out_of_window() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let window = Some((t("2026-07-05T05:00:00Z"), t("2026-07-05T07:00:00Z")));

        assert!(within_window_by_name(
            "/data/202607050600_fivih_PVOL.h5",
            window
        ));
        assert!(!within_window_by_name(
            "/data/202607050400_fivih_PVOL.h5",
            window
        ));
        // Inclusive bounds — a file exactly at the window edge is kept.
        assert!(within_window_by_name(
            "/data/202607050500_fivih_PVOL.h5",
            window
        ));
        // No parseable timestamp in the name → keep (post-parse filter
        // decides by the volume's internal time).
        assert!(within_window_by_name("/data/no-timestamp.h5", window));
        // No filter → keep everything.
        assert!(within_window_by_name(
            "/data/202607050400_fivih_PVOL.h5",
            None
        ));
    }

    /// A site whose latest volume has no usable lowest sweep is kept in
    /// `by_site` but excluded from `by_site_meta` — so `sites()` (which the
    /// loader enumerates) never registers a parameter-less, broken
    /// collection for it. Regression guard for the `site_ids`-over-`by_site`
    /// bug.
    #[test]
    fn derive_catalog_excludes_sweepless_site_from_meta() {
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "good".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "g")],
        );
        // A site whose latest volume carries no sweeps — no derivable metadata.
        let mut sweepless = synthetic_volume(26.0, 60.0);
        sweepless.sweeps.clear();
        by_site.insert("bad".to_string(), vec![entry(sweepless, "b")]);

        let catalog = derive_catalog(by_site, &ParseCache::default(), None);

        // Both survive in `by_site` (non-empty volume lists)...
        assert!(catalog.by_site.contains_key("good"));
        assert!(catalog.by_site.contains_key("bad"));
        // ...but only the one with a usable lowest sweep has metadata.
        assert!(catalog.by_site_meta.contains_key("good"));
        assert!(
            !catalog.by_site_meta.contains_key("bad"),
            "a sweepless site must be absent from by_site_meta so it is never registered"
        );

        // `sites()` (via an engine over this catalog) returns only `good`.
        let view = PolarVolumeSiteView {
            catalog: Arc::new(ArcSwap::from_pointee(catalog)),
            source: Arc::new(Source::Local {
                data_dir: PathBuf::from("/nonexistent-test-pvol"),
                time_window: None,
            }),
            nod: "good".into(),
            collection_id: "test".into(),
            resampling: ResamplingMethod::default(),
            _slot: Arc::default(),
        };
        // The view for `good` advertises its quantity; metadata is present.
        assert!(!MapEngine::raster_info(&view).parameters.is_empty());
    }

    /// A volume with sweep structs but no moment datasets has no derivable
    /// metadata, so the site is excluded (never registered as a
    /// zero-parameter collection). `sweeps.first()?` only guards the
    /// no-sweeps case.
    #[test]
    fn derive_site_meta_excludes_moment_less_site() {
        let mut momentless = synthetic_volume(25.0, 60.0);
        momentless.sweeps[0].moments.clear();
        let list = vec![entry(momentless, "m")];
        assert!(
            derive_site_meta("fivih", &list).is_none(),
            "a site whose sweeps carry no moments must yield no SiteMeta"
        );
    }

    /// When every selected volume yields no plottable coverage (a sweep
    /// whose elevation angle is non-finite ⇒ `volume_profile` returns
    /// `None`), an EDR point query returns `LocationNotFound` (404), not an
    /// empty `CoverageCollection` served as HTTP 200. Regression guard for
    /// the dropped is-empty check.
    #[test]
    fn site_view_empty_coverage_is_location_not_found() {
        let mut nan_vol = synthetic_volume(25.0, 60.0);
        nan_vol.sweeps[0].elangle = f64::NAN;
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("nanv".to_string(), vec![entry(nan_vol, "n")]);
        let view = site_view_for(by_site, "nanv");

        // No `z`: the only sweep has a non-finite angle, so the profile is
        // empty and the collection would be empty → must be a 404.
        // (`CoverageResponse` is not `Debug`, so assert on the variant.)
        assert!(
            matches!(
                EdrEngine::query_position(&view, "POINT(25.0 60.0)", None, None, None, None),
                Err(DataServerError::LocationNotFound(_))
            ),
            "an all-empty point coverage must be LocationNotFound, not HTTP 200"
        );

        // Same for an area query whose polygon contains the antenna.
        assert!(
            matches!(
                EdrEngine::query_area(&view, "24.0,59.0,26.0,61.0", None, None, None, None),
                Err(DataServerError::LocationNotFound(_))
            ),
            "an all-empty area coverage must be LocationNotFound"
        );
    }

    /// A per-site `area` query ALWAYS returns a `CoverageCollection` per OGC
    /// EDR — even for a single `z` level it does not collapse to a bare
    /// `Coverage` (unlike position/location).
    #[test]
    fn site_view_area_always_returns_collection() {
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "v")],
        );
        let view = site_view_for(by_site, "fivih");

        // Single elevation angle → still a CoverageCollection.
        assert!(
            matches!(
                EdrEngine::query_area(&view, "24.0,59.0,26.0,61.0", None, None, Some(&[0.5]), None),
                Ok(CoverageResponse::Collection(_))
            ),
            "a single-z area query must stay a CoverageCollection"
        );
        // No z → also a Collection (one VerticalProfile per timestep).
        assert!(matches!(
            EdrEngine::query_area(&view, "24.0,59.0,26.0,61.0", None, None, None, None),
            Ok(CoverageResponse::Collection(_))
        ));
    }

    #[test]
    fn raster_default_describes_the_rendered_quantity() {
        let mut volume = synthetic_volume(25.0, 60.0);
        let mut quality = volume.sweeps[0].moments[0].clone();
        quality.quantity = "CCORH".into();
        volume.sweeps[0].moments.push(quality);
        let mut sites = HashMap::new();
        sites.insert("fivih".to_string(), vec![entry(volume, "v")]);
        let view = site_view_for(sites, "fivih");
        let info = MapEngine::raster_info(&view);
        assert_eq!(info.parameters[0].name, "CCORH");
        assert_eq!(info.parameter, "DBZH");
        assert_eq!(info.parameter_unit(None), Some("dBZ"));
        assert_eq!(info.unit, "dBZ");
    }

    /// A quantity present only on a higher-elevation sweep (a split-cut
    /// strategy) is still advertised in the parameter list **and** renders
    /// without a 400 — the advertised list unions across sweeps and
    /// `polar_sample` searches every sweep that carries the quantity.
    #[test]
    fn site_view_advertises_and_renders_higher_sweep_only_quantity() {
        // sweep0 @0.5° carries DBZH; add a 1.5° sweep carrying VRADH only.
        let mut vol = synthetic_volume(25.0, 60.0);
        let mut sweep1 = vol.sweeps[0].clone();
        sweep1.elangle = 1.5;
        sweep1.moments[0].quantity = "VRADH".to_string();
        vol.sweeps.push(sweep1);

        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), vec![entry(vol, "v")]);
        let view = site_view_for(by_site, "fivih");

        // Both quantities are advertised (union across sweeps).
        let params = EdrEngine::get_parameters(&view);
        assert!(
            params.contains(&"DBZH".to_string()) && params.contains(&"VRADH".to_string()),
            "lowest- and higher-sweep quantities must both be advertised, got {params:?}"
        );
        let info = MapEngine::raster_info(&view);
        assert_eq!(info.parameter_unit(Some("DBZH")), Some("dBZ"));
        assert_eq!(info.parameter_unit(Some("VRADH")), Some("m/s"));
        assert_eq!(
            info.parameter_unit(Some(crate::cells::CELLS_PARAMETER)),
            Some("dBZ")
        );
        let names: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
        assert!(
            names.contains(&"VRADH"),
            "WMS layer list must include VRADH"
        );

        // VRADH (only on the 1.5° sweep) renders at default `z` instead of
        // 400ing because the lowest sweep lacks it.
        let dlon =
            50_000.0 / (EARTH_RADIUS_M * 60f64.to_radians().cos()) * 180.0 / std::f64::consts::PI;
        let bbox = [25.0, 59.999, 25.0 + dlon, 60.001];
        let tile = MapEngine::get_raster_tile(
            &view,
            bbox,
            16,
            4,
            MapEngine::resolve_time(&view, None, None),
            &OutputCrs::Wgs84,
            Some("VRADH"),
            None,
            None,
        )
        .expect("a higher-sweep-only quantity must render, not 400");
        assert_eq!(tile.values.len(), 16 * 4);
    }

    /// The 3D Tiles content cache keys on `resolve_volume_time`: the volume
    /// the point-cloud and voxel-grid reads select, nearest the requested
    /// instant (the earlier one on a tie), the latest without one, and the
    /// same volume again when read at the resolved time. A site without
    /// volumes echoes the requested time.
    #[test]
    fn resolve_volume_time_is_the_volume_the_reads_select() {
        let at = |minute: u32, second: u32| -> DateTime<Utc> {
            format!("2026-06-17T12:{minute:02}:{second:02}Z")
                .parse()
                .unwrap()
        };
        let volume = |minute: u32, id: &str| {
            let mut volume = synthetic_volume(25.0, 60.0);
            volume.time = at(minute, 0);
            entry(volume, id)
        };
        let by_site = HashMap::from([(
            "fivih".to_string(),
            vec![volume(0, "resolve-v0"), volume(5, "resolve-v1")],
        )]);
        let view = site_view_for(by_site, "fivih");
        let catalog = view.catalog.load();
        let read = |time| {
            view.select_entry_and_quantity(&catalog, None, time)
                .map(|(entry, _)| entry.volume.time)
                .unwrap()
        };
        for (requested, selected) in [
            (None, at(5, 0)),
            (Some(at(0, 0)), at(0, 0)),
            (Some(at(0, 10)), at(0, 0)),
            (Some(at(2, 30)), at(0, 0)),
            (Some(at(2, 31)), at(5, 0)),
            (Some(at(59, 0)), at(5, 0)),
        ] {
            let resolved = VolumeEngine::resolve_volume_time(&view, requested, None);
            assert_eq!(resolved, Some(selected), "{requested:?}");
            assert_eq!(read(requested), selected, "{requested:?}");
            assert_eq!(read(resolved), selected, "read at {resolved:?}");
            assert_eq!(resolved, MapEngine::resolve_time(&view, requested, None));
        }
        let gone = site_view_for(HashMap::new(), "fivih");
        assert_eq!(
            VolumeEngine::resolve_volume_time(&gone, Some(at(1, 0)), None),
            Some(at(1, 0))
        );
        assert_eq!(VolumeEngine::resolve_volume_time(&gone, None, None), None);
    }

    /// `resolve_elevation` names the sweep `get_raster_tile` draws, so WMS
    /// GetFeatureInfo asks the position query for the sweep the map shows
    /// (#1064). A quantity only the 1.5° sweep carries is drawn from it
    /// without `ELEVATION`, and for an `ELEVATION` nearer 0.5°. At the
    /// advertised first angle, 0.5°, the position query has no VRADH.
    #[test]
    fn site_view_resolve_elevation_is_the_sweep_get_map_draws() {
        let mut vol = synthetic_volume(25.0, 60.0);
        let mut sweep1 = vol.sweeps[0].clone();
        sweep1.elangle = 1.5;
        sweep1.moments[0].quantity = "VRADH".to_string();
        vol.sweeps.push(sweep1);
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), vec![entry(vol, "resolve-elevation")]);
        let view = site_view_for(by_site, "fivih");
        let levels = MapEngine::raster_info(&view).vertical.unwrap().levels;
        assert_eq!(levels, [0.5, 1.5]);

        let time = MapEngine::resolve_time(&view, None, None);
        let resolve = |parameter, z| MapEngine::resolve_elevation(&view, parameter, z, time, None);
        assert_eq!(resolve(Some("VRADH"), None), Some(1.5));
        assert_eq!(resolve(Some("VRADH"), Some(0.5)), Some(1.5));
        assert_eq!(resolve(Some("DBZH"), None), Some(0.5));
        // Between the sweeps: the nearest one, as GetMap draws it.
        assert_eq!(resolve(Some("DBZH"), Some(1.2)), Some(0.5));
        // The default quantity, DBZH.
        assert_eq!(resolve(None, None), Some(0.5));
        // CELLS ignores `z`.
        assert_eq!(
            resolve(Some(crate::cells::CELLS_PARAMETER), Some(1.2)),
            Some(1.2)
        );
        // No sweep carries the quantity: no level to draw (#1477), WMS's
        // InvalidDimensionValue; a site without volumes echoes `z`.
        assert_eq!(resolve(Some("TH"), Some(0.5)), None);
        assert_eq!(resolve(Some("TH"), None), None);
        let gone = site_view_for(HashMap::new(), "fivih");
        assert_eq!(
            MapEngine::resolve_elevation(&gone, Some("DBZH"), Some(0.7), time, None),
            Some(0.7)
        );

        let vradh = ["VRADH".to_string()];
        let position = |z: f64| {
            EdrEngine::query_position(
                &view,
                "POINT(25.0 60.1)",
                None,
                Some(&vradh),
                Some(std::slice::from_ref(&z)),
                None,
            )
        };
        assert!(position(1.5).is_ok());
        assert!(matches!(
            position(levels[0]),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    /// #1477: every `ELEVATION` that draws one sweep resolves to that
    /// sweep's angle, so WMS keys them on one cache entry, and the angle
    /// draws that same sweep again; midway between two sweeps the lower
    /// is drawn, the shared tie rule of every map level.
    #[test]
    fn elevations_drawing_one_sweep_resolve_to_its_angle() {
        let mut vol = synthetic_volume(25.0, 60.0);
        let mut upper = vol.sweeps[0].clone();
        upper.elangle = 1.5;
        vol.sweeps.push(upper);
        let by_site = HashMap::from([("fivih".to_string(), vec![entry(vol.clone(), "one-sweep")])]);
        let view = site_view_for(by_site, "fivih");
        let time = MapEngine::resolve_time(&view, None, None);
        let resolve = |z| MapEngine::resolve_elevation(&view, Some("DBZH"), Some(z), time, None);
        for (z, angle) in [
            (0.3, 0.5),
            (0.5, 0.5),
            (0.9, 0.5),
            (1.0, 0.5),
            (1.01, 1.5),
            (1.5, 1.5),
            (4.0, 1.5),
        ] {
            assert_eq!(resolve(z), Some(angle), "{z}");
            let drawn = drawn_sweep(&vol, "DBZH", Some(z)).unwrap();
            let again = drawn_sweep(&vol, "DBZH", Some(angle)).unwrap();
            assert!(std::ptr::eq(drawn, again), "{z}");
        }
    }

    /// `resolve_quantities` unions moments across **all** selected volumes,
    /// so a quantity that drops out of the newest scan is still queryable
    /// for the earlier timesteps that carry it.
    #[test]
    fn resolve_quantities_unions_across_volumes() {
        // Older volume carries DBZH + VRADH; newer carries DBZH only.
        let mut older = synthetic_volume(25.0, 60.0);
        let mut vradh = older.sweeps[0].moments[0].clone();
        vradh.quantity = "VRADH".to_string();
        older.sweeps[0].moments.push(vradh);
        let newer = synthetic_volume(25.0, 60.0); // DBZH only

        let owned = [entry(older, "a"), entry(newer, "b")];
        let selected: Vec<&VolumeEntry> = owned.iter().collect();

        // VRADH is absent from the newest volume but present in the union.
        let q = resolve_quantities(&owned, &selected, Some(&["VRADH".to_string()]))
            .expect("VRADH is available in the window's union");
        assert_eq!(q, vec!["VRADH".to_string()]);
    }

    /// `parameter-name` follows the shared EDR rule (#1493): a name is
    /// matched case-insensitively and served under the quantity's own
    /// spelling, and a name the site does not have is a 400 listing the
    /// ones it has. `DBZH,NOPE` used to answer DBZH alone, and `dbzh` was a
    /// 400.
    #[test]
    fn resolve_quantities_follows_the_shared_parameter_rule() {
        let mut volume = synthetic_volume(25.0, 60.0);
        let mut vradh = volume.sweeps[0].moments[0].clone();
        vradh.quantity = "VRADH".to_string();
        volume.sweeps[0].moments.push(vradh);
        let owned = [entry(volume, "a")];
        let selected: Vec<&VolumeEntry> = owned.iter().collect();
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(
            resolve_quantities(&owned, &selected, Some(&names(&["dbzh"]))).unwrap(),
            ["DBZH"]
        );
        // Sorted, as the union is, each quantity once, whatever the
        // request's order.
        assert_eq!(
            resolve_quantities(&owned, &selected, Some(&names(&["vradh", "DBZH", "Dbzh"])))
                .unwrap(),
            ["DBZH", "VRADH"]
        );
        assert_eq!(
            resolve_quantities(&owned, &selected, None).unwrap(),
            ["DBZH", "VRADH"]
        );
        match resolve_quantities(&owned, &selected, Some(&names(&["DBZH", "NOPE"]))) {
            Err(DataServerError::InvalidParameter(m)) => assert_eq!(
                m, "Unknown parameter 'NOPE'; available: DBZH, VRADH",
                "the shared rule's message, which the HTML error page recognises"
            ),
            other => panic!("expected a 400, got {other:?}"),
        }
    }

    /// The per-site queries all resolve `parameter-name` through
    /// [`resolve_quantities`] (#1493): `dbzh` answers DBZH under its own
    /// name, and `DBZH,NOPE` is a 400 on position, location, area and the
    /// cross-section, never DBZH alone.
    #[test]
    fn site_view_parameter_name_is_case_insensitive_and_exhaustive() {
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "v")],
        );
        let view = site_view_for(by_site, "fivih");
        let point = "POINT(25.0 60.1)";

        // The one profile a single volume answers, whichever wrapping.
        let profile = |names: &[String]| {
            let coverages =
                match EdrEngine::query_position(&view, point, None, Some(names), None, None)
                    .unwrap()
                {
                    CoverageResponse::Single(cov) => vec![cov],
                    CoverageResponse::Collection(covs) => covs,
                };
            assert_eq!(coverages.len(), 1, "one volume, one profile");
            coverages.into_iter().next().unwrap()
        };
        let cov = profile(&["dbzh".to_string()]);
        assert_eq!(cov.ranges.keys().collect::<Vec<_>>(), ["DBZH"]);
        assert_eq!(cov.parameters.keys().collect::<Vec<_>>(), ["DBZH"]);
        let advertised = profile(&["DBZH".to_string()]);
        // A case variant answers exactly what the advertised name does.
        assert_eq!(cov.ranges["DBZH"].values, advertised.ranges["DBZH"].values);
        assert!(cov.ranges["DBZH"].values.iter().any(Option::is_some));
        assert_eq!(
            format!("{:?}", cov.domain),
            format!("{:?}", advertised.domain)
        );

        let unknown = ["DBZH".to_string(), "NOPE".to_string()];
        for (query, result) in [
            (
                "position",
                EdrEngine::query_position(&view, point, None, Some(&unknown), None, None),
            ),
            (
                "location",
                EdrEngine::query_location(&view, "fivih", None, Some(&unknown), None, None),
            ),
            (
                "area",
                EdrEngine::query_area(
                    &view,
                    "POLYGON((24 59, 26 59, 26 61, 24 61, 24 59))",
                    None,
                    Some(&unknown),
                    None,
                    None,
                ),
            ),
            (
                "trajectory",
                EdrEngine::query_trajectory(
                    &view,
                    "LINESTRING(24.5 60.3, 24.5 60.9)",
                    None,
                    Some(&unknown),
                    None,
                    None,
                ),
            ),
        ] {
            match result {
                Err(DataServerError::InvalidParameter(m)) => assert!(
                    m.contains("'NOPE'") && m.ends_with("available: DBZH"),
                    "{query}: {m}"
                ),
                other => panic!("{query}: expected a 400, got {other:?}"),
            }
        }
    }

    /// A quantity the site advertises (its latest volume carries VRADH)
    /// but the volumes a `datetime` selects lack (the older one carries
    /// DBZH only) is known (#1493): it keeps its name and reads null, so an
    /// instant of a `datetime` list does not fail the whole list. Before
    /// #1493 it was dropped from the answer; judged against the selected
    /// volumes alone it would be a 400.
    #[test]
    fn an_advertised_quantity_the_selected_volumes_lack_reads_null() {
        let t0 = "2026-11-17T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let t1 = t0 + chrono::Duration::minutes(5);
        let mut older = synthetic_volume(25.0, 60.0); // DBZH only
        older.time = t0;
        let mut newer = synthetic_volume(25.0, 60.0);
        let mut vradh = newer.sweeps[0].moments[0].clone();
        vradh.quantity = "VRADH".to_string();
        newer.sweeps[0].moments.push(vradh);
        newer.time = t1;
        let owned = [entry(older, "lack-old"), entry(newer, "lack-new")];

        // The rule alone: the older volume selected, VRADH still known.
        let selected = [&owned[0]];
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            resolve_quantities(&owned, &selected, Some(&names(&["vradh", "DBZH"]))).unwrap(),
            ["DBZH", "VRADH"]
        );
        assert_eq!(
            resolve_quantities(&owned, &selected, None).unwrap(),
            ["DBZH"],
            "without parameter-name, what the selected volumes carry"
        );
        match resolve_quantities(&owned, &selected, Some(&names(&["NOPE"]))) {
            Err(DataServerError::InvalidParameter(m)) => {
                assert_eq!(m, "Unknown parameter 'NOPE'; available: DBZH, VRADH")
            }
            other => panic!("expected a 400, got {other:?}"),
        }

        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), owned.to_vec());
        let view = site_view_for(by_site, "fivih");
        assert_eq!(EdrEngine::get_parameters(&view), ["DBZH", "VRADH"]);
        let point = "POINT(25.0 60.1)";
        let both = names(&["DBZH", "VRADH"]);
        let only_old = Some((t0, t0));

        // A profile at the older volume: DBZH sampled, VRADH all null.
        let coverages =
            match EdrEngine::query_position(&view, point, only_old, Some(&both), None, None)
                .unwrap()
            {
                CoverageResponse::Single(cov) => vec![cov],
                CoverageResponse::Collection(covs) => covs,
            };
        assert_eq!(coverages.len(), 1, "one volume, one profile");
        let profile = &coverages[0];
        assert!(profile.ranges["DBZH"].values.iter().any(Option::is_some));
        let vradh = &profile.ranges["VRADH"];
        assert_eq!(vradh.shape, profile.ranges["DBZH"].shape);
        assert!(vradh.values.iter().all(Option::is_none), "{vradh:?}");
        assert_eq!(
            profile.parameters["VRADH"].label,
            quantity_description("VRADH").label
        );

        // A series at the sweep over both volumes: VRADH null where the
        // older volume lacks it, sampled where the newer carries it.
        let series =
            EdrEngine::query_position(&view, point, None, Some(&both), Some(&[0.5]), None).unwrap();
        let CoverageResponse::Single(series) = series else {
            panic!("one level is a single PointSeries, got {series:?}");
        };
        let DomainDescription::PointSeries { t, .. } = &series.domain else {
            panic!("expected a PointSeries, got {:?}", series.domain);
        };
        assert_eq!(t, &[t0, t1]);
        let vradh = &series.ranges["VRADH"].values;
        assert!(vradh[0].is_none() && vradh[1].is_some(), "{vradh:?}");

        // The cross-section at the older volume: VRADH null throughout.
        let section = EdrEngine::query_trajectory(
            &view,
            "LINESTRING(24.9 60.05, 25.1 60.05)",
            only_old,
            Some(&both),
            None,
            None,
        )
        .unwrap();
        let CoverageResponse::Single(section) = section else {
            panic!("one volume is one section, got {section:?}");
        };
        assert!(section.ranges["DBZH"].values.iter().any(Option::is_some));
        assert!(section.ranges["VRADH"].values.iter().all(Option::is_none));
    }

    /// A position query for a point clearly outside the radar's coverage
    /// circle is `LocationNotFound` (404), not HTTP 200 all-null.
    #[test]
    fn site_view_query_position_outside_coverage_is_404() {
        // synthetic_volume: 100 bins × 1 km ⇒ ~100 km coverage radius.
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(25.0, 60.0), "v")],
        );
        let view = site_view_for(by_site, "fivih");

        // ~5° east at 60°N ≈ 280 km — well beyond the 100 km radius.
        assert!(
            matches!(
                EdrEngine::query_position(&view, "POINT(30.0 60.0)", None, None, None, None),
                Err(DataServerError::LocationNotFound(_))
            ),
            "a point outside the coverage radius must be 404"
        );
        // ~11 km north — inside coverage, resolves to a coverage.
        assert!(
            EdrEngine::query_position(&view, "POINT(25.0 60.1)", None, None, None, None).is_ok(),
            "a point within coverage must succeed"
        );
    }

    /// `query_location` agrees with `get_locations`: a site dropped from
    /// `by_site_meta` (sweeps but no moments) is a 404, not a 400.
    #[test]
    fn site_view_query_location_moment_less_site_is_404() {
        let mut momentless = synthetic_volume(25.0, 60.0);
        momentless.sweeps[0].moments.clear();
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), vec![entry(momentless, "m")]);
        let view = site_view_for(by_site, "fivih");

        // The site is invisible to discovery — get_locations 404s, matching
        // query_location (not an empty 200 list).
        assert!(matches!(
            EdrEngine::get_locations(&view),
            Err(DataServerError::LocationNotFound(_))
        ));
        // ...and a direct query_location returns 404, not InvalidParameter.
        assert!(matches!(
            EdrEngine::query_location(&view, "fivih", None, None, None, None),
            Err(DataServerError::LocationNotFound(_))
        ));
        // ...and so does query_trajectory (same by_site_meta gate).
        assert!(matches!(
            EdrEngine::query_trajectory(
                &view,
                "LINESTRING(24.5 60.3, 24.5 60.9)",
                None,
                None,
                None,
                None
            ),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    /// A z-pinned query whose level never *measured* the point (the sweep
    /// at that angle carries no data for the requested quantity — every
    /// sample `Masked`) is a 404, not an HTTP 200 all-null `PointSeries`.
    #[test]
    fn site_view_z_level_all_null_is_404() {
        // sweep0 @0.5° has DBZH; an added 15° sweep has VRADH only.
        let mut vol = synthetic_volume(25.0, 60.0);
        let mut hi = vol.sweeps[0].clone();
        hi.elangle = 15.0;
        hi.moments[0].quantity = "VRADH".to_string();
        vol.sweeps.push(hi);
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), vec![entry(vol, "v")]);
        let view = site_view_for(by_site, "fivih");

        // DBZH pinned to z=15°: the 15° sweep carries no DBZH → all-null →
        // 404. (~11 km north keeps the point well inside coverage.)
        assert!(matches!(
            EdrEngine::query_position(
                &view,
                "POINT(25.0 60.1)",
                None,
                Some(&["DBZH".to_string()]),
                Some(&[15.0]),
                None,
            ),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    /// #1046: a pinned-level position whose gate the volume flags `nodata`,
    /// or whose sweep could not be read (known bad, sampled as nodata), is
    /// the same 404 as one out of range, and its message names both causes.
    #[test]
    fn site_view_z_level_nodata_and_unreadable_404_names_each_cause() {
        let query = |view: &PolarVolumeSiteView| {
            EdrEngine::query_position(
                view,
                "POINT(25.0 60.1)",
                None,
                Some(&["DBZH".to_string()]),
                Some(&[0.5]),
                None,
            )
        };
        let vol = synthetic_volume(25.0, 60.0);
        let (nrays, nbins) = (vol.sweeps[0].nrays, vol.sweeps[0].nbins);
        let nodata = unique_file_id();
        pixel_cache().insert(
            &nodata,
            SYNTHETIC_DS,
            Arc::new(RawPixels::U16(Array2::from_elem((nrays, nbins), 65_535u16))),
        );
        let unreadable = unique_file_id();
        pixel_cache().mark_bad(&unreadable, SYNTHETIC_DS);
        for id in [nodata, unreadable] {
            let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
            let entry = VolumeEntry {
                id,
                volume: Arc::new(vol.clone()),
            };
            by_site.insert("fivih".to_string(), vec![entry]);
            let view = site_view_for(by_site, "fivih");
            match query(&view) {
                Err(DataServerError::LocationNotFound(message)) => {
                    assert!(message.contains("flags the gate as nodata"), "{message}");
                    assert!(message.contains("could not be read"), "{message}");
                    assert!(message.contains("outside the selected sweep's range"));
                }
                other => panic!("expected a 404, got {:?}", other.map(|_| ())),
            }
        }
    }

    /// A z-pinned query at a point the radar *measured* but where every gate
    /// is `undetect` (clear air — no precipitation for the whole window) is
    /// HTTP 200 with null values, NOT a 404: the radar looked and saw
    /// nothing, which is a valid observation. Regression test for the live
    /// bug where an hour of clear air at a point inside coverage returned
    /// 404 "no PVOL data for this site in the requested time window".
    #[test]
    fn site_view_z_level_clear_air_is_200_nulls() {
        let vol = synthetic_volume(25.0, 60.0);
        let (nrays, nbins) = (vol.sweeps[0].nrays, vol.sweeps[0].nbins);
        // The radar swept its whole fan and saw nothing: every raw pixel is
        // the `undetect` sentinel (65 534 in `synthetic_volume`).
        let fid = unique_file_id();
        pixel_cache().insert(
            &fid,
            SYNTHETIC_DS,
            std::sync::Arc::new(RawPixels::U16(Array2::from_elem((nrays, nbins), 65_534u16))),
        );
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![VolumeEntry {
                id: fid,
                volume: Arc::new(vol),
            }],
        );
        let view = site_view_for(by_site, "fivih");

        // ~11 km north — well inside the ~100 km coverage, clear air at 0.5°.
        let resp = EdrEngine::query_position(
            &view,
            "POINT(25.0 60.1)",
            None,
            Some(&["DBZH".to_string()]),
            Some(&[0.5]),
            None,
        )
        .expect("clear air is a measurement, not LocationNotFound");
        match resp {
            CoverageResponse::Single(cov) => {
                let dbzh = cov.ranges.get("DBZH").expect("DBZH range");
                assert_eq!(dbzh.shape, vec![1]);
                assert!(
                    dbzh.values.iter().all(Option::is_none),
                    "clear air serialises as CoverageJSON nulls, got {:?}",
                    dbzh.values
                );
            }
            other => panic!("expected a single PointSeries, got {other:?}"),
        }
    }

    /// The coverage radius is the **max** across sweeps: a point beyond the
    /// lowest sweep's range but within a longer-range higher sweep is in
    /// coverage (not 404), since a quantity may live only on that sweep.
    #[test]
    fn site_view_coverage_radius_uses_max_sweep_range() {
        let mut vol = synthetic_volume(25.0, 60.0);
        vol.sweeps[0].nbins = 50; // sweep0 ≈ 50 km
        let mut sweep1 = vol.sweeps[0].clone();
        sweep1.elangle = 3.0;
        sweep1.nbins = 120; // sweep1 ≈ 120 km
        vol.sweeps.push(sweep1);
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), vec![entry(vol, "v")]);
        let view = site_view_for(by_site, "fivih");

        // ~70 km north: beyond sweep0's 50 km but within sweep1's 120 km.
        let dlat_70 = 70_000.0 / EARTH_RADIUS_M * 180.0 / std::f64::consts::PI;
        let near = format!("POINT(25.0 {})", 60.0 + dlat_70);
        assert!(
            EdrEngine::query_position(&view, &near, None, None, None, None).is_ok(),
            "a point within the longest sweep's range must not be rejected"
        );
        // ~200 km: beyond every sweep → 404.
        let dlat_200 = 200_000.0 / EARTH_RADIUS_M * 180.0 / std::f64::consts::PI;
        let far = format!("POINT(25.0 {})", 60.0 + dlat_200);
        assert!(matches!(
            EdrEngine::query_position(&view, &far, None, None, None, None),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    /// A site whose only sweep has a malformed `rscale` (no usable range
    /// geometry, `coverage_radius_m == None`) fails closed: a position query
    /// is a 404, not a misleading HTTP 200 all-null.
    #[test]
    fn site_view_query_position_malformed_rscale_is_404() {
        let mut vol = synthetic_volume(25.0, 60.0);
        vol.sweeps[0].rscale = 0.0;
        let mut by_site: HashMap<String, Vec<VolumeEntry>> = HashMap::new();
        by_site.insert("fivih".to_string(), vec![entry(vol, "v")]);
        let view = site_view_for(by_site, "fivih");

        // Even at the antenna itself — no usable geometry → fail closed.
        assert!(matches!(
            EdrEngine::query_position(&view, "POINT(25.0 60.0)", None, None, None, None),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    // -- FeatureEngine: network site inventory ------------------------------

    /// Build a `PolarVolumeEngine` over a synthetic catalog for FeatureEngine
    /// tests — the engine-level analog of `site_view_for`.
    fn engine_for(
        by_site: HashMap<String, Vec<VolumeEntry>>,
        collection_id: &str,
    ) -> PolarVolumeEngine {
        let catalog = derive_catalog(by_site, &ParseCache::default(), None);
        PolarVolumeEngine {
            collection_id: collection_id.to_string(),
            source: Arc::new(Source::Local {
                data_dir: PathBuf::from("/nonexistent-test-pvol"),
                time_window: None,
            }),
            rules: CatalogRules::keeping(None),
            catalog: Arc::new(ArcSwap::from_pointee(catalog)),
            parse_cache: Arc::default(),
            poll_interval: Duration::from_secs(30),
            resampling: ResamplingMethod::default(),
            prewarm: Prewarm::default_quantity(1),
            demand: pixel_demand_slot(collection_id),
            shutdown: Shutdown::new(),
        }
    }

    /// Two sites at distinct antenna positions, keyed by NOD.
    fn two_site_engine() -> PolarVolumeEngine {
        let mut by_site = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(24.5, 60.3), "v0")],
        );
        by_site.insert(
            "fikor".to_string(),
            vec![entry(synthetic_volume(21.0, 60.0), "v0")],
        );
        engine_for(by_site, "radar-fi-volume-local-h5")
    }

    #[test]
    fn site_property_filters_apply_before_paging() {
        let engine = two_site_engine();
        let mut query = FeatureQuery {
            property_filters: vec![
                ("nod".into(), "fivih".into()),
                ("quantities".into(), "DBZH".into()),
            ],
            limit: 1,
            ..Default::default()
        };
        let page = engine.get_features(&query).unwrap();
        assert_eq!(page.number_matched, Some(1));
        assert_eq!(page.features[0].id, "fivih");
        query.offset = 1;
        let page = engine.get_features(&query).unwrap();
        assert_eq!(page.number_matched, Some(1));
        assert!(page.features.is_empty());
        query.property_filters[1].1 = "nonexistent".into();
        assert_eq!(engine.get_features(&query).unwrap().number_matched, Some(0));
    }

    #[test]
    fn features_list_sites_sorted_with_properties() {
        let engine = two_site_engine();
        let page = FeatureEngine::get_features(&engine, &FeatureQuery::default()).unwrap();
        assert_eq!(page.number_matched, Some(2));
        assert_eq!(page.number_returned, 2);
        // Stable NOD-sorted order: fikor before fivih.
        let ids: Vec<&str> = page.features.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["fikor", "fivih"]);

        let vih = page.features.iter().find(|f| f.id == "fivih").unwrap();
        match vih.geometry.as_ref() {
            Geometry::Point { x, y } => {
                assert_eq!((*x, *y), (24.5, 60.3));
            }
            _ => panic!("expected Point"),
        }
        let p = &vih.properties;
        assert_eq!(p.get("nod"), Some(&PropertyValue::String("fivih".into())));
        assert_eq!(
            p.get("name"),
            Some(&PropertyValue::String("Test Site".into()))
        );
        assert_eq!(p.get("wmo"), Some(&PropertyValue::Null));
        assert_eq!(
            p.get("antenna_height_m"),
            Some(&PropertyValue::Float(100.0))
        );
        assert_eq!(
            p.get("quantities"),
            Some(&PropertyValue::List(vec![PropertyValue::String(
                "DBZH".into()
            )]))
        );
        assert_eq!(
            p.get("elevation_angles"),
            Some(&PropertyValue::List(vec![PropertyValue::Float(0.5)]))
        );
        assert_eq!(p.get("volume_count"), Some(&PropertyValue::Integer(1)));
        assert_eq!(
            p.get("collection"),
            Some(&PropertyValue::String(
                "radar-fi-volume-local-h5-fivih".into()
            ))
        );
    }

    /// #653: a site's properties and its entry in the beam-geometry join
    /// carry what its files state of beam widths, Nyquist velocities and
    /// quality processing, and null or nothing where they state nothing.
    #[test]
    fn site_metadata_states_only_what_the_files_do() {
        use ds_core::radar_sites::RadarSiteSource;
        let volume = |bytes: &'static [u8]| {
            crate::pvol::read_polar_volume(&Bytes::from_static(bytes)).unwrap()
        };
        let by_site = HashMap::from([
            (
                "stated".to_string(),
                vec![entry(volume(crate::pvol::tests::HOW_QUALITY), "v0")],
            ),
            (
                "silent".to_string(),
                vec![entry(volume(crate::pvol::tests::COLD_BATCH), "v0")],
            ),
        ]);
        let engine = engine_for(by_site, "radar");
        let property = |nod: &str, name: &str| {
            let site = FeatureEngine::get_feature(&engine, nod).unwrap();
            site.properties.get(name).cloned().unwrap()
        };
        let sweep = |angle: f64, ni: PropertyValue| {
            PropertyValue::Object(vec![
                ("elevation_angle".into(), PropertyValue::Float(angle)),
                ("nyquist_velocity_ms".into(), ni),
            ])
        };
        use PropertyValue::{Float, List, Null};
        assert_eq!(property("stated", "beamwidth_h_deg"), Float(1.1));
        assert_eq!(property("stated", "beamwidth_v_deg"), Float(0.9));
        assert_eq!(
            property("stated", "nyquist_velocities"),
            List(vec![
                sweep(0.5, Float(24.0)),
                sweep(1.0, Float(40.125)),
                sweep(1.5, Null),
            ])
        );
        assert_eq!(
            property("stated", "quality_tasks"),
            List(
                [
                    "fi.fmi.rack.AnDRe.Detector.OverallQuality",
                    "pl.imgw.quality.qi_total",
                    "se.smhi.detector.beamblockage",
                ]
                .map(|t| PropertyValue::String(t.into()))
                .to_vec()
            )
        );
        assert_eq!(property("silent", "beamwidth_h_deg"), Null);
        assert_eq!(property("silent", "beamwidth_v_deg"), Null);
        assert_eq!(
            property("silent", "nyquist_velocities"),
            List(vec![sweep(0.5, Null), sweep(1.0, Null)])
        );
        assert_eq!(property("silent", "quality_tasks"), List(vec![]));
        let widths: Vec<_> = engine
            .radar_sites()
            .into_iter()
            .map(|s| (s.id, s.lowest_beamwidth_v_deg))
            .collect();
        assert_eq!(
            widths,
            [("silent".into(), None), ("stated".into(), Some(0.9))]
        );
    }

    /// #1143: the inventory's temporal extent spans its volumes, the
    /// times `datetime` selects sites by; each site links to its own
    /// collection; the collection says its items are sites.
    #[test]
    fn inventory_spans_its_volumes_and_links_each_site() {
        let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().with_timezone(&Utc);
        let stamped = |lon, lat, t: &str| {
            let mut volume = synthetic_volume(lon, lat);
            volume.time = at(t);
            volume
        };
        let mut by_site = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![
                entry(stamped(24.5, 60.3, "2026-10-16T06:05:00Z"), "span-a"),
                entry(stamped(24.5, 60.3, "2026-10-16T06:10:00Z"), "span-b"),
            ],
        );
        by_site.insert(
            "fikor".to_string(),
            vec![entry(stamped(21.0, 60.0, "2026-10-16T06:00:00Z"), "span-c")],
        );
        let engine = engine_for(by_site, "radar");
        assert_eq!(
            FeatureEngine::temporal_extent(&engine),
            Some((at("2026-10-16T06:00:00Z"), at("2026-10-16T06:10:00Z")))
        );
        let site = FeatureEngine::get_feature(&engine, "fivih").unwrap();
        assert_eq!(
            site.related,
            [ds_core::feature::Related {
                target: ds_core::feature::RelatedTarget::Collection("radar-fivih".into()),
                title: "Radar site collection".into(),
            }]
        );
        assert!(FeatureEngine::items_description(&engine)
            .unwrap()
            .starts_with("Radar site inventory: one point per radar."));
        assert_eq!(
            features_time_of(&HashMap::new()),
            None,
            "no volume, no span"
        );
    }

    #[test]
    fn get_feature_hit_and_miss() {
        let engine = two_site_engine();
        assert_eq!(
            FeatureEngine::get_feature(&engine, "fivih").unwrap().id,
            "fivih"
        );
        assert!(matches!(
            FeatureEngine::get_feature(&engine, "nope"),
            Err(DataServerError::FeatureNotFound(_))
        ));
    }

    #[test]
    fn feature_count_and_spatial_extent_cover_all_sites() {
        let engine = two_site_engine();
        assert_eq!(FeatureEngine::feature_count(&engine), 2);
        let ext = FeatureEngine::spatial_extent(&engine).expect("extent");
        // Tight to the antenna *points* — NOT the (~100 km wide) coverage bbox
        // these synthetic sites also carry — so the extent matches what `bbox`
        // filters on. fikor (21.0, 60.0) and fivih (24.5, 60.3).
        assert_eq!(
            ext,
            [21.0, 60.0, 24.5, 60.3],
            "extent must bound antenna points only, got {ext:?}"
        );
    }

    #[test]
    fn bbox_filters_by_antenna_position() {
        let engine = two_site_engine();
        // A tight box around fivih (24.5, 60.3) excludes fikor (21.0, 60.0).
        let bbox = Bbox::new(24.0, 60.0, 25.0, 60.5).unwrap();
        let page = FeatureEngine::get_features(
            &engine,
            &FeatureQuery {
                bbox: Some(bbox),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.number_matched, Some(1));
        assert_eq!(page.features[0].id, "fivih");
    }

    #[test]
    fn datetime_filters_by_data_in_window() {
        let engine = two_site_engine();
        let past = DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let near_future = DateTime::parse_from_rfc3339("2999-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Volumes are stamped Utc::now(), so a wide window includes both sites…
        let wide = FeatureEngine::get_features(
            &engine,
            &FeatureQuery {
                datetime: Some(DatetimeInterval {
                    start: Some(past),
                    end: Some(near_future),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(wide.number_matched, Some(2));
        // …and a purely historical window includes neither.
        let old = FeatureEngine::get_features(
            &engine,
            &FeatureQuery {
                datetime: Some(DatetimeInterval {
                    start: None,
                    end: Some(past),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(old.number_matched, Some(0));
    }

    #[test]
    fn pagination_limit_offset_and_next() {
        let engine = two_site_engine();
        let first = FeatureEngine::get_features(
            &engine,
            &FeatureQuery {
                limit: 1,
                offset: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(first.number_matched, Some(2));
        assert_eq!(first.number_returned, 1);
        assert_eq!(first.features[0].id, "fikor");
        assert_eq!(first.next_offset, Some(1));

        let second = FeatureEngine::get_features(
            &engine,
            &FeatureQuery {
                limit: 1,
                offset: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(second.features[0].id, "fivih");
        assert_eq!(second.next_offset, None);
    }

    #[test]
    fn limit_zero_returns_empty_page_not_all() {
        // Convention parity with CsvEngine: limit 0 ⇒ zero items (number_matched
        // still reflects the full set). The API layer clamps limit to >= 1, so
        // 0 only reaches here from internal callers.
        let engine = two_site_engine();
        let page = FeatureEngine::get_features(
            &engine,
            &FeatureQuery {
                limit: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.number_matched, Some(2));
        assert_eq!(page.number_returned, 0);
        assert!(page.features.is_empty());
    }

    #[test]
    fn data_version_is_deterministic_and_inventory_sensitive() {
        let two = two_site_engine();
        // Deterministic for a fixed snapshot.
        assert_eq!(
            FeatureEngine::data_version(&two),
            FeatureEngine::data_version(&two)
        );
        // A different site set hashes differently.
        let mut one_site = HashMap::new();
        one_site.insert(
            "fivih".to_string(),
            vec![entry(synthetic_volume(24.5, 60.3), "v0")],
        );
        let one = engine_for(one_site, "radar-fi-volume-local-h5");
        assert_ne!(
            FeatureEngine::data_version(&one),
            FeatureEngine::data_version(&two)
        );
    }

    /// The content hash reflects metadata-only corrections (PLC, antenna
    /// height) that feed Feature properties — not just the site set / time.
    #[test]
    fn feature_version_reflects_metadata_corrections() {
        fn meta_with(plc: Option<&str>, height_m: f64) -> SiteMeta {
            SiteMeta {
                lon: 24.5,
                lat: 60.3,
                plc: plc.map(String::from),
                wmo: None,
                height_m,
                raster_info: NO_SITE_INFO.clone(),
                quantities: vec!["DBZH".to_string()],
                descriptions: Arc::default(),
                times: vec![],
                spatial_extent: None,
                coverage_radius_m: None,
                lowest_sweep_range_m: None,
                beamwidth_h_deg: None,
                beamwidth_v_deg: None,
                nyquist: Vec::new(),
                quality_tasks: Vec::new(),
                vertical: None,
                volume_info: Arc::default(),
                location: Arc::default(),
            }
        }
        let nods = vec!["fivih".to_string()];
        let base: HashMap<String, SiteMeta> =
            [("fivih".to_string(), meta_with(Some("Vihti"), 100.0))]
                .into_iter()
                .collect();
        let v0 = feature_version_of(&nods, &base);
        assert_eq!(v0, feature_version_of(&nods, &base), "deterministic");

        let plc_fixed: HashMap<String, SiteMeta> = [(
            "fivih".to_string(),
            meta_with(Some("Vihti (corrected)"), 100.0),
        )]
        .into_iter()
        .collect();
        assert_ne!(v0, feature_version_of(&nods, &plc_fixed), "PLC change");

        // #653: each of the properties read from `how` and quality groups.
        let changes: [fn(&mut SiteMeta); 4] = [
            |m| m.beamwidth_h_deg = Some(1.0),
            |m| m.beamwidth_v_deg = Some(1.0),
            |m| m.nyquist = vec![(0.5, Some(48.0))],
            |m| m.quality_tasks = vec!["task".into()],
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut meta = meta_with(Some("Vihti"), 100.0);
            change(&mut meta);
            let changed = HashMap::from([("fivih".to_string(), meta)]);
            assert_ne!(v0, feature_version_of(&nods, &changed), "change {i}");
        }

        let height_fixed: HashMap<String, SiteMeta> =
            [("fivih".to_string(), meta_with(Some("Vihti"), 101.0))]
                .into_iter()
                .collect();
        assert_ne!(
            v0,
            feature_version_of(&nods, &height_fixed),
            "height change"
        );
    }

    /// Grow a process-wide cache by 1 MiB through `resize`, check `metrics`
    /// reports it, and give it its size back: other tests share it.
    fn resizes_in_place(metrics: impl Fn() -> ds_cache::CacheMetrics, resize: fn(u64) -> u64) {
        let before = metrics().capacity_bytes;
        resize(before + ds_cache::MIB);
        assert_eq!(metrics().capacity_bytes, before + ds_cache::MIB);
        resize(before);
        assert_eq!(metrics().capacity_bytes, before);
    }

    /// #1311: the process-wide pixel, voxel-grid, composite and cell-set
    /// caches resize in place and report their new capacities. Never to 0:
    /// other tests read a disabled pixel cache as pre-warm off.
    #[test]
    fn the_process_wide_caches_resize_in_place() {
        resizes_in_place(|| pixel_cache_metrics().cache, resize_pixel_cache);
        resizes_in_place(voxel_grid_cache_metrics, resize_voxel_grid_cache);
        resizes_in_place(
            crate::composite_cache_metrics,
            crate::resize_composite_cache,
        );
        resizes_in_place(crate::cell_set_cache_metrics, crate::resize_cell_set_cache);
    }

    // -- Scan metrics (#193) ------------------------------------------------

    /// #193: every scan of a local source is counted, the construction scan
    /// included, with each volume taken from the parse cache or read: a
    /// later scan reads only what the cache lacks, a file that does not
    /// parse is read again by every scan, and a scan that cannot list the
    /// source counts as failed and keeps the catalog.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scans_count_parse_cache_hits_misses_and_failures() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("volumes");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("a.h5"), COLD_BATCH).unwrap();
        std::fs::write(data.join("broken.h5"), b"not an HDF5 file").unwrap();
        let config = ds_core::config::OdimConfig {
            prewarm_sweeps: 0,
            ..empty_config()
        };
        let engine = PolarVolumeEngine::new("pvol-scans-193", data.to_str(), &config).unwrap();
        let built = engine.scan_metrics();
        assert!(built.last_scan > Duration::ZERO, "{built:?}");
        assert_eq!(
            ScanMetrics {
                last_scan: Duration::ZERO,
                ..built
            },
            ScanMetrics {
                scans_ok: 1,
                parsed: 1,
                parse_failures: 1,
                volumes: 1,
                sites: 1,
                ..ScanMetrics::default()
            }
        );
        assert_eq!(engine.storage_bytes_read(), 0, "a local source");

        engine.poll_once().await;
        let polled = engine.scan_metrics();
        assert_eq!(
            (polled.scans_ok, polled.cached, polled.parsed),
            (2, 1, 1),
            "{polled:?}"
        );
        assert_eq!(
            polled.parse_failures, 2,
            "the broken file is read again: {polled:?}"
        );

        std::fs::remove_dir_all(&data).unwrap();
        engine.poll_once().await;
        let failed = engine.scan_metrics();
        assert_eq!((failed.scans_ok, failed.scans_failed), (2, 1), "{failed:?}");
        assert_eq!(
            (failed.volumes, failed.sites),
            (1, 1),
            "the catalog is kept"
        );
    }

    /// #193: a remote scan counts a download that fails as a read failure
    /// and one that does not parse as a parse failure, both parse-cache
    /// misses; the downloads count in `storage_bytes_read`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_scans_count_read_failures_and_the_bytes_downloaded() {
        use ds_storage::object_store::{ObjectStoreExt, PutPayload};
        let inner = Arc::new(ds_storage::object_store::memory::InMemory::new());
        let put = |key: &'static str, bytes: &'static [u8]| {
            let inner = inner.clone();
            async move {
                let key = ds_storage::object_store::path::Path::from(key);
                inner
                    .put(&key, PutPayload::from_static(bytes))
                    .await
                    .unwrap();
            }
        };
        put("scan-193/202609161200_test_PVOL.h5", COLD_BATCH).await;
        put("scan-193/202609161205_test_PVOL.h5", COLD_BATCH).await;
        let counted = CountingStore::new(inner.clone());
        let store = ds_storage::DataStore::new(counted.clone());
        let engine =
            PolarVolumeEngine::new_remote_for_test("pvol-remote-193", store, "scan-193/").unwrap();
        let built = engine.scan_metrics();
        assert_eq!(
            (built.scans_ok, built.parsed, built.volumes),
            (1, 2, 2),
            "{built:?}"
        );
        let len = COLD_BATCH.len() as u64;
        assert_eq!(engine.storage_bytes_read(), 2 * len, "both downloads");

        let forbidden = "scan-193/202609161210_test_PVOL.h5";
        put(forbidden, COLD_BATCH).await;
        counted.forbid(forbidden, true);
        put("scan-193/202609161215_test_PVOL.h5", b"not an HDF5 file").await;
        engine.poll_once().await;
        let polled = engine.scan_metrics();
        assert_eq!(
            ScanMetrics {
                last_scan: Duration::ZERO,
                ..polled
            },
            ScanMetrics {
                scans_ok: 2,
                cached: 2,
                parsed: 2,
                read_failures: 1,
                parse_failures: 1,
                volumes: 2,
                sites: 1,
                ..ScanMetrics::default()
            }
        );
        // The broken file's download at least; the poll also builds the
        // `CELLS` sets of the catalogued volumes from downloads of its own.
        assert!(engine.storage_bytes_read() >= 2 * len + 16);
    }

    /// #193: each site's timeline is its newest volume, with the spacing of
    /// its newest volumes as its expected interval, `None` for a single
    /// volume.
    #[test]
    fn site_timelines_are_each_sites_newest_volume_and_spacing() {
        let now = Utc::now();
        let at = |minutes_ago: i64, lon: f64, id: &str| {
            let mut volume = synthetic_volume(lon, 60.0);
            volume.time = now - chrono::Duration::minutes(minutes_ago);
            entry(volume, id)
        };
        let mut by_site = HashMap::new();
        by_site.insert(
            "fivih".to_string(),
            vec![
                at(20, 24.5, "ages-a"),
                at(15, 24.5, "ages-b"),
                at(10, 24.5, "ages-c"),
            ],
        );
        by_site.insert("fikor".to_string(), vec![at(30, 21.0, "ages-d")]);
        let engine = engine_for(by_site, "pvol-ages-193");
        let sites = engine.site_timelines();
        assert_eq!(sites.len(), 2, "{sites:?}");
        let (newest, interval) = sites["fivih"];
        assert_eq!(newest, now - chrono::Duration::minutes(10));
        assert_eq!(interval, Some(chrono::Duration::minutes(5)));
        assert_eq!(sites["fikor"].1, None, "one volume has no spacing");
        let metrics = engine.scan_metrics();
        assert_eq!((metrics.volumes, metrics.sites), (4, 2));
    }

    // -- Volumes the catalog leaves out (#1398) ------------------------------

    /// The committed fixture stamped as site `nod` (four letters) at `time`:
    /// a byte patch of equal length, since its old-format HDF5 headers carry
    /// no checksums.
    fn volume_at(nod: &str, time: DateTime<Utc>) -> Vec<u8> {
        let mut bytes = COLD_BATCH.to_vec();
        let mut patch = |from: &[u8], to: &str| {
            assert_eq!(from.len(), to.len());
            let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
            bytes[at..at + to.len()].copy_from_slice(to.as_bytes());
        };
        patch(b"20260916", &time.format("%Y%m%d").to_string());
        patch(b"120000", &time.format("%H%M%S").to_string());
        patch(b"NOD:test", &format!("NOD:{nod}"));
        bytes
    }

    /// A time `minute` minutes into the tests' fixed hour.
    fn minute(minute: i64) -> DateTime<Utc> {
        "2026-08-14T12:00:00Z".parse::<DateTime<Utc>>().unwrap() + chrono::Duration::minutes(minute)
    }

    /// The name a publisher gives `nod`'s volume at `time`.
    fn stamped(nod: &str, time: DateTime<Utc>) -> String {
        format!("{}_{nod}_PVOL.h5", time.format("%Y%m%d%H%M"))
    }

    /// A source over a temporary directory, read as a local directory or
    /// through the object store, and the parse cache its scans share.
    struct ScanRig {
        dir: tempfile::TempDir,
        source: Source,
        cache: ParseCache,
        rules: CatalogRules,
    }

    impl ScanRig {
        fn new(remote: bool, max_files: usize, time_window: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let time_window = time_window.map(|window| TimeWindow::parse(window).unwrap());
            let source = if remote {
                let (store, _) = ds_storage::build_store(root.to_str().unwrap()).unwrap();
                Source::Remote {
                    store,
                    endpoint: "test://local".to_string(),
                    bucket: "test".to_string(),
                    prefix_pattern: String::new(),
                    time_window,
                }
            } else {
                Source::Local {
                    data_dir: root,
                    time_window,
                }
            };
            ScanRig {
                dir,
                source,
                cache: ParseCache::default(),
                rules: CatalogRules::keeping(Some(max_files)),
            }
        }

        fn write(&self, name: &str, nod: &str, time: DateTime<Utc>) {
            std::fs::write(self.dir.path().join(name), volume_at(nod, time)).unwrap();
        }

        /// `nod`'s volume at each of `minutes`, under the publisher's names.
        fn write_stamped(&self, nod: &str, minutes: impl IntoIterator<Item = i64>) {
            for at in minutes.into_iter().map(minute) {
                self.write(&stamped(nod, at), nod, at);
            }
        }

        /// Rewrite `name` in place: same length, so only its modification
        /// time tells, set here to `time` so that the clock's tick cannot hide it.
        fn rewrite(&self, name: &str, nod: &str, time: DateTime<Utc>) {
            self.write(name, nod, time);
            let file = std::fs::File::options()
                .write(true)
                .open(self.dir.path().join(name))
                .unwrap();
            file.set_modified(time.into()).unwrap();
        }

        fn write_broken(&self, name: &str) {
            std::fs::write(self.dir.path().join(name), b"not an HDF5 file").unwrap();
        }

        fn remove(&self, name: &str) {
            std::fs::remove_file(self.dir.path().join(name)).unwrap();
        }

        /// Each site's catalogued file names, oldest first, from a scan
        /// through `cache`.
        fn scan_with(&self, cache: &ParseCache) -> std::collections::BTreeMap<String, Vec<String>> {
            self.scan_to(cache, ScanDepth::Full)
        }

        fn scan_to(
            &self,
            cache: &ParseCache,
            depth: ScanDepth,
        ) -> std::collections::BTreeMap<String, Vec<String>> {
            let catalog = scan_source(
                "scan-rig",
                &self.source,
                cache,
                &self.rules,
                depth,
                &Prewarm::default_quantity(0),
                None,
            )
            .unwrap();
            catalog
                .by_site
                .iter()
                .map(|(nod, list)| {
                    let names = list
                        .iter()
                        .map(|e| e.id.rsplit('/').next().unwrap().to_string())
                        .collect();
                    (nod.clone(), names)
                })
                .collect()
        }

        /// One poll's scan: it must build exactly what a scan that remembers
        /// nothing builds from the same files.
        fn scan(&self) -> std::collections::BTreeMap<String, Vec<String>> {
            let catalog = self.scan_with(&self.cache);
            assert_eq!(catalog, self.scan_with(&ParseCache::default()));
            catalog
        }

        /// The volumes this rig's scans have read and parsed, and the files
        /// they have read that did not parse.
        fn reads(&self) -> (u64, u64) {
            let counts = self.cache.counts.snapshot(0, 0, 0);
            (counts.parsed, counts.parse_failures)
        }
    }

    /// #1398: a volume `max_files` trims is read once. Before, it left the
    /// parse cache, so every scan read it again: from the object store,
    /// a download of up to 64 MiB, parsed, pre-warmed and thrown away.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_scan_reads_nothing_max_files_trimmed() {
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 2, None);
            rig.write_stamped("sita", 0..6);
            rig.write_stamped("sitb", 0..6);
            let first = rig.scan();
            assert_eq!(rig.reads(), (12, 0), "remote {remote}");
            assert_eq!(
                first["sita"],
                [stamped("sita", minute(4)), stamped("sita", minute(5))]
            );
            assert_eq!(rig.scan(), first);
            assert_eq!(rig.reads(), (12, 0), "remote {remote}: nothing read again");

            // A new volume is the one read, and pushes the oldest kept out.
            rig.write_stamped("sita", [6]);
            let third = rig.scan();
            assert_eq!(rig.reads(), (13, 0), "remote {remote}");
            assert_eq!(
                third["sita"],
                [stamped("sita", minute(5)), stamped("sita", minute(6))]
            );
            assert_eq!(third["sitb"], first["sitb"]);
            assert_eq!(rig.scan(), third);
            assert_eq!(rig.reads(), (13, 0), "remote {remote}: nothing read again");
        }
    }

    /// #1398: the construction scan of a remote source reads the newest
    /// volume per stream. The first poll reads the rest once, and only
    /// that poll.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_poll_after_a_bootstrap_scan_reads_the_rest_once() {
        let rig = ScanRig::new(true, 2, None);
        rig.write_stamped("sita", 0..5);
        let bootstrap = rig.scan_to(&rig.cache, ScanDepth::Bootstrap);
        assert_eq!(bootstrap["sita"], [stamped("sita", minute(4))]);
        assert_eq!(rig.reads(), (1, 0));

        let first = rig.scan();
        assert_eq!(
            first["sita"],
            [stamped("sita", minute(3)), stamped("sita", minute(4))]
        );
        assert_eq!(rig.reads(), (5, 0), "each volume read once");
        assert_eq!(rig.scan(), first);
        assert_eq!(rig.reads(), (5, 0), "and nothing read again");
    }

    /// #1398: what the issue's metric shows, through a built engine and its
    /// polls: `parsed` rises by the new volumes alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn polls_count_only_new_volumes_as_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let write = |at: DateTime<Utc>| {
            let path = dir.path().join(stamped("sita", at));
            std::fs::write(path, volume_at("sita", at)).unwrap();
        };
        (0..5).map(minute).for_each(write);
        let config = ds_core::config::OdimConfig {
            max_files: Some(2),
            prewarm_sweeps: 0,
            ..empty_config()
        };
        let engine =
            PolarVolumeEngine::new("pvol-trim-1398", dir.path().to_str(), &config).unwrap();
        let built = engine.scan_metrics();
        assert_eq!((built.parsed, built.volumes), (5, 2), "{built:?}");

        engine.poll_once().await;
        let polled = engine.scan_metrics();
        assert_eq!(
            (polled.parsed, polled.cached, polled.volumes),
            (5, 2, 2),
            "{polled:?}"
        );

        write(minute(5));
        engine.poll_once().await;
        let grown = engine.scan_metrics();
        assert_eq!(
            (grown.parsed, grown.cached, grown.volumes),
            (6, 4, 2),
            "{grown:?}"
        );
    }

    /// #1398: GETs counted at the store: an object `max_files` trims is
    /// downloaded once, however many polls list it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trimmed_object_is_downloaded_once() {
        use ds_storage::object_store::{ObjectStoreExt, PutPayload};
        let inner = Arc::new(ds_storage::object_store::memory::InMemory::new());
        let keys: Vec<String> = (0..5)
            .map(|i| format!("trim-1398/{}", stamped("sita", minute(i))))
            .collect();
        for (i, key) in keys.iter().enumerate() {
            inner
                .put(
                    &ds_storage::object_store::path::Path::from(key.as_str()),
                    PutPayload::from(volume_at("sita", minute(i as i64))),
                )
                .await
                .unwrap();
        }
        let counted = CountingStore::new(inner.clone());
        let store = ds_storage::DataStore::new(counted.clone());
        let source = Source::Remote {
            store: store.clone(),
            endpoint: "test://local".to_string(),
            bucket: "test".to_string(),
            prefix_pattern: "trim-1398/".to_string(),
            time_window: None,
        };
        let cache = ParseCache::default();
        let scan = || {
            scan_source(
                "trim-1398",
                &source,
                &cache,
                &CatalogRules::keeping(Some(2)),
                ScanDepth::Full,
                &Prewarm::default_quantity(0),
                None,
            )
            .unwrap()
        };
        assert_eq!(scan().volumes, 2);
        let downloaded = store.bytes_read();
        assert_eq!(downloaded, 5 * COLD_BATCH.len() as u64, "each read once");
        // A read is one store call: the GET, which carries the size check.
        let calls = |key: &String| counted.gets(key);
        let after_first: Vec<usize> = keys.iter().map(calls).collect();
        assert_eq!(after_first, [1; 5]);
        for _ in 0..3 {
            assert_eq!(scan().volumes, 2);
        }
        assert_eq!(store.bytes_read(), downloaded, "no download since");
        let after_more: Vec<usize> = keys.iter().map(calls).collect();
        assert_eq!(after_more, after_first, "no store call for any of them");
    }

    /// #1398 and the #573 split layouts: one volume spread over per-sweep
    /// files under ORD's `{nod}@{stamp}@{angles}@{quantities}.h5` names, in
    /// which a scan finds no timestamp, so nothing can rank them before
    /// reading them. `max_files` counts catalog entries, one per file, until
    /// #573 groups them: the newest entries stay exactly those, also where
    /// a volume straddles the cap and its files tie on time, and none is
    /// read twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn split_volumes_keep_their_newest_files_and_are_read_once() {
        let name = |stamp: &str, angle: &str| format!("sita@20260814T{stamp}@{angle}@DBZH.h5");
        assert_eq!(parse_key_timestamp(&name("1200", "0.5")), None);
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 4, None);
            for (stamp, at) in [("1200", 0), ("1205", 5), ("1210", 10)] {
                for angle in ["0.5", "1.0"] {
                    rig.write(&name(stamp, angle), "sita", minute(at));
                }
            }
            let first = rig.scan();
            assert_eq!(rig.reads(), (6, 0), "remote {remote}");
            assert_eq!(
                first["sita"],
                [
                    name("1205", "0.5"),
                    name("1205", "1.0"),
                    name("1210", "0.5"),
                    name("1210", "1.0"),
                ]
            );
            assert_eq!(rig.scan(), first);
            assert_eq!(rig.reads(), (6, 0), "remote {remote}: nothing read again");

            // The next volume's first sweep: the cap now cuts a volume.
            rig.write(&name("1215", "0.5"), "sita", minute(15));
            assert_eq!(
                rig.scan()["sita"],
                [
                    name("1205", "1.0"),
                    name("1210", "0.5"),
                    name("1210", "1.0"),
                    name("1215", "0.5"),
                ]
            );
            assert_eq!(rig.reads(), (7, 0), "remote {remote}");
            rig.scan();
            assert_eq!(rig.reads(), (7, 0), "remote {remote}: nothing read again");
        }
    }

    /// #1398: a volume's own time ranks it, not its name: a name's stamp can
    /// run against it, and a name may have none. Reading each file once is
    /// all a later scan needs to rank it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_volume_time_ranks_not_the_file_name() {
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 2, None);
            rig.write("209901010000_sita_PVOL.h5", "sita", minute(0));
            rig.write("200001010000_sita_PVOL.h5", "sita", minute(3));
            rig.write("unstamped_two.h5", "sita", minute(1));
            rig.write("unstamped_one.h5", "sita", minute(2));
            let first = rig.scan();
            assert_eq!(
                first["sita"],
                ["unstamped_one.h5", "200001010000_sita_PVOL.h5"],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (4, 0), "remote {remote}");
            assert_eq!(rig.scan(), first);
            assert_eq!(rig.reads(), (4, 0), "remote {remote}: nothing read again");
        }
    }

    /// #1398: a newest file that does not parse takes no place: the site
    /// keeps `max_files` volumes that do. It is read again by every scan, as
    /// before, since it may be a publisher's upload still in progress.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broken_newest_file_costs_the_site_no_volume() {
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 2, None);
            rig.write_stamped("sita", 0..4);
            rig.write_broken(&stamped("sita", minute(9)));
            let first = rig.scan();
            assert_eq!(
                first["sita"],
                [stamped("sita", minute(2)), stamped("sita", minute(3))],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (4, 1), "remote {remote}");
            assert_eq!(rig.scan(), first);
            assert_eq!(rig.reads(), (4, 2), "remote {remote}: only the broken file");

            // Once complete, it is a new volume like any other.
            rig.write_stamped("sita", [9]);
            assert_eq!(
                rig.scan()["sita"],
                [stamped("sita", minute(3)), stamped("sita", minute(9))],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (5, 2), "remote {remote}");
        }
    }

    /// #1398: a trimmed volume the catalog has room for again returns within
    /// the scan that finds the room, read once: only it, and the next one if
    /// it no longer parses. A volume left out and removed is forgotten, so a
    /// file back under that name is new.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trimmed_volume_returns_when_the_catalog_has_room() {
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 2, None);
            rig.write_stamped("sita", 0..6);
            rig.scan();
            assert_eq!(rig.reads(), (6, 0), "remote {remote}");

            // A kept volume removed: the newest trimmed one takes its place.
            rig.remove(&stamped("sita", minute(5)));
            assert_eq!(
                rig.scan()["sita"],
                [stamped("sita", minute(3)), stamped("sita", minute(4))],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (7, 0), "remote {remote}: only that one read");

            // The one to return no longer parses: the next takes its place.
            rig.write_broken(&stamped("sita", minute(2)));
            rig.remove(&stamped("sita", minute(4)));
            assert_eq!(
                rig.scan()["sita"],
                [stamped("sita", minute(1)), stamped("sita", minute(3))],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (8, 1), "remote {remote}");

            // A volume arriving late ranks below what is kept: read once.
            rig.write("late.h5", "sita", minute(0) - chrono::Duration::minutes(1));
            rig.scan();
            assert_eq!(rig.reads(), (9, 2), "remote {remote}");
            rig.scan();
            assert_eq!(rig.reads(), (9, 3), "remote {remote}: not read again");

            // A late volume and a removal in one scan: the remembered volume
            // ranking above the late one returns, and the late one leaves.
            rig.remove(&stamped("sita", minute(3)));
            rig.write("later.h5", "sita", minute(0) - chrono::Duration::minutes(2));
            assert_eq!(
                rig.scan()["sita"],
                [stamped("sita", minute(0)), stamped("sita", minute(1))],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (11, 4), "remote {remote}");

            // Removed while left out, then back under that name with another
            // time: read as the new file it is.
            rig.remove("late.h5");
            rig.scan();
            rig.write("late.h5", "sita", minute(30));
            assert_eq!(
                rig.scan()["sita"],
                [stamped("sita", minute(1)), "late.h5".to_string()],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (12, 6), "remote {remote}");
        }
    }

    /// #1398 review: a source that reuses fixed names, here overwriting its
    /// oldest slot on each cycle, must not freeze: a rewritten file is not
    /// the volume remembered of it, so it is read again, and only it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rewritten_remembered_file_is_read_again() {
        let slot = |i: usize| format!("slot{i}.h5");
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 2, None);
            for i in 0..4 {
                rig.write(&slot(i), "sita", minute(i as i64));
            }
            assert_eq!(rig.scan()["sita"], [slot(2), slot(3)], "remote {remote}");
            assert_eq!(rig.reads(), (4, 0), "remote {remote}");

            // Slots 0, 1, 2 and 3 in turn hold the newest volume.
            let mut newest_two = [slot(3), slot(3)];
            for write in 0..8 {
                let at = 10 + write as i64;
                rig.rewrite(&slot(write % 4), "sita", minute(at));
                newest_two = [newest_two[1].clone(), slot(write % 4)];
                assert_eq!(
                    rig.scan()["sita"],
                    newest_two,
                    "remote {remote}, write {write}"
                );
                assert_eq!(rig.reads(), (5 + write as u64, 0), "remote {remote}");
            }
            rig.scan();
            assert_eq!(
                rig.reads(),
                (12, 0),
                "remote {remote}: nothing changed, no read"
            );
        }
    }

    /// #294: a kept file rewritten in place is read again by the next scan,
    /// once, and ranks by its new time. #1398: trimmed, it is known by the
    /// version it was read as.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_rewritten_while_kept_is_read_by_the_next_scan() {
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 2, None);
            rig.write_stamped("sita", 0..2);
            rig.write("slot.h5", "sita", minute(2));
            rig.scan();
            assert_eq!(rig.reads(), (3, 0), "remote {remote}");

            // Kept as minute 1; its new content is the newest volume.
            rig.rewrite(&stamped("sita", minute(1)), "sita", minute(9));
            for _ in 0..2 {
                let catalog = rig.scan();
                assert_eq!(rig.reads(), (4, 0), "remote {remote}");
                assert_eq!(
                    catalog["sita"],
                    ["slot.h5".to_string(), stamped("sita", minute(1))],
                    "remote {remote}"
                );
            }

            // Trimmed by two newer volumes, it is left unread.
            rig.write_stamped("sita", [10, 11]);
            rig.scan();
            rig.scan();
            assert_eq!(rig.reads(), (6, 0), "remote {remote}");
        }
    }

    /// `volume_at` with other data: its base DBZH moment reads 51 for 11, or,
    /// with `turned`, every sweep has 8 rays of 4 bins for 4 of 8.
    fn rewritten_volume(nod: &str, time: DateTime<Utc>, turned: bool) -> Vec<u8> {
        let mut bytes = volume_at(nod, time);
        let base = bytes.windows(32).position(|w| w == [11; 32]).unwrap();
        bytes[base..base + 32].fill(51);
        if turned {
            let all = |bytes: &[u8], what: &[u8]| -> Vec<usize> {
                let at = |i: &usize| bytes[*i..].starts_with(what);
                (0..bytes.len()).filter(at).collect()
            };
            let dims = |a: u64, b: u64| [a.to_le_bytes(), b.to_le_bytes()].concat();
            let shapes = all(&bytes, &dims(4, 8));
            assert!(shapes.len() >= 4, "a dataspace per moment");
            for at in shapes {
                bytes[at..at + 16].copy_from_slice(&dims(8, 4));
            }
            for (name, old, new) in [(&b"nrays\0"[..], 4u64, 8u64), (b"nbins\0", 8, 4)] {
                for at in all(&bytes, name) {
                    let value = all(&bytes[at..at + 96], &old.to_le_bytes())[0] + at;
                    bytes[value..value + 8].copy_from_slice(&new.to_le_bytes());
                }
            }
        }
        bytes
    }

    /// #294: a volume rewritten in place under its own name and time is
    /// served as it is now, once a scan has listed it: no array, known-bad
    /// moment, voxel grid or cell set of the old file answers for it, and the
    /// API caches see another frame. Its geometry may have changed with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_volume_rewritten_in_place_is_drawn_as_it_is_now() {
        for (remote, turned) in [(false, false), (false, true), (true, false), (true, true)] {
            let context = format!("remote {remote}, turned {turned}");
            let rig = ScanRig::new(remote, 8, None);
            let name = stamped("sita", minute(5));
            rig.write_stamped("sita", [0, 5]);
            let scan = || {
                scan_source(
                    "rewrite-294",
                    &rig.source,
                    &rig.cache,
                    &rig.rules,
                    ScanDepth::Full,
                    &Prewarm::default_quantity(1),
                    None,
                )
                .unwrap()
            };
            let view = PolarVolumeSiteView {
                catalog: Arc::new(ArcSwap::from_pointee(scan())),
                source: Arc::new(rig.source.clone()),
                nod: "sita".to_string(),
                collection_id: "rewrite-294".to_string(),
                resampling: ResamplingMethod::default(),
                _slot: Arc::default(),
            };
            let version = |layer, at| view.content_version_for(layer, Some(minute(at)), None, None);
            // The base sweep's shape and the value every one of its bins has.
            let base = || {
                let catalog = view.catalog.load();
                let entry = catalog.by_site["sita"].last().unwrap();
                let sweep = &entry.volume.sweeps[0];
                let moment = &sweep.moments[0];
                let pix = Pixels {
                    moments: None,
                    source: &view.source,
                    handle: None,
                };
                let raw = pix
                    .moment(&entry.id, &entry.volume, moment, sweep.nrays, sweep.nbins)
                    .unwrap()?;
                let (grid, _) = view
                    .voxel_grid_cached(entry, "DBZH", [8, 8, 8], None)
                    .unwrap();
                let value = raw.sample(0, 0, 1.0, 0.0, 255.0, None);
                Some(((sweep.nrays, sweep.nbins), value, grid))
            };
            let before = base().expect(&context);
            assert_eq!(before.0, (4, 8), "{context}");
            assert_eq!([version(None, 0), version(None, 5)], [0, 0], "{context}");
            assert!(view.volume_info().revisions.is_empty(), "{context}");

            std::fs::write(
                rig.dir.path().join(&name),
                rewritten_volume("sita", minute(5), turned),
            )
            .unwrap();
            if turned {
                // A cold read of the new file under the old geometry fails,
                // and is remembered for the old version only.
                let catalog = view.catalog.load();
                let entry = catalog.by_site["sita"].last().unwrap();
                let id = pixel_cache_id(&view.source, &entry.id, entry.volume.version.as_ref());
                // VRAD: nothing above read it.
                let sweep = &entry.volume.sweeps[1];
                let pix = Pixels {
                    moments: None,
                    source: &view.source,
                    handle: None,
                };
                let read = pix.moment(&entry.id, &entry.volume, &sweep.moments[1], 4, 8);
                assert!(read.unwrap().is_none(), "{context}");
                assert!(
                    pixel_cache().is_known_bad(&id, &sweep.moments[1].dataset_path),
                    "{context}"
                );
            }

            view.catalog.store(Arc::new(scan()));
            let after = base().expect(&context);
            let shape = if turned { (8, 4) } else { (4, 8) };
            assert_eq!(after.0, shape, "{context}");
            assert_ne!(after.1, before.1, "{context}: the array");
            assert!(!Arc::ptr_eq(&after.2, &before.2), "{context}: the grid");
            {
                let catalog = view.catalog.load();
                let entry = catalog.by_site["sita"].last().unwrap();
                let sweep = &entry.volume.sweeps[1];
                let pix = Pixels {
                    moments: None,
                    source: &view.source,
                    handle: None,
                };
                let read = pix.moment(
                    &entry.id,
                    &entry.volume,
                    &sweep.moments[1],
                    sweep.nrays,
                    sweep.nbins,
                );
                assert!(read.unwrap().is_some(), "{context}: known bad no longer");
            }
            // Only the rewritten frame, and the CELLS windows it is in.
            let revision = version(None, 5);
            assert_ne!(revision, 0, "{context}");
            assert_eq!(version(None, 0), 0, "{context}");
            let cells = Some(crate::cells::CELLS_PARAMETER);
            assert_eq!(version(cells, 0), 0, "{context}");
            assert_ne!(version(cells, 5), 0, "{context}");
            assert_eq!(
                view.volume_info().revisions,
                [(minute(5), revision)],
                "{context}"
            );

            // An unchanged file keeps its ids and its frame's version.
            view.catalog.store(Arc::new(scan()));
            assert_eq!(version(None, 5), revision, "{context}");
            assert!(
                Arc::ptr_eq(&base().unwrap().2, &after.2),
                "{context}: an unchanged file's grid stays cached"
            );
        }
    }

    /// #294: a rewritten file that does not parse, listed half written say,
    /// leaves the volume held in the catalog, and the next scan reads it
    /// again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rewrite_that_does_not_parse_keeps_the_volume_held() {
        for remote in [false, true] {
            let rig = ScanRig::new(remote, 8, None);
            rig.write_stamped("sita", 0..2);
            let whole = rig.scan();
            let name = stamped("sita", minute(1));
            rig.write_broken(&name);
            for failed in 1..=2 {
                assert_eq!(rig.scan_with(&rig.cache), whole, "remote {remote}");
                assert_eq!(rig.reads(), (2, failed), "remote {remote}");
            }
            rig.write(&name, "sita", minute(3));
            assert_eq!(rig.scan(), whole, "remote {remote}");
            assert_eq!(rig.reads(), (3, 2), "remote {remote}");
        }
    }

    /// A source over a counting in-memory store and the parse cache of its
    /// scans, whose objects are `name`d volumes under their prefixes.
    struct CountedRig {
        inner: Arc<ds_storage::object_store::memory::InMemory>,
        counted: Arc<CountingStore>,
        source: Source,
        cache: ParseCache,
        rules: CatalogRules,
    }

    impl CountedRig {
        fn new(prefix_pattern: &str, time_window: Option<&str>, max_files: usize) -> Self {
            let inner = Arc::new(ds_storage::object_store::memory::InMemory::new());
            let counted = CountingStore::new(inner.clone());
            let source = Source::Remote {
                store: ds_storage::DataStore::new(counted.clone()),
                endpoint: "test://local".to_string(),
                bucket: "test".to_string(),
                prefix_pattern: prefix_pattern.to_string(),
                time_window: time_window.map(|window| TimeWindow::parse(window).unwrap()),
            };
            CountedRig {
                inner,
                counted,
                source,
                cache: ParseCache::default(),
                rules: CatalogRules::keeping(Some(max_files)),
            }
        }

        async fn put(&self, key: &str, time: DateTime<Utc>) {
            self.put_for("sita", key, time).await;
        }

        async fn put_for(&self, nod: &str, key: &str, time: DateTime<Utc>) {
            use ds_storage::object_store::{ObjectStoreExt, PutPayload};
            let path = ds_storage::object_store::path::Path::from(key);
            let bytes = PutPayload::from(volume_at(nod, time));
            self.inner.put(&path, bytes).await.unwrap();
        }

        async fn delete(&self, key: &str) {
            use ds_storage::object_store::ObjectStoreExt;
            let path = ds_storage::object_store::path::Path::from(key);
            self.inner.delete(&path).await.unwrap();
        }

        /// The catalog's file ids for the site, oldest first.
        fn scan(&self) -> Vec<String> {
            let mut sites = self.scan_sites(&self.cache);
            sites.remove("sita").unwrap_or_default()
        }

        /// Each site's catalogued file ids, oldest first, from a scan through
        /// `cache`.
        fn scan_sites(
            &self,
            cache: &ParseCache,
        ) -> std::collections::BTreeMap<String, Vec<String>> {
            let catalog = scan_source(
                "counted-rig",
                &self.source,
                cache,
                &self.rules,
                ScanDepth::Full,
                &Prewarm::default_quantity(0),
                None,
            )
            .unwrap();
            catalog
                .by_site
                .iter()
                .map(|(nod, list)| (nod.clone(), list.iter().map(|e| e.id.clone()).collect()))
                .collect()
        }

        fn remembered(&self) -> usize {
            self.cache.left_out.lock().unwrap().len()
        }

        /// How many of `keys` the store has been asked for, in total.
        fn calls(&self, keys: &[String]) -> usize {
            keys.iter().map(|key| self.counted.gets(key)).sum()
        }
    }

    /// #1398 review: a remembered file's failed GET ends the passes. Walking
    /// the memory a file per pass would take a batch's time for each, where a
    /// scan reading all of it fetches twelve at a time (Critical Rule 9), and
    /// leave nothing remembered. So only the file that ranks in is tried, and
    /// it and the rest stay remembered for the next scan, which reads only
    /// that file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_read_ends_the_passes_and_forgets_nothing() {
        let rig = CountedRig::new("", None, 1);
        let keys: Vec<String> = (0..6).map(|i| stamped("sita", minute(i))).collect();
        for (i, key) in keys.iter().enumerate() {
            rig.put(key, minute(i as i64)).await;
        }
        assert_eq!(rig.scan(), [keys[5].clone()]);
        assert_eq!(rig.remembered(), 5);
        let read_all = rig.calls(&keys);

        rig.delete(&keys[5]).await;
        keys[..5]
            .iter()
            .for_each(|key| rig.counted.forbid(key, true));
        assert!(rig.scan().is_empty(), "as a scan reading everything finds");
        assert_eq!(rig.remembered(), 5, "nothing forgotten");
        // The GET that the failing store refuses, of the newest alone.
        assert_eq!(rig.calls(&keys), read_all + 1);
        assert_eq!(rig.counted.gets(&keys[4]), 1 + 1);
        assert_eq!(rig.cache.counts.snapshot(0, 0, 0).read_failures, 1);

        // The store recovers: one file read, and the catalog is whole again.
        keys[..5]
            .iter()
            .for_each(|key| rig.counted.forbid(key, false));
        assert_eq!(rig.scan(), [keys[4].clone()]);
        assert_eq!(rig.remembered(), 4);
        assert_eq!(rig.calls(&keys), read_all + 1 + 1, "the GET of that one");
        assert_eq!(rig.cache.counts.snapshot(0, 0, 0).parsed, 7);
    }

    /// #1398 review: a failed read of a new file says nothing of the volumes
    /// remembered, so it ends no pass. A quiet radar has no new volume to fill
    /// its room: one object refused for another radar must not leave it short
    /// until that key reads or leaves the listing. Every radar is whole on the
    /// first scan, as a scan with an empty cache finds it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_read_of_a_new_file_does_not_stop_volumes_coming_back() {
        let rig = CountedRig::new("", None, 3);
        let key = |nod: &str, i: i64| stamped(nod, minute(i));
        let names = |nod: &str, minutes: &[i64]| -> Vec<String> {
            minutes.iter().map(|i| key(nod, *i)).collect()
        };
        for nod in ["sita", "sitb"] {
            for i in 0..6 {
                rig.put_for(nod, &key(nod, i), minute(i)).await;
            }
        }
        let first = rig.scan_sites(&rig.cache);
        assert_eq!(first["sita"], names("sita", &[3, 4, 5]));
        assert_eq!(first["sitb"], names("sitb", &[3, 4, 5]));
        assert_eq!(rig.remembered(), 6);

        // A new radar's object refused; the first radar's kept set and one of
        // the second's removed.
        let refused = key("sitc", 9);
        rig.put_for("sitc", &refused, minute(9)).await;
        rig.counted.forbid(&refused, true);
        for i in 3..6 {
            rig.delete(&key("sita", i)).await;
        }
        rig.delete(&key("sitb", 5)).await;

        let catalog = rig.scan_sites(&rig.cache);
        assert_eq!(catalog.get("sita"), Some(&names("sita", &[0, 1, 2])));
        assert_eq!(catalog.get("sitb"), Some(&names("sitb", &[2, 3, 4])));
        assert_eq!(catalog, rig.scan_sites(&ParseCache::default()));
        let counts = rig.cache.counts.snapshot(0, 0, 0);
        assert_eq!((counts.parsed, counts.read_failures), (16, 1), "{counts:?}");

        // The refused object is read again by each scan, and nothing else.
        assert_eq!(rig.scan_sites(&rig.cache), catalog);
        let counts = rig.cache.counts.snapshot(0, 0, 0);
        assert_eq!((counts.parsed, counts.read_failures), (16, 2), "{counts:?}");

        rig.counted.forbid(&refused, false);
        assert_eq!(rig.scan_sites(&rig.cache)["sitc"], [refused]);
    }

    /// #1398 review: what a failed read of a remembered file costs: its radar a
    /// slot until the file reads or leaves the listing, since the next older
    /// volume is not tried. Other radars stay whole, their files being read in
    /// the same pass.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_remembered_file_costs_only_its_radar_a_slot() {
        let rig = CountedRig::new("", None, 2);
        let key = |nod: &str, i: i64| stamped(nod, minute(i));
        for nod in ["sita", "sitb"] {
            for i in 0..4 {
                rig.put_for(nod, &key(nod, i), minute(i)).await;
            }
        }
        rig.scan_sites(&rig.cache);
        rig.delete(&key("sita", 3)).await;
        rig.delete(&key("sitb", 3)).await;
        rig.counted.forbid(&key("sita", 1), true);
        let older = rig.counted.gets(&key("sita", 0));

        for _ in 0..2 {
            let catalog = rig.scan_sites(&rig.cache);
            assert_eq!(catalog["sita"], [key("sita", 2)], "a slot short");
            assert_eq!(catalog["sitb"], [key("sitb", 1), key("sitb", 2)], "whole");
        }
        assert_eq!(
            rig.counted.gets(&key("sita", 0)),
            older,
            "the next not tried"
        );
        assert_eq!(
            rig.remembered(),
            3,
            "`sita`'s two, the refused one too, and `sitb`'s"
        );

        // It leaves the listing: the next older takes the slot.
        rig.delete(&key("sita", 1)).await;
        let catalog = rig.scan_sites(&rig.cache);
        assert_eq!(catalog["sita"], [key("sita", 0), key("sita", 2)]);
    }

    /// #1398 review: a local read that fails moves on to the next file, since
    /// local reads are one at a time whatever the scan does, and a file left
    /// unreadable must not hold a slot open. It stays remembered, and returns
    /// once it can be read.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_local_read_moves_on_to_the_next_file() {
        use std::os::unix::fs::PermissionsExt;
        let rig = ScanRig::new(false, 1, None);
        rig.write_stamped("sita", 0..3);
        rig.scan();
        let unreadable = rig.dir.path().join(stamped("sita", minute(1)));
        let set_mode = |mode: u32| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&unreadable, permissions).unwrap();
        };
        set_mode(0o000);
        if std::fs::read(&unreadable).is_ok() {
            eprintln!("skipping: this user can read a file with no permissions");
            return;
        }
        rig.remove(&stamped("sita", minute(2)));
        assert_eq!(rig.scan()["sita"], [stamped("sita", minute(0))]);
        assert_eq!(rig.reads(), (4, 0));
        assert_eq!(rig.cache.left_out.lock().unwrap().len(), 1);

        set_mode(0o644);
        assert_eq!(rig.scan()["sita"], [stamped("sita", minute(1))]);
        assert_eq!(rig.reads(), (5, 0));
    }

    /// #1398 review: a failed LIST of one prefix says nothing of its files:
    /// what is remembered of them stays, so the next clean scan reads only
    /// what the catalog held there, not the whole prefix again. A clean
    /// listing then forgets what is really gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_list_forgets_nothing_it_did_not_list() {
        let now = Utc::now();
        let day = |back: i64| now - chrono::Duration::days(back);
        // Two days inside the window, whichever day the test runs across.
        let prefix = |back: i64| day(back).format("%Y%m%d").to_string();
        let key = |back: i64, i: i64| {
            let at = day(back) + chrono::Duration::minutes(i);
            format!("{}/{}", prefix(back), stamped("sita", at))
        };
        let rig = CountedRig::new("%Y%m%d/", Some("-P3D"), 2);
        for back in [1, 2] {
            for i in 0..5 {
                let at = day(back) + chrono::Duration::minutes(i);
                rig.put(&key(back, i), at).await;
            }
        }
        let parsed = || rig.cache.counts.snapshot(0, 0, 0).parsed;
        assert_eq!(rig.scan(), [key(1, 3), key(1, 4)]);
        assert_eq!((parsed(), rig.remembered()), (10, 8));

        // Yesterday's LIST fails: the catalog is the older day's newest, as a
        // scan reading everything finds, and yesterday's memory stays.
        let failing = prefix(1);
        rig.counted
            .failing_lists
            .lock()
            .unwrap()
            .insert(failing.clone());
        assert_eq!(rig.scan(), [key(2, 3), key(2, 4)]);
        assert_eq!(parsed(), 12);
        assert_eq!(rig.remembered(), 6, "3 of the older day, 3 of yesterday");

        // Removed meanwhile: consulted only through a listed file, so harmless.
        rig.delete(&key(1, 0)).await;
        rig.counted.failing_lists.lock().unwrap().remove(&failing);

        // Back: only yesterday's two the catalog had are read.
        assert_eq!(rig.scan(), [key(1, 3), key(1, 4)]);
        assert_eq!(parsed(), 14, "not yesterday's whole prefix");
        assert_eq!(
            rig.remembered(),
            7,
            "the clean listing forgot the one removed"
        );
    }

    /// #1613: a poll whose LIST of one prefix fails, one over the listing
    /// ceiling included, keeps the volumes the catalog held below it, and
    /// neither reads nor drops them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_list_keeps_the_volumes_held_below_its_prefix() {
        let now = Utc::now();
        let at =
            |back: i64, i: i64| now - chrono::Duration::days(back) + chrono::Duration::minutes(i);
        let prefix = |back: i64| at(back, 0).format("%Y%m%d").to_string();
        let key = |back: i64, i: i64| format!("{}/{}", prefix(back), stamped("sita", at(back, i)));
        let rig = CountedRig::new("%Y%m%d/", Some("-P3D"), 3);
        rig.put(&key(2, 0), at(2, 0)).await;
        rig.put(&key(1, 0), at(1, 0)).await;
        rig.put(&key(1, 1), at(1, 1)).await;
        let poll = |held: Option<&Catalog>| {
            scan_source(
                "counted-rig",
                &rig.source,
                &rig.cache,
                &rig.rules,
                ScanDepth::Full,
                &Prewarm::default_quantity(0),
                held,
            )
            .unwrap()
        };
        let ids = |catalog: &Catalog| -> Vec<String> {
            let volumes = &catalog.by_site["sita"];
            volumes.iter().map(|volume| volume.id.clone()).collect()
        };
        let held = poll(None);
        assert_eq!(ids(&held), [key(2, 0), key(1, 0), key(1, 1)]);

        let failing = prefix(1);
        rig.counted
            .failing_lists
            .lock()
            .unwrap()
            .insert(failing.clone());
        rig.put(&key(2, 1), at(2, 1)).await;
        let during = poll(Some(&held));
        assert_eq!(ids(&during), [key(2, 1), key(1, 0), key(1, 1)]);
        let parsed = || rig.cache.counts.snapshot(0, 0, 0).parsed;
        assert_eq!(parsed(), 4, "only the new one read");

        rig.counted.failing_lists.lock().unwrap().remove(&failing);
        rig.delete(&key(1, 1)).await;
        let after = poll(Some(&during));
        assert_eq!(ids(&after), [key(2, 0), key(2, 1), key(1, 0)]);
    }

    /// #1398: a remembered volume outside the window waits there and returns
    /// once the window reaches it (a clock ahead of ours stamps a volume in
    /// the future). The newest of what is known fills the slots, not simply
    /// the newest remembered, and without a cap everything in the window does.
    #[test]
    fn a_remembered_volume_ranks_against_the_held_and_the_window() {
        let remembered = |at: i64, name: &str, nod: &str| {
            let file = PendingFile {
                id: name.to_string(),
                spec: FetchSpec::Local(PathBuf::from(name)),
                version: ObjectVersion::sized(1),
                revision: 0,
            };
            let volume = LeftOut {
                nod: nod.to_string(),
                time: minute(at),
                version: None,
                revision: 0,
            };
            (file, volume)
        };
        let held = |at: i64, id: &str| {
            let mut volume = synthetic_volume(25.0, 60.0);
            volume.time = minute(at);
            entry(volume, id)
        };
        let mut by_site = HashMap::new();
        by_site.insert("sita".to_string(), vec![held(5, "e"), held(1, "a")]);
        let none = HashSet::new();
        let mut unread = vec![
            remembered(2, "b", "sita"),
            remembered(3, "c", "sita"),
            remembered(9, "other", "sitb"),
            remembered(60, "future", "sita"),
        ];
        let names = |files: Vec<(PendingFile, LeftOut)>| {
            let mut names: Vec<String> = files.into_iter().map(|(f, _)| f.id).collect();
            names.sort();
            names
        };

        // Only `future` outranks what is held and `c`, but it is out of the
        // window; `other` has its site to itself.
        let window = Some((minute(0), minute(10)));
        let back = back_in_catalog(&by_site, &mut unread, Some(2), window, &none);
        assert_eq!(names(back), ["c", "other"]);
        assert_eq!(unread.len(), 2);

        // The window reaches it: it takes a slot from what is held.
        let window = Some((minute(0), minute(70)));
        let back = back_in_catalog(&by_site, &mut unread, Some(2), window, &none);
        assert_eq!(names(back), ["future"]);
        assert_eq!(unread.len(), 1);

        // A tie on time ranks by id, as `derive_catalog` cuts it.
        let mut ties = vec![remembered(5, "d", "sita"), remembered(5, "f", "sita")];
        let back = back_in_catalog(&by_site, &mut ties, Some(1), None, &none);
        assert_eq!(names(back), ["f"]);
        let mut by_cut = HashMap::new();
        by_cut.insert(
            "sita".to_string(),
            vec![held(5, "f"), held(5, "e"), held(5, "d")],
        );
        let catalog = derive_catalog(by_cut, &ParseCache::default(), Some(1));
        assert_eq!(catalog.by_site["sita"][0].id, "f");

        // No cap: every remembered volume has room.
        let back = back_in_catalog(&by_site, &mut unread, None, None, &none);
        assert_eq!(names(back), ["b"]);
        assert!(unread.is_empty());
    }

    /// #1398: the memory holds only what the source still lists and the
    /// catalog leaves out, and survives a scan that cannot list the source.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_memory_follows_the_listing() {
        let remembered = |rig: &ScanRig| rig.cache.left_out.lock().unwrap().len();
        let rig = ScanRig::new(false, 2, None);
        rig.write_stamped("sita", 0..5);
        rig.scan();
        assert_eq!(remembered(&rig), 3);

        rig.remove(&stamped("sita", minute(0)));
        rig.scan();
        assert_eq!(remembered(&rig), 2, "no longer listed");

        rig.remove(&stamped("sita", minute(4)));
        rig.scan();
        assert_eq!(remembered(&rig), 1, "back in the catalog");

        // A scan that fails to list leaves it as it was.
        let root = rig.dir.path().to_path_buf();
        let moved = root.with_extension("moved");
        std::fs::rename(&root, &moved).unwrap();
        let failed = scan_source(
            "scan-rig",
            &rig.source,
            &rig.cache,
            &rig.rules,
            ScanDepth::Full,
            &Prewarm::default_quantity(0),
            None,
        );
        std::fs::rename(&moved, &root).unwrap();
        assert!(failed.is_err());
        assert_eq!(remembered(&rig), 1);
        let before = rig.reads();
        rig.scan();
        assert_eq!(rig.reads(), before, "nothing read again");
    }

    /// #1398: `time_window` and `max_files` together. A volume outside the
    /// window never returns, however much room the cap has. One its name
    /// cannot rule out is read once: only reading it says what time it holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn time_window_and_max_files_bound_the_catalog_together() {
        for remote in [false, true] {
            let now = Utc::now();
            let ago = |minutes: i64| now - chrono::Duration::minutes(minutes);
            let rig = ScanRig::new(remote, 2, Some("-PT1H"));
            let name = |minutes: i64| stamped("sita", ago(minutes));
            for minutes in [10, 20, 30, 40, 180] {
                rig.write(&name(minutes), "sita", ago(minutes));
            }
            rig.write("unstamped_old.h5", "sita", ago(240));
            let first = rig.scan();
            assert_eq!(first["sita"], [name(20), name(10)], "remote {remote}");
            // The four in the window, and the one its name cannot rule out;
            // the name of the one at 180 minutes rules it out unread.
            assert_eq!(rig.reads(), (5, 0), "remote {remote}");
            assert_eq!(rig.scan(), first);
            assert_eq!(rig.reads(), (5, 0), "remote {remote}: nothing read again");

            rig.remove(&name(10));
            assert_eq!(rig.scan()["sita"], [name(30), name(20)], "remote {remote}");
            assert_eq!(
                rig.reads(),
                (6, 0),
                "remote {remote}: the one at 30 minutes"
            );

            // Room for two, one volume left in the window.
            rig.remove(&name(20));
            rig.remove(&name(30));
            assert_eq!(rig.scan()["sita"], [name(40)], "remote {remote}");
            assert_eq!(
                rig.reads(),
                (7, 0),
                "remote {remote}: the one at 40 minutes"
            );
        }
    }

    /// A volume of radar `nod`, which need not fit the fixture's `NOD:test`.
    fn volume_of(nod: &str, time: DateTime<Utc>) -> Arc<PolarVolume> {
        let mut volume = synthetic_volume(25.0, 60.0);
        volume.time = time;
        volume.site.nod = Some(nod.to_string());
        Arc::new(volume)
    }

    /// #1619: a `NOD` longer than any radar's names no site, as one with a
    /// `-` in it does not.
    #[test]
    fn a_volume_with_an_unusable_nod_is_skipped() {
        let mut by_site = HashMap::new();
        let longest = "n".repeat(MAX_NOD_LEN);
        let too_long = "n".repeat(MAX_NOD_LEN + 1);
        for (i, nod) in ["fivih", "fi-vih", "", &longest, &too_long]
            .into_iter()
            .enumerate()
        {
            let volume = volume_of(nod, minute(0));
            insert_volume("nod-1619", &mut by_site, format!("{i}.h5"), volume);
        }
        let mut sites: Vec<String> = by_site.into_keys().collect();
        sites.sort();
        assert_eq!(sites, ["fivih".to_string(), longest]);
    }

    /// #1619: a source with more radars than `max_sites` keeps that many, the
    /// ones with the most volumes, and reads the rest once: they are
    /// remembered, and come back when a place is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_scan_keeps_max_sites_and_reads_the_others_once() {
        for remote in [false, true] {
            let mut rig = ScanRig::new(remote, 2, None);
            rig.rules.max_sites = 2;
            rig.write_stamped("aaaa", [0]);
            rig.write_stamped("bbbb", [0]);
            rig.write_stamped("sita", 0..3);
            rig.write_stamped("sitb", 0..2);
            let first = rig.scan();
            assert_eq!(
                first.keys().collect::<Vec<_>>(),
                ["sita", "sitb"],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (7, 0), "remote {remote}");
            assert_eq!(rig.scan(), first);
            assert_eq!(rig.reads(), (7, 0), "remote {remote}: nothing read again");

            rig.remove(&stamped("sitb", minute(0)));
            rig.remove(&stamped("sitb", minute(1)));
            assert_eq!(
                rig.scan().keys().collect::<Vec<_>>(),
                ["aaaa", "sita"],
                "remote {remote}"
            );
            assert_eq!(rig.reads(), (8, 0), "remote {remote}: only its volume");
        }
    }

    /// #1619: the cap counts registered collections. A site with a live view
    /// keeps its place while its volumes are gone, so changing `NOD`s cannot
    /// add collections one after another; the reload that drops the view
    /// frees it. A site already served never loses its place to a new one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_registered_site_keeps_its_place_until_its_view_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = |nod: &str, i: i64| dir.path().join(stamped(nod, minute(i)));
        let write = |nod: &str, i: i64| {
            std::fs::write(path(nod, i), volume_at(nod, minute(i))).unwrap();
        };
        let config = ds_core::config::OdimConfig {
            max_sites: 2,
            prewarm_sweeps: 0,
            ..empty_config()
        };
        write("sita", 0);
        write("sitb", 0);
        let engine = PolarVolumeEngine::new("pvol-cap-1619", dir.path().to_str(), &config).unwrap();
        let sites = || -> Vec<String> { engine.sites().into_iter().map(|(nod, _)| nod).collect() };
        assert_eq!(sites(), ["sita", "sitb"]);
        assert_eq!(engine.scan_metrics().sites_over_cap, 0);
        let mut views: Vec<_> = sites()
            .iter()
            .map(|nod| engine.site_view(nod, "site"))
            .collect();

        // More volumes, and a name sorting first: still no place.
        (0..3).for_each(|i| write("aaaa", i));
        engine.poll_once().await;
        assert_eq!(sites(), ["sita", "sitb"]);
        assert_eq!(engine.scan_metrics().sites_over_cap, 1);

        std::fs::remove_file(path("sitb", 0)).unwrap();
        engine.poll_once().await;
        assert_eq!(sites(), ["sita"], "its collection still counts");
        assert_eq!(engine.scan_metrics().sites_over_cap, 1);

        views.pop();
        engine.poll_once().await;
        assert_eq!(sites(), ["aaaa", "sita"]);
        let metrics = engine.scan_metrics();
        assert_eq!((metrics.sites, metrics.sites_over_cap), (2, 0));
    }

    /// #1619: a registered site whose volumes are gone is one to forget once
    /// it has been absent for the time configured, and none while it is there,
    /// nor without the setting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_absent_site_is_one_to_forget_only_when_configured() {
        for forget in [None, Some("P2D")] {
            let dir = tempfile::tempdir().unwrap();
            let path = |nod: &str, i: i64| dir.path().join(stamped(nod, minute(i)));
            let write = |nod: &str, i: i64| {
                std::fs::write(path(nod, i), volume_at(nod, minute(i))).unwrap();
            };
            let config = ds_core::config::OdimConfig {
                forget_sites_after: forget.map(str::to_string),
                prewarm_sweeps: 0,
                ..empty_config()
            };
            write("sita", 0);
            write("sitb", 0);
            let engine =
                PolarVolumeEngine::new("pvol-forget-1619", dir.path().to_str(), &config).unwrap();
            let day = Duration::from_secs(24 * 3600);
            let _held = (engine.hold_site("sita"), engine.hold_site("sitb"));

            std::fs::remove_file(path("sitb", 0)).unwrap();
            engine.poll_once().await;
            engine.lengthen_absences(day);
            assert!(engine.sites_to_forget().is_empty(), "too soon");
            engine.lengthen_absences(day);
            let due: Vec<String> = engine.sites_to_forget().into_iter().collect();
            assert_eq!(due, forget.map(|_| "sitb").as_slice(), "{forget:?}");

            write("sitb", 1);
            engine.poll_once().await;
            assert!(engine.sites_to_forget().is_empty(), "back");
        }
    }

    /// #1619: without views, a site the replaced catalog holds goes before a
    /// new one with more volumes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_served_site_goes_before_a_new_one() {
        let mut rig = ScanRig::new(false, 5, None);
        rig.rules.max_sites = 1;
        rig.write_stamped("sitb", [0]);
        let scan = |held: Option<&Catalog>| {
            let depth = ScanDepth::Full;
            let prewarm = Prewarm::default_quantity(0);
            scan_source(
                "rig",
                &rig.source,
                &rig.cache,
                &rig.rules,
                depth,
                &prewarm,
                held,
            )
            .unwrap()
        };
        let served = scan(None);
        rig.write_stamped("sita", 0..3);
        let polled = scan(Some(&served));
        assert_eq!(polled.by_site.keys().collect::<Vec<_>>(), ["sitb"]);
        assert_eq!(polled.sites_over_cap, 1);
    }

    /// #1619: with `nod_key_pattern`, a volume whose `NOD` is not the radar
    /// its key names is skipped, and read once; without it, today's behaviour.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_volume_under_another_radars_key_is_skipped() {
        for remote in [false, true] {
            let mut rig = ScanRig::new(remote, 2, None);
            rig.write_stamped("sita", [0]);
            rig.write(&stamped("sita", minute(1)), "sitb", minute(1));
            rig.write_stamped("sitb", [2]);
            assert_eq!(
                rig.scan()["sitb"],
                [stamped("sita", minute(1)), stamped("sitb", minute(2))],
                "remote {remote}: the NOD alone"
            );

            rig.cache = ParseCache::default();
            let pattern = crate::sites::NodKeyPattern::parse("*_{nod}_PVOL.h5").unwrap();
            rig.rules.nod_key = Some(pattern);
            let checked = rig.scan();
            assert_eq!(checked["sita"], [stamped("sita", minute(0))]);
            assert_eq!(checked["sitb"], [stamped("sitb", minute(2))]);
            assert_eq!(rig.reads(), (3, 0), "remote {remote}");
            assert_eq!(rig.scan(), checked);
            assert_eq!(rig.reads(), (3, 0), "remote {remote}: nothing read again");
        }
    }

    /// #1619: the settings a source cannot run with fail its load.
    #[test]
    fn unusable_site_settings_fail_the_load() {
        let dir = tempfile::tempdir().unwrap();
        let load = |config| PolarVolumeEngine::new("rules-1619", dir.path().to_str(), &config);
        let none = ds_core::config::OdimConfig {
            max_sites: 0,
            ..empty_config()
        };
        assert!(matches!(load(none), Err(EngineError::ZeroMaxSites)));
        let pattern = |pattern: &str| ds_core::config::OdimConfig {
            nod_key_pattern: Some(pattern.to_string()),
            ..empty_config()
        };
        let error = load(pattern("*/{NOD}")).err().unwrap();
        assert!(error.to_string().contains("exactly once"), "{error}");
        assert!(load(pattern("{nod}/*")).is_ok());
        let forget = |after: &str| ds_core::config::OdimConfig {
            forget_sites_after: Some(after.to_string()),
            ..empty_config()
        };
        let error = load(forget("PT1H")).err().unwrap();
        assert!(error.to_string().contains("at least a day"), "{error}");
        assert!(load(forget("P7D")).is_ok());
    }

    /// #1619: a site whose volumes lie below a prefix that failed to list is
    /// still served (#1613), so it keeps its place from a new site.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_list_frees_no_place() {
        let now = Utc::now();
        let day = |back: i64| now - chrono::Duration::days(back);
        let prefix = |back: i64| day(back).format("%Y%m%d").to_string();
        let mut rig = CountedRig::new("%Y%m%d/", Some("-P2D"), 5);
        rig.rules.max_sites = 1;
        rig.put_for("sitb", &format!("{}/b.h5", prefix(1)), day(1))
            .await;
        let poll = |held: Option<&Catalog>| {
            let depth = ScanDepth::Full;
            let prewarm = Prewarm::default_quantity(0);
            scan_source(
                "rig",
                &rig.source,
                &rig.cache,
                &rig.rules,
                depth,
                &prewarm,
                held,
            )
            .unwrap()
        };
        let served = poll(None);
        rig.put_for(
            "sita",
            &format!("{}/a.h5", prefix(0)),
            now - chrono::Duration::seconds(1),
        )
        .await;
        rig.counted.failing_lists.lock().unwrap().insert(prefix(1));
        let polled = poll(Some(&served));
        assert_eq!(polled.by_site.keys().collect::<Vec<_>>(), ["sitb"]);
        assert_eq!(polled.sites_over_cap, 1);
    }
    /// #1619: a scan that could not list a prefix says nothing of a site's
    /// absence, whose volumes may lie below it; the next clean one does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_list_starts_no_absence() {
        let now = Utc::now();
        let yesterday = (now - chrono::Duration::days(1)).format("%Y%m%d");
        let mut rig = CountedRig::new("%Y%m%d/", Some("-P2D"), 5);
        rig.rules.forget_after = Some(Duration::from_secs(24 * 3600));
        rig.put_for("sita", &format!("{}/a.h5", now.format("%Y%m%d")), now)
            .await;
        let _held = rig.cache.sites.hold("sitb");
        let absent = || {
            let depth = ScanDepth::Full;
            let prewarm = Prewarm::default_quantity(0);
            let (source, cache) = (&rig.source, &rig.cache);
            scan_source("rig", source, cache, &rig.rules, depth, &prewarm, None).unwrap();
            cache.sites.absent_for(Duration::ZERO)
        };
        let failing = &rig.counted.failing_lists;
        failing.lock().unwrap().insert(yesterday.to_string());
        assert!(absent().is_empty());
        failing.lock().unwrap().clear();
        assert_eq!(absent(), HashSet::from(["sitb".to_string()]));
    }
}
