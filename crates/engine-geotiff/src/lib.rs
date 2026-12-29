mod area;
#[cfg(test)]
mod area_tests;
#[cfg(test)]
mod band_tests;
mod cache;
mod catalog;
pub mod decode_budget;
mod decoded_cache;
#[cfg(test)]
mod footprint_tests;
#[cfg(test)]
mod frame_read_tests;
mod frames;
mod gone;
#[cfg(test)]
mod gone_object_tests;
mod listings;
mod local_file;
#[cfg(all(test, unix))]
mod local_removal_tests;
mod map_read;
#[cfg(test)]
mod map_read_tests;
mod parse;
#[cfg(test)]
mod poll_backoff_tests;
mod prewarm;
#[cfg(test)]
mod prewarm_tests;
mod range_batch;
mod reader;
#[cfg(test)]
mod remote_header_tests;
#[cfg(test)]
mod stac_preload_tests;
#[cfg(test)]
mod tile_fetch_failure_tests;

/// Snapshot of the process-global decoded-chunk cache (#463) for `/metrics`:
/// `(hits, misses, bytes, capacity_bytes)`.
pub use decoded_cache::metrics as decoded_chunk_cache_metrics;
/// Resize the decoded-chunk cache in place (#1311).
pub use decoded_cache::resize as resize_decoded_chunk_cache;
pub mod stac;

/// Re-exports for fuzz testing. Not part of the public API.
#[cfg(feature = "fuzz")]
#[doc(hidden)]
pub mod fuzz_exports {
    pub use crate::reader::{DataSource, TiffMetadata};
    pub use ds_core::geo::{Crs, Ellipsoid, GeoTransform, SweepAxis};
}

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_cache::plan::{CacheDemand, DemandSlot, Scope};
use ds_core::native_grid::NativeGrid;
use ds_poll::Shutdown;
use ds_storage::discovery::{
    expand_prefix_for_range, expand_prefix_pattern, validate_prefix_pattern, FilenameMatcher,
    PendingFile, ScanSpec, TimeWindow,
};
use futures::StreamExt;
use std::sync::Arc;

use ds_core::config::GeoTiffConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::geo::crs84_lon;
use ds_core::model::*;
use ds_core::redact::SourceUrl;

use crate::catalog::{scan_directory, scan_remote, Catalog};

/// Tracks STAC entries currently being loaded, deduplicating concurrent
/// loads: the first caller claims the path and loads, later callers park on
/// the condvar until the loader finishes (success, error, or panic) instead
/// of sleep-polling with a render permit held (#213).
struct InFlightLoads {
    paths: Mutex<std::collections::HashSet<PathBuf>>,
    completed: Condvar,
}

/// Upper bound on how long a loser of the load race waits for the in-flight
/// loader. Waiters wake immediately when the loader finishes, so this only
/// bounds a stuck loader — it can be generous (a STAC asset fetch downloads
/// the whole file, which can legitimately take seconds).
const CONCURRENT_LOAD_WAIT: Duration = Duration::from_secs(10);

impl InFlightLoads {
    fn new() -> Self {
        Self {
            paths: Mutex::new(std::collections::HashSet::new()),
            completed: Condvar::new(),
        }
    }

    /// Park until no other thread is loading `path`, then atomically either
    /// observe the work done or claim the path. Returns `Ok(None)` if
    /// `is_done` reports the work complete (nothing left to do);
    /// `Ok(Some(guard))` if the caller is now the loader — dropping the guard
    /// (on success, error, or panic) releases the claim and wakes waiters, so
    /// the pairing is compiler-enforced. If the in-flight loader exceeds
    /// `CONCURRENT_LOAD_WAIT` the caller claims the path anyway rather than
    /// failing the request.
    ///
    /// `until` is the request's deadline when one is in scope (#18). The wait
    /// ends there with `DeadlineExceeded` and no claim, so the loader's load
    /// runs on and installs for the requests after it. Nor does a caller
    /// claim a load it would start past `until`. Without a deadline the wait
    /// is as above.
    ///
    /// `is_done` is invoked while `self.paths` is held; it must not acquire
    /// that lock (directly or transitively) or the thread deadlocks itself.
    fn wait_then_claim(
        &self,
        path: &Path,
        is_done: impl Fn() -> bool,
        until: Option<std::time::Instant>,
    ) -> Result<Option<InFlightGuard<'_>>, DataServerError> {
        let mut in_flight = self.paths.lock().unwrap_or_else(|e| e.into_inner());
        let stuck = std::time::Instant::now() + CONCURRENT_LOAD_WAIT;
        let expired = |now| until.is_some_and(|until| now >= until);
        while in_flight.contains(path) {
            let now = std::time::Instant::now();
            if expired(now) {
                // Leave the load to its loader: never claim it from under
                // the requests waiting on it.
                return if is_done() {
                    Ok(None)
                } else {
                    Err(DataServerError::DeadlineExceeded)
                };
            }
            if now >= stuck {
                // Stuck loader: deliberately claim anyway rather than fail
                // the request. The insert below is a no-op and whichever
                // load finishes first clears the path — same liveness
                // behavior as the old polling code. Note dedup is best-effort
                // past this point: the early clear lets later callers claim
                // too, so a stuck loader can fan out to several parallel
                // fetches of the same asset, not just one duplicate.
                break;
            }
            let end = until.map_or(stuck, |until| until.min(stuck));
            let (guard, _) = self
                .completed
                .wait_timeout(in_flight, end.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            in_flight = guard;
        }
        if is_done() {
            return Ok(None);
        }
        if expired(std::time::Instant::now()) {
            return Err(DataServerError::DeadlineExceeded);
        }
        in_flight.insert(path.to_path_buf());
        drop(in_flight);
        Ok(Some(InFlightGuard::new(self, path.to_path_buf())))
    }

    /// Non-blocking claim for the async poll-cycle preload (#90): never
    /// parks. `None` if another loader holds `path` (it will finish the
    /// work) or `is_done` reports it complete; `Some(guard)` otherwise, and
    /// requests for the path then wait on the preload instead of fetching
    /// the same asset twice. Same lock rule for `is_done` as
    /// [`wait_then_claim`](Self::wait_then_claim).
    fn try_claim(&self, path: &Path, is_done: impl Fn() -> bool) -> Option<InFlightGuard<'_>> {
        let mut in_flight = self.paths.lock().unwrap_or_else(|e| e.into_inner());
        if in_flight.contains(path) || is_done() {
            return None;
        }
        in_flight.insert(path.to_path_buf());
        drop(in_flight);
        Some(InFlightGuard::new(self, path.to_path_buf()))
    }
}

/// RAII guard that removes a path from the `loading_in_flight` set on drop
/// and wakes waiting threads. Prevents paths from getting stuck (and waiters
/// from sleeping out their full timeout) if a thread panics during metadata
/// loading.
struct InFlightGuard<'a> {
    loads: &'a InFlightLoads,
    path: PathBuf,
}

impl<'a> InFlightGuard<'a> {
    fn new(loads: &'a InFlightLoads, path: PathBuf) -> Self {
        Self { loads, path }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.loads.paths.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.path);
        drop(guard);
        self.loads.completed.notify_all();
    }
}

/// Whether the data source is local or remote.
#[derive(Debug)]
enum StoreMode {
    Local {
        directory: PathBuf,
        pending: Mutex<BTreeMap<PathBuf, PendingFile>>,
    },
    /// Fixed prefix (from data_path URL).
    Remote {
        store: ds_storage::DataStore,
        prefix: ds_storage::object_store::path::Path,
    },
    /// Dynamic prefix with strftime date templates (from endpoint+bucket+prefix_pattern).
    /// Prefix is expanded on each poll cycle so it stays current across date boundaries.
    RemoteDynamic {
        store: ds_storage::DataStore,
        prefix_pattern: String,
        scan_days: u32,
        time_window: Option<TimeWindow>,
    },
    /// STAC API catalog: items discovered on-demand via STAC, assets fetched as remote COGs.
    RemoteStac { client: Box<stac::StacClient> },
}

pub struct GeoTiffEngine {
    collection_id: String,
    catalog: ArcSwap<Catalog>,
    /// `RasterInfo` snapshot, rebuilt once per catalog swap (`refresh_raster_info`)
    /// so the per-request `raster_info()` is an O(1) `ArcSwap` read + cheap clone
    /// instead of re-deriving CRS/grid/timestamps — and, for STAC, never a
    /// metadata fetch — on every Maps/Tiles call (#211). The expensive
    /// derivation runs at startup and on the background poll runtime.
    raster_info: ArcSwap<ds_core::map_engine::RasterInfo>,
    /// Compressed tiles of remote sources. A local source reads none, so
    /// its cache holds nothing (capacity 0). Requests take it through
    /// [`Self::request_tile_cache`], which notes the read.
    tile_cache: Arc<cache::SourceTileCache>,
    /// When a request last read tiles, which decides how much a poll
    /// pre-warms (#1318). Starts at construction, as if read then.
    last_read: prewarm::LastRead,
    /// Whether the last pre-warm was the unread collection's newest frame
    /// only, so a change of scope is logged once (#1318).
    prewarm_newest_only: AtomicBool,
    store_mode: StoreMode,
    /// Matches data filenames and reads their timestamps. `None` for a STAC
    /// source, whose timestamps come from item properties.
    filename_matcher: Option<FilenameMatcher>,
    parameter: String,
    unit: String,
    /// The one parameter's description, built at load: collection
    /// metadata reads it per request (#1500).
    descriptions: Arc<ParameterDescriptions>,
    poll_interval: Duration,
    exclude_patterns: Vec<String>,
    max_files: Option<usize>,
    band_index: usize,
    data_path_display: String,
    /// Config overrides for metadata values (applied after file parsing).
    override_nodata: Option<f64>,
    override_scale: Option<f64>,
    override_offset: Option<f64>,
    /// `[geotiff] undetect`: the raw "no echo" value EDR answers null for
    /// (#1437). Maps never read it.
    undetect: Option<f64>,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481).
    shutdown: Shutdown,
    /// Consecutive failed polls: a scan that failed, or that found no file
    /// where the catalog held some because a LIST or a metadata read failed
    /// ([`PollScan::faulted`]). Each backs the next poll off
    /// ([`poll_delay`]). A poll that stores a catalog, or lists no file
    /// without a failure, ends the run.
    consecutive_poll_failures: AtomicU32,
    /// Polls that listed no file where the catalog held some, since a poll
    /// last stored a catalog. Each keeps the catalog and the interval: a
    /// source that publishes late is caught up with on the next poll
    /// (#1584). The run is logged as often as a backed-off one
    /// ([`empty_poll_line`]).
    consecutive_empty_polls: AtomicU32,
    /// Tracks STAC entries currently being loaded to prevent concurrent loads.
    loading_in_flight: InFlightLoads,
    /// The on-demand STAC listings of the EDR queries' windows: running,
    /// stopped by a deadline, or cut by a cap (#1418).
    listings: listings::WindowListings,
    /// Circuit breaker: consecutive STAC API failures.
    stac_consecutive_failures: AtomicU32,
    /// Circuit breaker: last STAC API attempt time.
    stac_last_attempt: Mutex<Option<std::time::Instant>>,
    /// When the engine loaded or a poll last swapped in a catalog that
    /// found files ([`Self::poll_age`]). Not the data's age: a poll that finds
    /// the same files again stamps it too (#1007).
    catalog_updated_at: Mutex<Option<DateTime<Utc>>>,
    /// Remote objects a tile read found gone after the scan, and the
    /// `content_version` that moves when one's timestep comes back (#1074).
    gone: gone::GoneObjects,
    /// How many catalog swaps found a catalogued timestep holding another
    /// object (#1055), the other half of `content_version`.
    republished: AtomicU64,
    /// Rate limit for the WARN about forbidden tile ranges (#1074).
    forbidden_warnings: gone::ForbiddenWarnings,
    /// What the collection needs of its tile cache (#1309), published with
    /// each `RasterInfo` snapshot.
    demand: DemandSlot,
    /// Serializes computing the demand and publishing it, so a poll and a
    /// render path refreshing at once cannot leave a stale catalog's demand
    /// published last.
    demand_lock: Mutex<()>,
    /// The least elastic memory leaves its tile cache (#1314), published
    /// with the demand: the newest frame's pre-warmed tiles.
    keep: DemandSlot,
}

/// How a remote collection's tile cache demand is computed (#1309).
const REMOTE_TILE_DEMAND_RULE: &str = "frames in the window × mean encoded frame bytes";
/// How a remote collection's tile cache keep floor is computed (#1314).
const TILE_KEEP_RULE: &str = "the newest frame's pre-warmed tiles, at most 32 MiB; after a day \
                              without a lookup, its coarsest level";
/// A local collection's: its tile cache holds nothing.
const LOCAL_TILE_DEMAND_RULE: &str = "none: a local collection reads its files through the page \
                                      cache";

/// Most newly discovered STAC items whose metadata one poll cycle preloads
/// (#90), newest first. A cold start or a poll after an outage can discover a
/// backlog; items past the cap keep the lazy request-path load.
const STAC_PRELOAD_MAX_ITEMS: usize = 24;
/// Asset metadata fetches in flight during a poll-cycle preload (#90). I/O
/// bound: enough to overlap round trips without fanning out a backlog.
const STAC_PRELOAD_CONCURRENCY: usize = 4;
/// Wall-clock cap on one poll cycle's preload (#90): a stalling asset host
/// delays the next catalog poll by at most this. Unfinished items are left to
/// the request path.
const STAC_PRELOAD_BUDGET: Duration = Duration::from_secs(60);
/// Most STAC items without loaded metadata one EDR query may load (#889).
/// A closed one-day window of five-minute frames holds 289 items; this
/// leaves headroom for that. Each costs the asset host a header read (a
/// HEAD when the item has no `file:size`, a 512 KB range read, a full
/// download for a non-COG), `STAC_PRELOAD_CONCURRENCY` at a time: at most
/// 100 rounds, which fit the 30 s EDR deadline on a responsive host.
/// Counted from the STAC response before its items are installed and before
/// any load; more is a 400 naming both counts. An on-demand listing stops
/// paging once its window holds more (#1075).
const STAC_REQUEST_MAX_COLD_ITEMS: usize = 400;

/// One STAC stub to load: its timestamp, its single-flight path, its asset
/// URL, its size from the STAC item (0 when unknown) and the stub's
/// `ObjectHealth`, where a load that finds the asset gone records it (#1119).
type StacLoadTarget = (DateTime<Utc>, PathBuf, SourceUrl, u64, reader::ObjectHealth);

/// The load target of a catalog entry that is still a STAC stub.
fn stac_load_target(
    (timestamp, entry): (&DateTime<Utc>, &catalog::FileEntry),
) -> Option<StacLoadTarget> {
    let stub = entry.stac_stub_info()?;
    Some((
        *timestamp,
        entry.path.clone(),
        stub.asset_url.clone(),
        entry.file_size,
        entry.health()?.clone(),
    ))
}

/// What a STAC metadata load read ([`GeoTiffEngine::fetch_stac_entry_metadata`]).
enum AssetRead {
    /// The asset's metadata and the source its tiles are read from.
    Loaded(Box<(reader::TiffMetadata, reader::DataSource)>),
    /// A refusal that shows the asset gone (#1119): a 404, a 416, or an
    /// object shorter than the header range the listing's size asked for.
    Gone(ds_storage::RangeRefusal),
}

/// What [`GeoTiffEngine::claim_and_load_stac_entry`] did with one STAC stub.
#[derive(Debug, PartialEq, Eq)]
enum StacLoad {
    /// This call fetched and installed the metadata.
    Loaded,
    /// This call found the asset gone: the item has left the catalog (#1119).
    Gone,
    /// Nothing to do: the metadata was in already, or the entry is gone.
    AlreadyLoaded,
    /// Another loader held the item's claim and had not finished it.
    HeldElsewhere,
}

/// The STAC stubs, entries without loaded metadata, a query over `datetime`
/// would load: those in the window, or every one for a query without one.
fn cold_stac_items(
    catalog: &Catalog,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<StacLoadTarget> {
    filter_by_datetime(&catalog.entries, datetime)
        .into_iter()
        .rev()
        .filter_map(stac_load_target)
        .collect()
}

/// Enforce [`STAC_REQUEST_MAX_COLD_ITEMS`] for a query that would load the
/// metadata of `cold` STAC items (#889). `windowed`: the query has a
/// `datetime`; one without counts every stub in the catalog, so the remedy
/// it is told is to add one.
fn check_cold_stac_budget(cold: usize, windowed: bool) -> Result<(), DataServerError> {
    if cold > STAC_REQUEST_MAX_COLD_ITEMS {
        return Err(cold_stac_budget_exceeded(&cold.to_string(), windowed));
    }
    Ok(())
}

/// The 400 of [`check_cold_stac_budget`] for `count` cold items: the exact
/// count, or "at least N" when the STAC listing stopped paging past the cap
/// and the rest of the window was never counted (#1075).
fn cold_stac_budget_exceeded(count: &str, windowed: bool) -> DataServerError {
    let remedy = stac_window_remedy(windowed);
    DataServerError::QueryTooLarge(format!(
        "Query would load the metadata of {count} STAC items not read yet; one request may \
         load at most {STAC_REQUEST_MAX_COLD_ITEMS} — {remedy}"
    ))
}

/// The 400 of a query whose STAC listing a page or time cap cut (#1400).
fn stac_listing_cut(windowed: bool) -> DataServerError {
    let remedy = stac_window_remedy(windowed);
    DataServerError::QueryTooLarge(format!(
        "The STAC listing of this query's window did not finish within the server's page and \
         time limits — {remedy}"
    ))
}

/// What a client does about a query over too much of a STAC catalog.
/// `windowed`: the query has a `datetime`.
fn stac_window_remedy(windowed: bool) -> &'static str {
    if windowed {
        "narrow the datetime window"
    } else {
        "add a datetime window"
    }
}

/// What an area query checks on its window's grid before the window's cold
/// STAC items load (#1075), given the grid's metadata and the window's entry
/// count.
type WindowCheck<'a> = &'a dyn Fn(&reader::TiffMetadata, usize) -> Result<(), DataServerError>;

/// The metadata of the loaded catalog entry nearest `timestamp`: the latest
/// before it, else the earliest after it. An estimate of a stub's grid,
/// never its grid: entries can differ.
fn nearest_loaded_metadata(
    catalog: &Catalog,
    timestamp: DateTime<Utc>,
) -> Option<&reader::TiffMetadata> {
    catalog
        .entries
        .range(..timestamp)
        .rev()
        .chain(catalog.entries.range(timestamp..))
        .find_map(|(_, entry)| entry.metadata())
        .map(Arc::as_ref)
}

/// Most newly discovered remote frames one poll cycle pre-warms (#1004),
/// newest first: the frames a client animates first. A cold start or a poll
/// after an outage can discover a backlog; older frames load on first view.
/// A collection not read recently warms only its newest frame (#1318).
const PREWARM_MAX_FRAMES: usize = 4;
/// Wall-clock cap on one poll cycle's pre-warm (#1004): a stalling store
/// delays the next catalog poll by at most this. Unfinished reads are left
/// to the request path.
const PREWARM_BUDGET: Duration = Duration::from_secs(60);

/// The most a run of failed polls stretches the poll interval: each failure
/// doubles the wait, 2×, 4×, 8×, then this.
const MAX_POLL_BACKOFF: u32 = 16;

/// From this line of a run of failed or empty polls on, a poll logs an
/// ERROR rather than a WARN.
const POLL_LINES_BEFORE_ERROR: u32 = 10;

/// The wait before the next poll after `failures` consecutive failed polls:
/// `interval`, doubled per failure up to [`MAX_POLL_BACKOFF`] times. A poll
/// that lists no file is no failure (#1584).
fn poll_delay(interval: Duration, failures: u32) -> Duration {
    interval * (1 << failures.min(MAX_POLL_BACKOFF.ilog2()))
}

/// The line of a run of empty polls that its `n`th poll logs, if any
/// (#1584). Empty polls keep the interval, so the run logs on the polls a
/// backed-off run makes, as often as before: the 1st, 3rd, 7th and 15th,
/// then every [`MAX_POLL_BACKOFF`]th. The 10th line is the 111th poll, as
/// the 10th backed-off poll came 110 intervals after the first.
fn empty_poll_line(n: u32) -> Option<u32> {
    if n == 0 {
        return None;
    }
    let next = n.checked_add(1)?;
    if next <= MAX_POLL_BACKOFF {
        return next.is_power_of_two().then(|| next.ilog2());
    }
    (next % MAX_POLL_BACKOFF == 0)
        .then(|| MAX_POLL_BACKOFF.ilog2() + (next - MAX_POLL_BACKOFF) / MAX_POLL_BACKOFF)
}

/// A poll's scan: the catalog it built, and whether a LIST or a metadata
/// read failed on the way.
struct PollScan {
    catalog: Catalog,
    /// A prefix LIST failed, or the listing kept a file the catalog leaves
    /// out because its metadata read failed, ran out of time or did not
    /// parse ([`catalog::RemoteCatalogScan`]). A scan that then catalogued
    /// nothing where the catalog held files failed, rather than found the
    /// source empty (#1584). So does a file without the configured band. A
    /// local directory's scan fails when the directory cannot be read and is
    /// faulted by such a file only; a STAC poll, which only adds to the
    /// catalog, never is.
    faulted: bool,
    /// Why the scan left files out for want of the configured band (#34),
    /// naming the newest.
    without_band: Option<String>,
}

/// Circuit breaker threshold: number of consecutive failures before opening.
///
/// The breaker guards the request paths' on-demand STAC listings, the only
/// listings it counts: an EDR window the catalog has no entry in, and a
/// render over an empty catalog. Open, it fails a request that needs such
/// a listing at once. A request the catalog answers never asks it, so
/// loaded frames and stubs are still served.
///
/// A failure is the STAC API's: a 5xx or transport error through the
/// retries, a 408 or 429, a render's cut listing, or a query's listing that
/// its deadline stopped with no page answered in `STAC_STALLED_PAGE` or
/// longer (#1418). A page the host refused with another 4xx
/// ([`stac::StacListing::Refused`]) counts nothing: a client shapes the
/// window, so a refusal says nothing of the host's health. Nor does a
/// listing the deadline kept from starting (#18).
const STAC_CIRCUIT_BREAKER_THRESHOLD: u32 = 3;
/// How long the circuit breaker stays open before allowing a retry.
const STAC_CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(300); // 5 minutes

impl GeoTiffEngine {
    /// Check whether the STAC circuit breaker allows a request.
    /// Returns Ok(()) if the request should proceed, Err if the circuit is open.
    fn check_stac_circuit_breaker(&self) -> Result<(), DataServerError> {
        let failures = self.stac_consecutive_failures.load(Ordering::Relaxed);
        if failures >= STAC_CIRCUIT_BREAKER_THRESHOLD {
            let last_attempt = self
                .stac_last_attempt
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(last) = *last_attempt {
                if last.elapsed() < STAC_CIRCUIT_BREAKER_COOLDOWN {
                    return Err(DataServerError::Engine(format!(
                        "STAC API temporarily unavailable, circuit breaker open \
                         ({} consecutive failures, retry in {}s)",
                        failures,
                        (STAC_CIRCUIT_BREAKER_COOLDOWN - last.elapsed()).as_secs()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Record a successful STAC API call — resets the circuit breaker.
    fn record_stac_success(&self) {
        let prev = self.stac_consecutive_failures.swap(0, Ordering::Relaxed);
        if prev >= STAC_CIRCUIT_BREAKER_THRESHOLD {
            tracing::warn!(
                "[{}] STAC circuit breaker closed (recovered after {} failures)",
                self.collection_id,
                prev
            );
        }
        *self
            .stac_last_attempt
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    }

    /// Record a failed STAC API call — increments the circuit breaker counter.
    fn record_stac_failure(&self) {
        let prev = self
            .stac_consecutive_failures
            .fetch_add(1, Ordering::Relaxed);
        *self
            .stac_last_attempt
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        if prev + 1 == STAC_CIRCUIT_BREAKER_THRESHOLD {
            tracing::warn!(
                "[{}] STAC circuit breaker open after {} consecutive failures — \
                 pausing STAC requests for {}s",
                self.collection_id,
                prev + 1,
                STAC_CIRCUIT_BREAKER_COOLDOWN.as_secs()
            );
        }
    }

    /// Record a failed on-demand STAC listing for the circuit breaker,
    /// unless the request's deadline kept it from starting (#18): that says
    /// nothing of the STAC API.
    fn record_stac_listing_error(&self, e: &DataServerError) {
        if !matches!(e, DataServerError::DeadlineExceeded) {
            self.record_stac_failure();
        }
    }

    /// Apply the configured `max_files` eviction to a STAC catalog update.
    fn trim_stac_catalog(&self, catalog: &mut Catalog) {
        if let Some(max) = self.max_files {
            catalog.trim_to_latest(max);
        }
    }

    /// Store a STAC catalog update, applying max_files eviction if configured.
    /// The listing it merged may still name an item whose asset a tile read
    /// found gone: [`gone::GoneObjects::screen`] keeps that item out (#1074).
    fn store_stac_catalog(&self, mut catalog: Catalog) {
        self.screen_gone(&mut catalog, false);
        self.trim_stac_catalog(&mut catalog);
        self.catalog.store(Arc::new(catalog));
        self.refresh_raster_info();
    }

    /// Screen a catalog through the gone objects before it is stored (#1074),
    /// logging what that did. `complete`: see [`gone::GoneObjects::screen`].
    /// The removals are a debug line: a listing that still names a gone
    /// object meets it at every poll, and its WARN was logged when a read
    /// found it gone.
    fn screen_gone(&self, catalog: &mut Catalog, complete: bool) {
        let screened = self.gone.screen(catalog, complete);
        if screened.removed > 0 {
            tracing::debug!(
                "[{}] {} catalog entr{} left out: a tile read found the object gone",
                self.collection_id,
                screened.removed,
                if screened.removed == 1 { "y" } else { "ies" }
            );
        }
        if screened.version_moved {
            tracing::info!(
                "[{}] A timestep dropped as gone holds a new object: renders cached before \
                 are no longer served",
                self.collection_id
            );
        }
    }

    /// Move `content_version` after a catalog swap that found catalogued
    /// timesteps holding another object (#1055), newest first: a new object
    /// under another key won the timestamp, or the object was overwritten in
    /// place. Renders cached under those timesteps show the object replaced.
    /// After the store, never before it: a request that read the new version
    /// must render from the new catalog, or it would cache the old object's
    /// pixels under that version.
    fn note_republished(&self, republished: &[DateTime<Utc>]) {
        let Some(latest) = republished.first() else {
            return;
        };
        self.republished.fetch_add(1, Ordering::SeqCst);
        tracing::info!(
            "[{}] {} catalogued timestep(s) hold a new object (latest {}): renders cached \
             before are no longer served",
            self.collection_id,
            republished.len(),
            latest.to_rfc3339()
        );
    }

    /// Act on what a read of the entry at `timestamp` learned about its
    /// remote object (#1074). A gone object's timestep has already left every
    /// accessor ([`catalog::FileEntry::is_gone`]): refresh the `RasterInfo`
    /// snapshot without it and say so, once. A forbidden range failed its
    /// read with a 503 and keeps the timestep, since a 401/403 is the
    /// server's credentials rather than the object; it is a WARN at most
    /// once a minute per collection. Runs however the read ended.
    fn note_object_health(&self, timestamp: &DateTime<Utc>, entry: &catalog::FileEntry) {
        let Some(health) = entry.source().and_then(|source| source.health()) else {
            return;
        };
        if let Some(refusal) = health.take_gone() {
            tracing::warn!(
                "[{}] Tile read of {}: {refusal}. Timestep {} leaves the catalog.",
                self.collection_id,
                entry.shown_path(),
                timestamp.to_rfc3339()
            );
            self.refresh_raster_info();
        }
        let forbidden = health.take_forbidden();
        if forbidden > 0 {
            if let Some(count) = self.forbidden_warnings.note(forbidden) {
                tracing::warn!(
                    "[{}] {count} tile range read(s) forbidden (401/403) since the last \
                     warning, answered 503; latest {}. Check the storage credentials.",
                    self.collection_id,
                    entry.shown_path()
                );
            }
        }
    }

    /// [`Self::note_object_health`] for every entry of an EDR query's window,
    /// once its frame reads ended, however they did (#1495): they run as
    /// tasks of their own, and after an error the reads still running end
    /// unseen. An entry no read of this query reached has nothing to note,
    /// unless another request's read just learned something of its object,
    /// which is then noted here instead, once.
    fn note_frames_health(&self, entries: &[(&DateTime<Utc>, &catalog::FileEntry)]) {
        for (timestamp, entry) in entries {
            self.note_object_health(timestamp, entry);
        }
    }

    /// Rebuild the cached [`RasterInfo`] from the current catalog and publish it.
    /// Call after every catalog swap (#211). [`build_raster_info`](Self::build_raster_info)
    /// only *reads* already-loaded metadata (no I/O), so this is cheap and safe
    /// from any context — including the request path (`store_stac_catalog`,
    /// `do_load_metadata`), where it must never trigger `DataStore`/`block_in_place`.
    fn refresh_raster_info(&self) {
        self.raster_info.store(Arc::new(self.build_raster_info()));
        // Here too on a render path that found an object gone or loaded a
        // STAC item: only a change is published, so a request pays no plan
        // check. Under the lock, from the catalog current then.
        let _publishing = self.demand_lock.lock().unwrap_or_else(|e| e.into_inner());
        let catalog = self.catalog.load();
        let demand = self.tile_cache_demand_of(&catalog);
        if self.demand.get() != demand {
            match demand {
                Some(demand) => {
                    if let Some(short) = self.demand.publish(demand) {
                        tracing::warn!("{short}");
                    }
                }
                None => self.demand.clear(),
            }
        }
        let keep = self.tile_cache_keep_of(&catalog);
        if self.keep.get() != keep {
            match keep {
                Some(keep) => {
                    self.keep.publish(keep);
                }
                None => self.keep.clear(),
            }
        }
    }

    /// What elastic memory leaves `catalog`'s tile cache (#1314): what the
    /// pre-warm holds of the newest frame, weighed as the cache weighs its
    /// tiles, at most [`prewarm::KEEP_MAX_BYTES`]; after a day without a
    /// lookup, its coarsest level. `None` for a local collection, while the
    /// newest frame's header is not loaded, and with the pre-warm off.
    fn tile_cache_keep_of(&self, catalog: &Catalog) -> Option<CacheDemand> {
        if self.reads_local_files() {
            return None;
        }
        // From the size its settings give the cache, never the capacity
        // elastic memory left it (#1475 review): the newest frame a keep
        // describes stays protected while tier 2 has shrunk the cache.
        let cap = prewarm::frame_cap(self.tile_cache.configured(), 0);
        let entry = catalog
            .select_timestamp(None)
            .and_then(|time| catalog.entries.get(&time))?;
        let (frame, coarsest) =
            prewarm::frame_keep(entry.metadata()?, entry.source()?, self.band_index, cap)?;
        let keep = frame.min(prewarm::KEEP_MAX_BYTES);
        (keep > 0).then(|| {
            CacheDemand::keep(keep, TILE_KEEP_RULE)
                .when_quiet(coarsest)
                .input("frame_tile_bytes", frame)
                .input("coarsest_level_bytes", coarsest)
        })
    }

    /// What the collection last published as its tile cache's keep floor
    /// (#1314).
    pub fn tile_cache_keep(&self) -> Option<CacheDemand> {
        self.keep.get()
    }

    /// What `catalog` needs of the tile cache (#1309): nothing for a local
    /// collection, whose cache is built empty; for a remote one every frame
    /// in the window at the mean encoded size of those whose size the
    /// listing gave, which counts every overview level, as the cache would
    /// hold a frame read whole. `None` while no frame's size is known (STAC
    /// items without `file:size`, or no frame yet): unknown, not 0.
    fn tile_cache_demand_of(&self, catalog: &Catalog) -> Option<CacheDemand> {
        const SETTING: &str = "[geotiff] tile_cache_mb";
        if self.reads_local_files() {
            return Some(CacheDemand::demand(0, LOCAL_TILE_DEMAND_RULE, SETTING));
        }
        let (mut frames, mut sized, mut bytes) = (0u64, 0u64, 0u64);
        for (_, entry) in catalog.live() {
            frames += 1;
            if entry.file_size > 0 {
                sized += 1;
                bytes += entry.file_size;
            }
        }
        let mean = bytes.checked_div(sized)?;
        Some(
            CacheDemand::demand(frames * mean, REMOTE_TILE_DEMAND_RULE, SETTING)
                .input("frames", frames)
                .input("frame_bytes", mean),
        )
    }

    /// What the collection last published as its tile cache's demand
    /// (#1309).
    pub fn tile_cache_demand(&self) -> Option<CacheDemand> {
        self.demand.get()
    }

    /// Derive [`RasterInfo`] from the current catalog — a pure read of what's
    /// already in memory, with **no** metadata fetch. `times` come from the
    /// entry keys (fixed at scan); `native_crs`, `grid_size` and `native_grid`
    /// from the first live loaded entry. Local entries are `Loaded` at scan
    /// (CRS correct from construction). STAC entries are stubs until the poll
    /// preloads them (#90) or a request loads one; a poll that leaves no item
    /// loaded loads one more ([`preload_stac_grid`](Self::preload_stac_grid)),
    /// so the first poll that discovers items gives the snapshot its grid
    /// (#322). A catalog without a loaded entry keeps the grid the last
    /// snapshot had: a `max_files` trim to new stubs, or every loaded entry
    /// gone, must not send GetCapabilities and `/collections` back to the
    /// `CRS:84` placeholder, which stays only until the first entry loads.
    fn build_raster_info(&self) -> ds_core::map_engine::RasterInfo {
        let catalog = self.catalog.load();
        let (crs_name, grid_size, native_grid) =
            match catalog.live().find_map(|(_, entry)| entry.metadata()) {
                // Native full-resolution grid, from the first loaded entry
                // (all entries in a collection share the same grid), in its
                // own CRS with the EPSG code its GeoKeys state (#1237).
                Some(m) => (
                    crs_label(&m.geo_transform.crs),
                    Some([m.width, m.height]),
                    NativeGrid::from_geo_transform(&m.geo_transform, m.epsg),
                ),
                // Nothing loaded: the last snapshot's grid, else the
                // construction placeholder. The engine works internally in
                // lon-first geographic coordinates, so that is CRS:84.
                None => {
                    let last = self.raster_info.load();
                    (
                        last.native_crs.clone(),
                        last.grid_size,
                        last.native_grid.clone(),
                    )
                }
            };

        let times: Vec<DateTime<Utc>> = catalog.live().map(|(t, _)| *t).collect();

        ds_core::map_engine::RasterInfo {
            native_crs: crs_name,
            spatial_extent: catalog.spatial_extent,
            times,
            reference_times: Vec::new(),
            parameter: self.parameter.clone(),
            unit: self.unit.clone(),
            parameters: vec![], // single-parameter engine
            vertical: None,     // single-layer raster, no vertical dimension
            grid_size,
            layer_subtitle: None,
            native_grid,
        }
    }

    /// The collection ID this engine serves.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// The tile cache for a request's reads, map renders and EDR queries,
    /// noting the read (#1318): a relaxed store, so take it once per
    /// request. The poll's pre-warm uses the field and is no read.
    fn request_tile_cache(&self) -> &cache::SourceTileCache {
        self.last_read.note();
        &self.tile_cache
    }

    /// [`Self::request_tile_cache`], shared with the frame reads of an EDR
    /// query, each a task of its own (#1495).
    fn shared_request_tile_cache(&self) -> Arc<cache::SourceTileCache> {
        self.last_read.note();
        Arc::clone(&self.tile_cache)
    }

    /// Return (hits, misses) for the tile cache.
    pub fn tile_cache_stats(&self) -> (u64, u64) {
        self.tile_cache.stats()
    }

    /// The tile cache's counters, its evictions and admitted bytes (#1308)
    /// included.
    pub fn tile_cache_metrics(&self) -> ds_cache::CacheMetrics {
        self.tile_cache.metrics()
    }

    /// Whether the collection reads local files, which go through the page
    /// cache and never the tile cache: its tile cache is built empty.
    pub fn reads_local_files(&self) -> bool {
        matches!(self.store_mode, StoreMode::Local { .. })
    }

    /// The tile cache size `config` gives this engine's source: none for
    /// local files, read through the page cache.
    fn tile_cache_bytes(&self, config: &GeoTiffConfig) -> u64 {
        if self.reads_local_files() {
            0
        } else {
            config
                .effective_tile_cache_mb()
                .saturating_mul(ds_cache::MIB)
        }
    }

    /// Whether [`Self::apply_cache_sizes`] can give the tile cache
    /// `config`'s size in place (#1311): it keeps behaving as one built at
    /// that size ([`cache::SourceTileCache::resizes_in_place_to`]). Otherwise the
    /// engine is built anew, its cache empty at the new size.
    pub fn resizes_caches_in_place(&self, config: &GeoTiffConfig) -> bool {
        self.tile_cache
            .resizes_in_place_to(self.tile_cache_bytes(config))
    }

    /// Give the tile cache `config`'s size in place, keeping the tiles that
    /// fit (#1311): a reload that changed only `tile_cache_mb` reuses the
    /// engine and calls this once it is accepted, after
    /// [`Self::resizes_caches_in_place`] said it can.
    pub fn apply_cache_sizes(&self, config: &GeoTiffConfig) {
        let bytes = self.tile_cache_bytes(config);
        let capacity = self.tile_cache.capacity();
        if capacity != bytes {
            tracing::info!(
                "Collection '{}': tile cache resized from {} to {} MiB in place",
                self.collection_id,
                capacity / ds_cache::MIB,
                bytes / ds_cache::MIB
            );
            self.tile_cache.resize(bytes);
        }
        self.tile_cache.set_configured(bytes);
    }

    /// Resize the tile cache to `bytes` for the memory plan (#1312),
    /// keeping the tiles that fit. A local collection's stays empty: its
    /// files go through the page cache. Returns the capacity it has: a
    /// shrink stops where its shards still hold 32 tiles each
    /// ([`ds_cache::ByteBoundedCache::set_capacity`]).
    pub fn resize_tile_cache(&self, bytes: u64) -> u64 {
        if !self.reads_local_files() {
            self.tile_cache.resize(bytes);
        }
        self.tile_cache.capacity()
    }

    /// The least size [`Self::resize_tile_cache`] takes the tile cache to
    /// now: where its shards still hold 32 tiles each.
    pub fn least_tile_cache(&self) -> u64 {
        self.tile_cache.least_capacity()
    }

    /// Drop every tile, keeping the capacity (#1312).
    pub fn clear_tile_cache(&self) {
        self.tile_cache.clear();
    }

    /// Return current tile cache utilization as (bytes_used, capacity_bytes, entries).
    pub fn tile_cache_utilization(&self) -> (u64, u64, usize) {
        (
            self.tile_cache.weight(),
            self.tile_cache.capacity(),
            self.tile_cache.len(),
        )
    }

    /// Return total bytes read from remote storage (0 for local engines).
    pub fn storage_bytes_read(&self) -> u64 {
        match &self.store_mode {
            StoreMode::Remote { store, .. } | StoreMode::RemoteDynamic { store, .. } => {
                store.bytes_read()
            }
            _ => 0,
        }
    }

    /// Age of the newest timestep, for `/health` `data_age_secs` and the
    /// `collection_data_age_seconds` gauge (#1007): now minus the newest
    /// timestamp in the catalog. It keeps growing while the feeder is
    /// stalled, even though every poll still finds the old files. Negative
    /// when the newest timestep lies in the future; `None` while the
    /// catalog is empty.
    pub fn data_age(&self) -> Option<chrono::Duration> {
        self.newest_time().map(|newest| Utc::now() - newest)
    }

    /// The newest timestamp in the catalog, which [`Self::data_age`] is
    /// measured from; the server times its arrival for the
    /// `collection_expected_delay_seconds` gauge (#1389).
    pub fn newest_time(&self) -> Option<DateTime<Utc>> {
        self.catalog
            .load()
            .live()
            .next_back()
            .map(|(time, _)| *time)
    }

    /// The spacing of the newest timesteps [`Self::data_age`] is measured
    /// on, for the `collection_expected_interval_seconds` gauge (#1375):
    /// [`ds_core::health::expected_interval`] over the catalog's live
    /// timesteps. `None` below two.
    pub fn expected_interval(&self) -> Option<chrono::Duration> {
        let catalog = self.catalog.load();
        ds_core::health::expected_interval(catalog.live().rev().map(|(time, _)| *time))
    }

    /// Time since the engine loaded or a poll last found files, for
    /// `/health` `poll_age_secs`. It grows while the scan fails or comes back
    /// empty (the old catalog is kept), not while the files merely stop
    /// changing: that is [`Self::data_age`].
    pub fn poll_age(&self) -> Option<chrono::Duration> {
        let updated_at = self
            .catalog_updated_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        updated_at.map(|t| Utc::now() - t)
    }

    /// Create a new GeoTIFF engine, performing an initial scan.
    ///
    /// Data source is determined by config:
    /// - `endpoint` + `bucket` (+ optional `prefix_pattern`): S3 with dynamic prefix
    /// - `data_path` starting with `s3://` or `http(s)://`: S3/HTTP with fixed prefix
    /// - `data_path` otherwise: local directory
    pub fn new(
        collection_id: &str,
        data_path: Option<&str>,
        config: &GeoTiffConfig,
    ) -> Result<Self, DataServerError> {
        // Validate config early
        validate_config(collection_id, data_path, config)?;

        // Build the filename matcher from the template or the explicit fields
        let filename_matcher = resolve_filename_config(config)?;

        // Determine store mode from config
        // Parse time_window if configured
        let parsed_time_window = config
            .time_window
            .as_deref()
            .map(TimeWindow::parse)
            .transpose()?;

        let (store_mode, display) = if let Some(stac_url) = &config.stac_url {
            let allowlist = config.stac_asset_allowlist.clone().unwrap_or_default();
            let client = stac::StacClient::new(stac_url, &config.stac_asset_key, allowlist)?;
            let display = format!("stac:{}", ds_core::redact::url(stac_url));
            let client = Box::new(client);
            (StoreMode::RemoteStac { client }, display)
        } else if let (Some(endpoint), Some(bucket)) = (&config.endpoint, &config.bucket) {
            let store = ds_storage::build_s3_store_from_parts(endpoint, bucket)?
                .for_collection(collection_id);
            let prefix_pattern = config.prefix_pattern.clone().unwrap_or_default();
            let display = format!("s3://{}/{}", bucket, prefix_pattern);

            // scan_days is only used as fallback when time_window is not set.
            // When time_window is set, the prefixes follow its exact range.
            let scan_days = config
                .scan_days
                .or_else(|| parsed_time_window.as_ref().map(|tw| tw.max_scan_days()))
                .unwrap_or(2);

            (
                StoreMode::RemoteDynamic {
                    store,
                    prefix_pattern,
                    scan_days,
                    time_window: parsed_time_window.clone(),
                },
                display,
            )
        } else if let Some(data_path) = data_path {
            let is_remote = ds_storage::has_scheme(data_path, "s3://")
                || ds_storage::has_scheme(data_path, "http://")
                || ds_storage::has_scheme(data_path, "https://");

            if is_remote {
                let (store, prefix) = ds_storage::build_store(data_path)?;
                let store = store.for_collection(collection_id);
                (
                    StoreMode::Remote { store, prefix },
                    ds_core::redact::url(data_path),
                )
            } else {
                let directory = PathBuf::from(data_path);
                if !directory.is_dir() {
                    return Err(DataServerError::Engine(format!(
                        "{} is not a directory",
                        ds_core::redact::url(data_path)
                    )));
                }
                let directory = directory.canonicalize().map_err(|e| {
                    DataServerError::Engine(format!(
                        "Cannot resolve directory {}: {e}",
                        ds_core::redact::url(data_path)
                    ))
                })?;
                // Local files are read by position through a handle the
                // scan opens once (#204), never memory-mapped
                // (`local_file`): a file rewritten in place fails or tears
                // the reads of requests until the next poll reads it again,
                // which replacing it by rename (write a temporary name,
                // then `rename(2)`) never does.
                tracing::info!(
                    collection = %collection_id,
                    data_path = %data_path,
                    "Local GeoTIFF data_path: replace files by atomic rename, not in place; \
                     a file rewritten in place fails its reads until the next poll"
                );
                (
                    StoreMode::Local {
                        directory,
                        pending: Mutex::new(BTreeMap::new()),
                    },
                    data_path.to_string(),
                )
            }
        } else {
            return Err(DataServerError::Engine(
                "Either data_path, endpoint+bucket, or stac_url must be configured".into(),
            ));
        };

        // Local files are read through the page cache and the decoded-chunk
        // cache, never the compressed tile cache.
        let cache_bytes = match store_mode {
            StoreMode::Local { .. } => 0,
            _ => config
                .effective_tile_cache_mb()
                .saturating_mul(ds_cache::MIB),
        };
        let tile_cache = Arc::new(cache::SourceTileCache::new(cache_bytes));

        let band_index = (config.band.max(1) - 1) as usize; // 1-based config → 0-based index

        let engine = GeoTiffEngine {
            collection_id: collection_id.to_string(),
            catalog: ArcSwap::from_pointee(Catalog::empty()),
            // Placeholder until the initial scan populates it (refreshed below).
            raster_info: ArcSwap::from_pointee(ds_core::map_engine::RasterInfo {
                native_crs: "CRS:84".to_string(),
                spatial_extent: None,
                times: vec![],
                reference_times: Vec::new(),
                parameter: config.parameter.clone(),
                unit: config.unit.clone(),
                parameters: vec![],
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                native_grid: None,
            }),
            tile_cache,
            last_read: prewarm::LastRead::now(),
            prewarm_newest_only: AtomicBool::new(false),
            store_mode,
            filename_matcher,
            parameter: config.parameter.clone(),
            unit: config.unit.clone(),
            descriptions: Arc::new(ParameterDescriptions::from([(
                config.parameter.clone(),
                ParameterDescription {
                    label: config.parameter.replace('_', " "),
                    unit: config.unit.clone(),
                    observed_property: config.parameter.clone(),
                    standard_name: None,
                },
            )])),
            poll_interval: Duration::from_secs(config.poll_interval_secs),
            exclude_patterns: config.exclude_patterns.clone(),
            max_files: config.max_files,
            band_index,
            data_path_display: display,
            override_nodata: config.nodata,
            override_scale: config.scale,
            override_offset: config.offset,
            undetect: config.undetect,
            shutdown: Shutdown::new(),
            consecutive_poll_failures: AtomicU32::new(0),
            consecutive_empty_polls: AtomicU32::new(0),
            loading_in_flight: InFlightLoads::new(),
            listings: listings::WindowListings::new(),
            stac_consecutive_failures: AtomicU32::new(0),
            stac_last_attempt: Mutex::new(None),
            catalog_updated_at: Mutex::new(Some(Utc::now())),
            gone: gone::GoneObjects::default(),
            republished: AtomicU64::new(0),
            forbidden_warnings: gone::ForbiddenWarnings::default(),
            demand: DemandSlot::new(
                "tile_cache",
                Scope::Collection {
                    engine: "geotiff",
                    id: collection_id.to_string(),
                },
                collection_id,
            ),
            demand_lock: Mutex::new(()),
            keep: DemandSlot::keep(
                "tile_cache",
                Scope::Collection {
                    engine: "geotiff",
                    id: collection_id.to_string(),
                },
                collection_id,
            ),
        };

        // Initial scan — STAC mode fetches collection extent only (no items);
        // `poll_loop` lists them in its first poll (#1409).
        let is_stac = matches!(engine.store_mode, StoreMode::RemoteStac { .. });
        if is_stac {
            if let StoreMode::RemoteStac { ref client, .. } = engine.store_mode {
                match client.fetch_extent() {
                    Ok(extent) => {
                        let initial = catalog::init_stac_from_extent(&extent);
                        tracing::info!(
                            "[{}] STAC catalog ready — extent: {:?}, temporal: {:?}",
                            collection_id,
                            extent.spatial_bbox,
                            extent.temporal_start.map(|s| format!(
                                "{} → {}",
                                s.format("%Y-%m-%d"),
                                extent.temporal_end.map_or("now".to_string(), |e| e
                                    .format("%Y-%m-%d")
                                    .to_string())
                            )),
                        );
                        engine.catalog.store(Arc::new(initial));
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[{}] STAC extent fetch failed (will retry on poll): {}",
                            collection_id,
                            e
                        );
                        engine.catalog.store(Arc::new(Catalog::empty()));
                    }
                }
            }
        } else {
            let empty = Catalog::empty();
            let scan = engine.do_scan(&empty)?;
            // No file the scan read has the configured band (#34).
            if let (true, Some(reason)) = (scan.catalog.entries.is_empty(), scan.without_band) {
                return Err(DataServerError::Engine(format!(
                    "[{collection_id}] {reason}"
                )));
            }
            let initial_catalog = scan.catalog;
            let file_count = initial_catalog.entries.len();
            let total_bytes: u64 = initial_catalog.entries.values().map(|e| e.file_size).sum();
            engine.catalog.store(Arc::new(initial_catalog));

            if file_count == 0 {
                tracing::warn!(
                    "[{}] No matching GeoTIFF files found in {}",
                    collection_id,
                    engine.data_path_display
                );
            } else {
                tracing::info!(
                    "[{}] Loaded {} files from {} (metadata: {})",
                    collection_id,
                    file_count,
                    engine.data_path_display,
                    format_bytes(total_bytes)
                );
            }
        }

        // Populate the cached RasterInfo from the freshly-scanned catalog so the
        // first request is already O(1) (and any CRS metadata-load happens here
        // at startup, not on a request worker).
        engine.refresh_raster_info();

        Ok(engine)
    }

    /// An engine reading the COGs `store` holds under `prefix` by range, as
    /// a configured `s3://` or `http(s)://` source reads them, for a test
    /// that brings its own store (#1523): this crate's, and through the
    /// `test-util` feature another crate's. [`new`](Self::new) builds a
    /// remote engine only for a store it can reach by URL, so this one
    /// starts on an empty local directory of its own, then reads `store`
    /// with the tile cache a remote source gets and polls it once: the
    /// header reads catalogue the files `config` names.
    #[cfg(any(test, feature = "test-util"))]
    pub fn remote_for_test(
        collection_id: &str,
        config: &GeoTiffConfig,
        store: ds_storage::DataStore,
        prefix: &str,
    ) -> Result<Self, DataServerError> {
        static DIRS: AtomicU64 = AtomicU64::new(0);
        let local = std::env::temp_dir().join(format!(
            "meteocore_geotiff_remote_{}_{}",
            std::process::id(),
            DIRS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&local)?;
        let engine = Self::new(collection_id, local.to_str(), config);
        let _ = std::fs::remove_dir_all(&local);
        let mut engine = engine?;
        engine.store_mode = StoreMode::Remote {
            store: store.for_collection(collection_id),
            prefix: ds_storage::object_store::path::Path::from(prefix),
        };
        engine.tile_cache = Arc::new(cache::SourceTileCache::new(
            config
                .effective_tile_cache_mb()
                .saturating_mul(ds_cache::MIB),
        ));
        engine.data_path_display = format!("test store/{prefix}");
        engine.poll_once();
        Ok(engine)
    }

    /// The filename matcher of a directory or prefix source. Only a STAC
    /// source has none, and it never scans by filename.
    fn filename_matcher(&self) -> Result<&FilenameMatcher, DataServerError> {
        self.filename_matcher.as_ref().ok_or_else(|| {
            DataServerError::Engine(format!(
                "[{}] no filename matcher for a STAC source",
                self.collection_id
            ))
        })
    }

    /// The catalog scan of a directory or prefix source: its matcher and
    /// `exclude_patterns`, labelled with the collection id. Callers add the
    /// window and cap their mode needs.
    fn scan_spec(&self) -> Result<ScanSpec<'_>, DataServerError> {
        Ok(ScanSpec {
            exclude: &self.exclude_patterns,
            ..ScanSpec::new(self.filename_matcher()?, &self.collection_id)
        })
    }

    /// Perform a scan appropriate to the store mode.
    /// Applies max_files limit if configured.
    /// `current` is the previous catalog, used to reuse metadata for unchanged files.
    fn do_scan(&self, current: &Catalog) -> Result<PollScan, DataServerError> {
        // Build path-based index from current catalog (references only, no
        // cloning), and the entries removed as gone: a key still listed as
        // the same version reuses one rather than reading its header, and the
        // screen below removes it again (#1074, #1055).
        let kept = self.gone.kept_entries();
        let path_index: HashMap<&Path, &catalog::FileEntry> = kept
            .iter()
            .chain(current.entries.values())
            .map(|e| (e.path.as_path(), e))
            .collect();
        // Whether the scan listed the whole source window, so that a gone
        // object it did not list again is no longer named by the listing.
        let mut complete = true;
        // Whether a LIST or a metadata read failed on the way (#1584).
        let mut faulted = false;

        let mut catalog = match &self.store_mode {
            StoreMode::Local { directory, pending } => {
                let mut pending = match pending.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        tracing::warn!(
                            "[{}] Pending file tracker poisoned, recovering",
                            self.collection_id
                        );
                        poisoned.into_inner()
                    }
                };
                scan_directory(
                    directory,
                    self.filename_matcher()?,
                    &self.exclude_patterns,
                    &mut pending,
                    &path_index,
                )?
            }
            StoreMode::Remote { store, prefix } => {
                let spec = ScanSpec {
                    max_files: self.max_files,
                    ..self.scan_spec()?
                };
                let mut scan =
                    scan_remote(store, std::slice::from_ref(prefix), &spec, &path_index)?;
                // The one prefix failing to list is the scan failing.
                if let Some((_, e)) = scan.failed.pop() {
                    return Err(e);
                }
                faulted = scan.unread > 0;
                scan.catalog
            }
            StoreMode::RemoteDynamic {
                store,
                prefix_pattern,
                scan_days,
                time_window,
            } => {
                let now = Utc::now();
                let (prefixes, time_filter) = if let Some(tw) = time_window {
                    let (start, end) = tw.to_range(now);
                    (
                        expand_prefix_for_range(prefix_pattern, start, end)?,
                        Some((start, end)),
                    )
                } else {
                    (expand_prefix_pattern(prefix_pattern, *scan_days)?, None)
                };
                let prefixes: Vec<ds_storage::object_store::path::Path> = prefixes
                    .iter()
                    .map(|prefix| ds_storage::object_store::path::Path::from(prefix.as_str()))
                    .collect();
                // No cap before the metadata pass: `max_files` trims below,
                // after files that fail to parse are dropped.
                let spec = ScanSpec {
                    time_filter,
                    ..self.scan_spec()?
                };
                let catalog::RemoteCatalogScan {
                    mut catalog,
                    failed,
                    unread,
                } = scan_remote(store, &prefixes, &spec, &path_index)?;
                complete = failed.is_empty();
                faulted = !complete || unread > 0;
                if !failed.is_empty() {
                    tracing::warn!(
                        "[{}] {}/{} prefix scan(s) failed: {}",
                        self.collection_id,
                        failed.len(),
                        prefixes.len(),
                        failed
                            .iter()
                            .map(|(p, e)| format!("'{}': {}", p, e))
                            .collect::<Vec<_>>()
                            .join("; ")
                    );
                    catalog.keep_unlisted(current, &failed, time_filter);
                }
                catalog
            }
            StoreMode::RemoteStac { client } => {
                // A poll lists only the newest items.
                complete = false;
                let current_catalog = self.catalog.load();
                catalog::poll_stac_latest(client, &current_catalog, &self.collection_id)?
            }
        };

        // A file without the configured band has no data for this collection
        // (#34). A STAC item stays: its header is read after it is listed
        // (`install_stac_metadata`).
        let is_stac = matches!(self.store_mode, StoreMode::RemoteStac { .. });
        let without_band = (!is_stac)
            .then(|| catalog.drop_without_band(self.band_index))
            .flatten()
            .map(|(count, path, bands)| {
                let reason = format!(
                    "band = {}, but {path} has {bands} band(s)",
                    self.band_index + 1
                );
                tracing::warn!(
                    "[{}] Skipping {count} file(s) without the configured band: {reason}",
                    self.collection_id
                );
                reason
            });
        faulted |= without_band.is_some();

        // Apply config overrides for nodata/scale/offset
        if self.override_nodata.is_some()
            || self.override_scale.is_some()
            || self.override_offset.is_some()
        {
            for entry in catalog.entries.values_mut() {
                if let Some(metadata) = entry.metadata_mut() {
                    Arc::make_mut(metadata).apply_overrides(
                        self.override_nodata,
                        self.override_scale,
                        self.override_offset,
                    );
                }
            }
        }

        // Before the trim, so a gone object holds no `max_files` slot.
        self.screen_gone(&mut catalog, complete);
        if let Some(max) = self.max_files {
            catalog.trim_to_latest(max);
        }

        Ok(PollScan {
            catalog,
            faulted,
            without_band,
        })
    }

    /// Fetch GeoTIFF metadata for a STAC asset: the one loader behind the
    /// poll-cycle preload (#90, awaited on the poll runtime), a query's
    /// concurrent cold loads (#889, [`load_cold_stac_entries`](Self::load_cold_stac_entries))
    /// and the single-entry request path (bridged by
    /// [`load_stac_entry_metadata`](Self::load_stac_entry_metadata)).
    ///
    /// Uses the StacClient's reqwest-based HTTP methods directly
    /// (bypassing object_store which URL-encodes path components and breaks
    /// servers like Ceph RGW that use colons in paths).
    ///
    /// Reads the 512 KiB header by range (after a HEAD when the item states
    /// no `file:size`). Only a header that does not parse, an origin that
    /// ignores `Range` and an unknown size fall back to a full download, which
    /// reads at most `catalog::MAX_REMOTE_FILE_SIZE` bytes whatever the item
    /// or the HEAD stated ([`stac::StacClient::get_asset_async`]). A
    /// header read that fails or is forbidden (401/403), and a HEAD without
    /// answer or with a server error or a 429, fail this load instead
    /// (#1025): a full download would go to the same storage. They fail it
    /// with the 503 a tile read gives for the same failures
    /// ([`failed_asset_read`]), with the detail in the log only. A 404, 416
    /// or an object shorter than the range is [`AssetRead::Gone`] (#1119),
    /// for the caller to drop the item.
    async fn fetch_stac_entry_metadata(
        &self,
        stac_client: &stac::StacClient,
        asset_url: &str,
        file_size: u64,
    ) -> Result<AssetRead, DataServerError> {
        // A signed asset URL's query is a secret (#1609).
        let shown = ds_core::redact::url(asset_url);
        // Get actual file size if not known from STAC
        let actual_size = if file_size == 0 {
            // `head_asset_async` logs the failure's detail.
            let head = stac_client
                .head_asset_async(asset_url)
                .await
                .map_err(failed_asset_read)?;
            match head {
                stac::AssetHead::Size(size) => size,
                stac::AssetHead::NotFound => {
                    return Ok(AssetRead::Gone(ds_storage::RangeRefusal::NotFound))
                }
            }
        } else {
            file_size
        };

        // `catalog::MAX_REMOTE_FILE_SIZE` unless a test lowers it. The
        // download below holds the bytes it reads to the same cap, so a
        // size stated as 0 or too small cannot take it past.
        let max_size = stac_client.max_asset_bytes();
        if actual_size > max_size {
            return Err(DataServerError::Engine(format!(
                "File too large ({} > {} max)",
                format_bytes(actual_size),
                format_bytes(max_size)
            )));
        }

        // Try COG range read first (only 512KB header) — creates HttpDirect source
        // that fetches tiles on demand via byte-range reads.
        let http = stac_client.http_client();
        if actual_size > 0 {
            match reader::TiffMetadata::from_http_header_read(&http, asset_url, actual_size).await {
                Ok(reader::HttpHeaderRead::Cog(header)) => {
                    let (metadata, tile_info) = *header;
                    tracing::debug!(
                        "[{}] STAC COG range read '{}' (header only, {} tiles)",
                        self.collection_id,
                        shown,
                        tile_info.tile_offsets.len()
                    );
                    let source = reader::DataSource::http(asset_url.to_string(), http, tile_info);
                    return Ok(AssetRead::Loaded(Box::new((metadata, source))));
                }
                Ok(reader::HttpHeaderRead::NotCog) => tracing::debug!(
                    "[{}] STAC asset '{}' has no COG header this reader handles",
                    self.collection_id,
                    shown
                ),
                Ok(reader::HttpHeaderRead::RangeIgnored) => tracing::debug!(
                    "[{}] STAC asset host of '{}' ignores range requests",
                    self.collection_id,
                    shown
                ),
                Ok(reader::HttpHeaderRead::Refused(ds_storage::RangeRefusal::Forbidden)) => {
                    tracing::warn!(
                        "[{}] STAC header read of '{}' forbidden (401/403); check the storage \
                         credentials",
                        self.collection_id,
                        shown
                    );
                    return Err(DataServerError::ResourceExhausted);
                }
                Ok(reader::HttpHeaderRead::Refused(gone)) => return Ok(AssetRead::Gone(gone)),
                Err(e) => {
                    tracing::warn!(
                        "[{}] STAC header read of '{}' failed, not downloading it whole: {e}",
                        self.collection_id,
                        shown
                    );
                    return Err(failed_asset_read(e));
                }
            }
        }

        // Fallback: download the full file into memory (not a COG header this
        // reader handles, the origin ignores Range, or the size is unknown),
        // at most `max_size` bytes of it whatever the size stated.
        tracing::debug!(
            "[{}] STAC downloading '{}' ({})",
            self.collection_id,
            shown,
            format_bytes(actual_size)
        );

        let data = stac_client.get_asset_async(asset_url).await?;
        let source = reader::DataSource::from_bytes(data);
        let metadata = reader::TiffMetadata::from_source(&source)?;

        Ok(AssetRead::Loaded(Box::new((metadata, source))))
    }

    /// Load GeoTIFF metadata for a STAC stub entry on the calling thread, for
    /// the lazy request-path fallback: one sync bridge over
    /// [`fetch_stac_entry_metadata`](Self::fetch_stac_entry_metadata).
    fn load_stac_entry_metadata(
        &self,
        asset_url: &str,
        file_size: u64,
    ) -> Result<AssetRead, DataServerError> {
        let stac_client = match &self.store_mode {
            StoreMode::RemoteStac { client } => client,
            _ => {
                return Err(DataServerError::Engine(
                    "load_stac_entry_metadata called on non-STAC engine".into(),
                ))
            }
        };
        stac_client.block_on(self.fetch_stac_entry_metadata(stac_client, asset_url, file_size))
    }

    /// Check if a catalog entry's metadata is already loaded.
    /// Returns `true` if loaded, if a load found its asset gone (#1119) or if
    /// the entry doesn't exist (nothing to do).
    fn is_metadata_loaded(&self, timestamp: &DateTime<Utc>) -> bool {
        let catalog = self.catalog.load();
        match catalog.entries.get(timestamp) {
            Some(entry) => entry.is_loaded() || entry.is_gone(),
            None => true, // Entry doesn't exist — nothing to load
        }
    }

    /// Settle one STAC stub's load: install the metadata it read, or drop
    /// the item when it found the asset gone (#1119). The refusal is set in
    /// the stub's `ObjectHealth`, which every clone of the entry shares, so
    /// every catalog accessor skips the entry at once
    /// ([`catalog::FileEntry::is_gone`]), as for a tile read that finds its
    /// object gone (#1074). The next catalog swap removes the entry and
    /// keeps it, by href and listed size, so a listing that still names it
    /// adds no stub to load ([`gone::GoneObjects::screen`]).
    fn settle_stac_load(
        &self,
        (timestamp, path, _, _, health): &StacLoadTarget,
        read: AssetRead,
    ) -> StacLoad {
        match read {
            AssetRead::Loaded(loaded) => {
                let (metadata, source) = *loaded;
                self.install_stac_metadata(timestamp, metadata, source);
                StacLoad::Loaded
            }
            AssetRead::Gone(refusal) => {
                health.refused(refusal);
                if health.take_gone().is_some() {
                    tracing::warn!(
                        "[{}] Metadata load of {}: {refusal}. Timestep {} leaves the catalog.",
                        self.collection_id,
                        catalog::shown_path(path),
                        timestamp.to_rfc3339()
                    );
                    self.refresh_raster_info();
                }
                StacLoad::Gone
            }
        }
    }

    /// Publish fetched metadata for the STAC entry at `timestamp`: apply the
    /// config overrides, promote the stub and refresh the cached snapshot.
    /// `rcu`, not load-then-store: the poll-cycle preload (#90) and request
    /// loads of other entries install concurrently and must not drop each
    /// other's update.
    fn install_stac_metadata(
        &self,
        timestamp: &DateTime<Utc>,
        mut metadata: reader::TiffMetadata,
        source: reader::DataSource,
    ) {
        // The item is in the catalog already and stays: its reads answer
        // nodata, and those of the window's other items their data (#34).
        if !metadata.has_band(self.band_index) {
            tracing::warn!(
                "[{}] band = {}, but the asset of {} has {} band(s): reading it as nodata",
                self.collection_id,
                self.band_index + 1,
                timestamp.to_rfc3339(),
                metadata.samples_per_pixel
            );
        }
        metadata.apply_overrides(
            self.override_nodata,
            self.override_scale,
            self.override_offset,
        );
        let (metadata, source) = (Arc::new(metadata), Arc::new(source));
        self.catalog.rcu(|current| {
            let mut next = (**current).clone();
            if let Some(entry) = next.entries.get_mut(timestamp) {
                entry.set_loaded(Arc::clone(&metadata), Arc::clone(&source));
            }
            next.recompute_extents();
            next
        });
        // A STAC stub just gained metadata (CRS/grid/extent) — refresh the
        // cached snapshot so `raster_info()` reflects it immediately rather than
        // waiting for the next poll. Cheap + I/O-free (the metadata is already
        // loaded), so it's safe here even on the render path (#211 review).
        self.refresh_raster_info();
    }

    /// Load metadata for a stub entry and update the catalog.
    fn do_load_metadata(&self, target: &StacLoadTarget) -> Result<(), DataServerError> {
        let read = self.load_stac_entry_metadata(&target.2, target.3)?;
        self.settle_stac_load(target, read);
        Ok(())
    }

    /// Ensure a single entry's metadata is loaded. No-op if already loaded.
    /// Uses `loading_in_flight` to prevent concurrent loads for the same entry.
    /// An entry whose asset the load finds gone leaves the catalog (#1119);
    /// that is no error.
    ///
    /// Under a request deadline (`ds_core::deadline`, #18), waiting for
    /// another loader of the entry ends at the deadline with
    /// `DeadlineExceeded` while that load goes on, and no load starts past
    /// it. A load this call started runs to its end whatever the deadline:
    /// other requests may be waiting for it, and it installs for the retry.
    fn ensure_metadata(&self, timestamp: &DateTime<Utc>) -> Result<(), DataServerError> {
        // Fast path: check if already loaded
        if self.is_metadata_loaded(timestamp) {
            return Ok(());
        }

        // Get the stub info we need before acquiring the in-flight lock
        let target = {
            let catalog = self.catalog.load();
            let Some(entry) = catalog.entries.get_key_value(timestamp) else {
                return Ok(());
            };
            match stac_load_target(entry) {
                Some(target) => target,
                None => return Ok(()), // Not a stub, but metadata is None — shouldn't happen
            }
        };
        let path = &target.1;

        // Single-flight: park until any in-flight load of this path finishes,
        // then atomically either observe its result or claim the load. The
        // done-check happens under the in-flight lock, so two losers of the
        // race can't both end up loading the same asset. The guard releases
        // the claim and wakes waiters on drop — success, error, or panic.
        let _guard = match self.loading_in_flight.wait_then_claim(
            path,
            || self.is_metadata_loaded(timestamp),
            ds_core::deadline::current(),
        )? {
            None => return Ok(()),
            Some(guard) => guard,
        };

        self.do_load_metadata(&target)
    }

    /// Preload metadata for the STAC items this poll cycle discovered (#90),
    /// so the first request for a new timestep doesn't fetch the asset header
    /// on a request worker. Entries absent from `previous` (the snapshot from
    /// before the scan), or holding another item there
    /// ([`Catalog::fresh_since`], #1055), are candidates, newest first,
    /// capped at `STAC_PRELOAD_MAX_ITEMS` with `STAC_PRELOAD_CONCURRENCY`
    /// fetches in flight, within `STAC_PRELOAD_BUDGET`. Async on the poll
    /// runtime: no `block_in_place`, no sequential round trips. Anything
    /// skipped, failed or cut off by the budget keeps the lazy
    /// [`ensure_metadata`](Self::ensure_metadata) fallback. Then, within the
    /// same budget, [`preload_stac_grid`](Self::preload_stac_grid) loads one
    /// more item while none is loaded (#322).
    async fn preload_stac_metadata(&self, previous: &Catalog) {
        let StoreMode::RemoteStac { client } = &self.store_mode else {
            return;
        };
        if self.shutdown.is_shutdown() {
            return;
        }
        let targets: Vec<StacLoadTarget> = {
            let catalog = self.catalog.load();
            catalog
                .fresh_since(previous)
                .filter_map(stac_load_target)
                .take(STAC_PRELOAD_MAX_ITEMS)
                .collect()
        };
        let tried: Vec<DateTime<Utc>> = targets.iter().map(|target| target.0).collect();
        let preload = async {
            let loaded = futures::stream::iter(targets)
                .map(|target| self.preload_stac_entry(client, target))
                .buffer_unordered(STAC_PRELOAD_CONCURRENCY)
                .filter(|loaded| futures::future::ready(*loaded))
                .count()
                .await;
            self.preload_stac_grid(client, &tried).await;
            loaded
        };
        // On timeout the unfinished fetches drop, releasing their claims.
        match tokio::time::timeout(STAC_PRELOAD_BUDGET, preload).await {
            Ok(_) if tried.is_empty() => {}
            Ok(loaded) => tracing::debug!(
                "[{}] STAC preload: metadata for {}/{} new items",
                self.collection_id,
                loaded,
                tried.len()
            ),
            Err(_) if tried.is_empty() => tracing::warn!(
                "[{}] STAC header load for the collection's grid exceeded {}s; left to the next poll",
                self.collection_id,
                STAC_PRELOAD_BUDGET.as_secs()
            ),
            Err(_) => tracing::warn!(
                "[{}] STAC preload of {} new items exceeded {}s; the rest is left to the request path",
                self.collection_id,
                tried.len(),
                STAC_PRELOAD_BUDGET.as_secs()
            ),
        }
    }

    /// Load one STAC item when the catalog holds no live loaded entry (#322):
    /// the newest live stub this poll's preload did not try (`tried`). The
    /// `RasterInfo` snapshot takes its CRS and grid from a loaded entry, so
    /// until one loads it has only the `CRS:84` placeholder for
    /// GetCapabilities and `/collections`. The preload alone can leave none:
    /// every header read failed or found its asset gone, and a later poll
    /// that lists nothing new preloads nothing. One item per poll, on the
    /// poll runtime, never on the request path. A failed load is tried
    /// again at the next poll; a gone one leaves, and the next newest stub
    /// is tried then.
    async fn preload_stac_grid(&self, client: &stac::StacClient, tried: &[DateTime<Utc>]) {
        if self.shutdown.is_shutdown() {
            return;
        }
        let target = {
            let catalog = self.catalog.load();
            if catalog.live().rev().any(|(_, entry)| entry.is_loaded()) {
                return;
            }
            let newest = catalog
                .live()
                .rev()
                .filter(|(timestamp, _)| !tried.contains(timestamp))
                .find_map(stac_load_target);
            newest
        };
        let Some(target) = target else {
            return;
        };
        let timestamp = target.0;
        if self.preload_stac_entry(client, target).await {
            tracing::debug!(
                "[{}] STAC preload: no item had metadata; loaded {} for the collection's grid",
                self.collection_id,
                timestamp.to_rfc3339()
            );
        }
    }

    /// Preload one entry for [`preload_stac_metadata`](Self::preload_stac_metadata).
    /// Claims the path like a request would, so a request for this item
    /// meanwhile waits for the preload instead of fetching it again; skips
    /// the item if a request already holds the claim. `true` if it loaded.
    async fn preload_stac_entry(&self, client: &stac::StacClient, target: StacLoadTarget) -> bool {
        let asset_url = target.2.clone();
        match self.claim_and_load_stac_entry(client, target).await {
            Ok(load) => load == StacLoad::Loaded,
            Err(e) => {
                tracing::warn!(
                    "[{}] STAC preload of '{}' failed, left to the request path: {e}",
                    self.collection_id,
                    ds_core::redact::url(&asset_url)
                );
                false
            }
        }
    }

    /// Claim one STAC stub without parking ([`InFlightLoads::try_claim`]),
    /// then fetch and install its metadata: the one async load step behind
    /// the poll-cycle preload (#90) and a query's cold loads (#889). An item
    /// another loader holds is left to it ([`StacLoad::HeldElsewhere`]), so
    /// a caller loading several items concurrently never blocks its other
    /// loads on a condvar.
    async fn claim_and_load_stac_entry(
        &self,
        client: &stac::StacClient,
        target: StacLoadTarget,
    ) -> Result<StacLoad, DataServerError> {
        let (timestamp, path, asset_url, file_size, _) = &target;
        let Some(_guard) = self
            .loading_in_flight
            .try_claim(path, || self.is_metadata_loaded(timestamp))
        else {
            return Ok(if self.is_metadata_loaded(timestamp) {
                StacLoad::AlreadyLoaded
            } else {
                StacLoad::HeldElsewhere
            });
        };
        let read = self
            .fetch_stac_entry_metadata(client, asset_url, *file_size)
            .await?;
        // Settled before the guard drops, so woken waiters see it.
        Ok(self.settle_stac_load(&target, read))
    }

    /// Load the metadata of the STAC stubs in `datetime` for a query (#889).
    /// The stubs are counted before any load: more than
    /// `STAC_REQUEST_MAX_COLD_ITEMS` is a 400 naming both counts. The rest
    /// load `STAC_PRELOAD_CONCURRENCY` at a time through the shared async
    /// loader, under one `block_on` of the STAC bridge, never as N sequential
    /// round trips (root Critical Rule 9). No load starts once the request's
    /// deadline (`ds_core::deadline`) has passed; the EDR executor has
    /// answered the client's 504 by then. The worker still waits for the
    /// loads in flight to end, a failed one included, before it returns
    /// (#18): other requests may be waiting for them, and what loaded stays
    /// loaded for a retry. An item the poll preload or another request is
    /// loading is waited for afterwards, when this query holds no claim, so
    /// two loaders never wait on each other, and no longer than the deadline.
    /// Within the deadline the first failed load fails the query, as the
    /// sequential loop did; the loads still in flight are dropped and release
    /// their claims. A load that finds its asset gone is no failure: the item
    /// leaves the catalog, so the query answers without it (#1119).
    fn load_cold_stac_entries(
        &self,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<(), DataServerError> {
        // Every entry of a scanned source is loaded at scan.
        let StoreMode::RemoteStac { client } = &self.store_mode else {
            return Ok(());
        };
        // Newest first, as the sequential loop before #889 loaded them.
        let cold = cold_stac_items(&self.catalog.load(), datetime);
        if cold.is_empty() {
            return Ok(());
        }
        check_cold_stac_budget(cold.len(), datetime.is_some())?;
        // Captured here, where the EDR executor installed it, rather than
        // read inside the futures.
        let deadline = ds_core::deadline::current();
        let check_deadline = || match deadline {
            Some(d) if std::time::Instant::now() >= d => Err(DataServerError::DeadlineExceeded),
            _ => Ok(()),
        };
        let (held_elsewhere, expired) = client.block_on(async {
            let mut loads = futures::stream::iter(cold)
                .map(|target| async move {
                    // `None`: not started, the deadline has passed.
                    if check_deadline().is_err() {
                        return Ok(None);
                    }
                    let timestamp = target.0;
                    let load = self.claim_and_load_stac_entry(client, target).await?;
                    Ok::<_, DataServerError>(Some((timestamp, load)))
                })
                .buffer_unordered(STAC_PRELOAD_CONCURRENCY);
            let mut held_elsewhere = Vec::new();
            let mut expired = false;
            // Past the deadline the loads left start nothing, while the ones
            // in flight, claims other requests may wait on, all end (#18):
            // a failed one is logged, not a reason to drop the others.
            while let Some(load) = loads.next().await {
                match load {
                    Ok(Some((timestamp, StacLoad::HeldElsewhere))) => {
                        held_elsewhere.push(timestamp)
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => expired = true,
                    Err(e) if check_deadline().is_err() => {
                        expired = true;
                        tracing::warn!(
                            "[{}] STAC metadata load failed past the query deadline: {e}",
                            self.collection_id
                        );
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok((held_elsewhere, expired))
        })?;
        if expired {
            return Err(DataServerError::DeadlineExceeded);
        }
        // Each waits for its loader, no longer than the deadline, and loads
        // the item itself only if that loader failed or dropped it. Bounded
        // by the other loaders' claims on this window, not by the window:
        // never loop `ensure_metadata` over the cold items themselves.
        for timestamp in &held_elsewhere {
            check_deadline()?;
            self.ensure_metadata(timestamp)?;
        }
        Ok(())
    }

    /// Ensure entries exist and have metadata loaded for the requested datetime range.
    ///
    /// For STAC mode: if the catalog has no entries for the requested range,
    /// fetches items from the STAC API first (on-demand discovery,
    /// [`list_stac_window`](Self::list_stac_window)), then loads the GeoTIFF
    /// metadata of the matching stubs, bounded and concurrently
    /// ([`load_cold_stac_entries`](Self::load_cold_stac_entries)).
    /// The fetched items are counted against `STAC_REQUEST_MAX_COLD_ITEMS`
    /// before they are installed (#889): a refused query leaves the catalog
    /// as it was, so its stubs never count against later queries. Between
    /// the count and the loads, an area query's `check` runs on the window's
    /// grid ([`check_window`](Self::check_window), #1075).
    fn ensure_entries_loaded(
        &self,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        check: Option<WindowCheck<'_>>,
    ) -> Result<(), DataServerError> {
        let StoreMode::RemoteStac { client } = &self.store_mode else {
            return Ok(());
        };

        if self.window_to_list(datetime).is_some() {
            let claimed = self
                .listings
                .claim(datetime, ds_core::deadline::current())?;
            let listings::Claimed::List(claim) = claimed else {
                return Err(stac_listing_cut(datetime.is_some()));
            };
            // Again: the listing the claim waited for may have installed the
            // window. The claim is held until this one is installed.
            if let Some(range) = self.window_to_list(datetime) {
                self.list_and_install(client, range, datetime, claim)?;
            }
        }

        if let Some(check) = check {
            self.check_window(datetime, check)?;
        }
        self.load_cold_stac_entries(datetime)
    }

    /// The window a query over `datetime` lists on demand: its own, when the
    /// catalog has no entry in it, or the last hour for a query without one
    /// ("latest") on an empty catalog.
    ///
    /// None for a window older than all a full `max_files` catalog keeps
    /// (#1418): the trim would drop every item its listing found, so the
    /// query answers no data either way, and every query over the window
    /// would list it again.
    fn window_to_list(&self, datetime: listings::Window) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let catalog = self.catalog.load();
        let Some(range) = datetime else {
            let now = Utc::now();
            let last_hour = (now - chrono::Duration::hours(1), now);
            return catalog.entries.is_empty().then_some(last_hour);
        };
        let trimmed = |max| catalog.trims_all_until(range.1, max);
        (filter_by_datetime(&catalog.entries, Some(range)).is_empty()
            && !self.max_files.is_some_and(trimmed))
        .then_some(range)
    }

    /// List `range` for a query over `datetime` and install its items, unless
    /// the query would load too many of them.
    fn list_and_install(
        &self,
        client: &stac::StacClient,
        range: (DateTime<Utc>, DateTime<Utc>),
        datetime: listings::Window,
        claim: listings::ListingClaim<'_>,
    ) -> Result<(), DataServerError> {
        // The breaker guards the listing: a query the catalog answers is
        // served while it is open.
        self.check_stac_circuit_breaker()?;
        let current = self.catalog.load();
        // `_claim` ends once the catalog is stored: a query waiting on it
        // then finds the window listed.
        let (mut updated, _claim) =
            self.list_stac_window(client, &current, range, datetime, claim)?;
        // Count what the query would load from the catalog it would see,
        // without the items whose asset is gone (#1074).
        self.screen_gone(&mut updated, false);
        self.trim_stac_catalog(&mut updated);
        check_cold_stac_budget(
            cold_stac_items(&updated, datetime).len(),
            datetime.is_some(),
        )?;
        self.store_stac_catalog(updated);
        Ok(())
    }

    /// List the STAC items of `range` on demand for a query over `datetime`
    /// and merge them into `current` as stubs, for
    /// [`list_and_install`](Self::list_and_install) to count and
    /// install. The listing stops paging once the query's window holds more
    /// than `STAC_REQUEST_MAX_COLD_ITEMS` cold items (#1075): the window's
    /// stubs already in `current` plus each new timestamp the listing
    /// returned in it. Later pages can only add to that, so the query is
    /// then the 400 with the count so far as a lower bound, "at least N",
    /// and nothing is installed. A `max_files` trim can drop window items
    /// after the listing, so such a catalog lists the window in full and
    /// the count after the trim decides.
    ///
    /// A listing a page or time cap cuts is a 400 as well and installs
    /// nothing (#1400). A window counts as listed once it holds an item, so
    /// any of the items read so far would keep the rest out for good, and a
    /// `max_files` trim would keep the newest of what was read, not of the
    /// window. `claim` remembers the cut, so the queries after it get the
    /// 400 without a listing (#1418).
    ///
    /// The request's deadline stops the listing, `DeadlineExceeded`, since the
    /// query holds an EDR query slot until this returns. `claim` keeps its
    /// progress and the next query over the window goes on from there, so a
    /// window longer than one deadline still ends. Started from the first
    /// page each time, it never would.
    fn list_stac_window<'c>(
        &self,
        client: &stac::StacClient,
        current: &Catalog,
        range: (DateTime<Utc>, DateTime<Utc>),
        datetime: listings::Window,
        mut claim: listings::ListingClaim<'c>,
    ) -> Result<(Catalog, listings::ListingClaim<'c>), DataServerError> {
        let stubs = cold_stac_items(current, datetime).len();
        let can_stop = self.max_files.is_none();
        let deadline = ds_core::deadline::current();
        let mut listed = std::collections::HashSet::new();
        let mut list = |progress: stac::ListingProgress| {
            listed.clear();
            let mut count = |items: &[stac::StacItem]| {
                listed.extend(items.iter().map(|item| item.datetime).filter(|t| {
                    datetime.is_none_or(|(start, end)| (start..=end).contains(t))
                        && !current.entries.contains_key(t)
                }));
                can_stop && stubs + listed.len() > STAC_REQUEST_MAX_COLD_ITEMS
            };
            count(progress.items());
            client.list_within(progress, None, deadline, count)
        };
        let start = || client.start_listing(Some(range), None);
        let listing = match claim.take_progress() {
            None => list(start()),
            Some(progress) => match list(progress) {
                // The link kept is no longer good, such as a page token that
                // ran out: list from the first page.
                Ok(stac::StacListing::Refused) => list(start()),
                listing => listing,
            },
        };
        match listing {
            Ok(stac::StacListing::Complete(items)) => {
                self.record_stac_success();
                let updated =
                    catalog::merge_stac_range(current, &items, range, &self.collection_id);
                Ok((updated, claim))
            }
            Ok(stac::StacListing::Stopped) => {
                self.record_stac_success();
                let counted = stubs + listed.len();
                tracing::debug!(
                    "[{}] STAC listing stopped after {counted} cold items in the query window",
                    self.collection_id
                );
                Err(cold_stac_budget_exceeded(
                    &format!("at least {counted}"),
                    datetime.is_some(),
                ))
            }
            Ok(stac::StacListing::Cut(_)) => {
                // Every page read answered, and a client can reach this with
                // a window of its choosing: no failure of the STAC API.
                self.record_stac_success();
                claim.cut();
                Err(stac_listing_cut(datetime.is_some()))
            }
            Ok(stac::StacListing::Paused(progress, host)) => {
                match host {
                    stac::HostAnswer::Answered => self.record_stac_success(),
                    // The deadline comes before the page's own timeouts, so
                    // a host that stopped answering shows only here.
                    stac::HostAnswer::Stalled => self.record_stac_failure(),
                    stac::HostAnswer::Unknown => {}
                }
                tracing::debug!(
                    "[{}] STAC listing stopped at the query deadline after {} items; the next \
                     query over the window goes on from there",
                    self.collection_id,
                    progress.items().len()
                );
                claim.pause(progress);
                Err(DataServerError::DeadlineExceeded)
            }
            // The host refused a window a client shaped: no failure of the
            // STAC API either.
            Ok(stac::StacListing::Refused) => Err(stac::listing_refused()),
            Err(e) => {
                self.record_stac_listing_error(&e);
                Err(e)
            }
        }
    }

    /// Run an area query's `check` on its window's grid before the window's
    /// cold STAC items load (#1075). The query answers on the grid of the
    /// window's first entry. When that entry is loaded, it is checked at
    /// once and a refused query loads nothing. A stub's grid is unknown
    /// until it loads, so the first entry then loads alone, one round trip,
    /// and a refused query has loaded that one item. The grid of the loaded
    /// entry nearest it only decides whether that round trip is worth it:
    /// when it passes `check`, the first entry loads with the rest. Entries
    /// can differ in grid, so this estimate never refuses a query. The
    /// query's own checks still run after the loads.
    fn check_window(
        &self,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        check: WindowCheck<'_>,
    ) -> Result<(), DataServerError> {
        let (first, timesteps) = {
            let catalog = self.catalog.load();
            let window = filter_by_datetime(&catalog.entries, datetime);
            let Some(&(&first, entry)) = window.first() else {
                return Ok(());
            };
            if let Some(metadata) = entry.metadata() {
                return check(metadata, window.len());
            }
            if nearest_loaded_metadata(&catalog, first)
                .is_some_and(|estimate| check(estimate, window.len()).is_ok())
            {
                return Ok(());
            }
            (first, window.len())
        };
        ds_core::deadline::check()?;
        self.ensure_metadata(&first)?;
        let catalog = self.catalog.load();
        match catalog
            .entries
            .get(&first)
            .and_then(|entry| entry.metadata())
        {
            Some(metadata) => check(metadata, timesteps),
            None => Ok(()),
        }
    }

    /// Run the polling loop. Call this from a tokio::spawn task.
    /// The loop exits gracefully when `shutdown()` is called.
    ///
    /// On consecutive failures, the poll interval backs off exponentially
    /// (2×, 4×, 8×, up to 16× the base interval) to avoid hammering a
    /// failing remote. Resets to base interval on first success. A failure
    /// is a LIST or a read that failed ([`PollScan::faulted`]): a listing
    /// with no file in it keeps the interval, so a source that publishes
    /// late is caught up with on the next poll (#1584).
    ///
    /// A STAC engine's constructor read only the collection extent, so this
    /// loop's first poll is its startup scan (#1409): it runs before the
    /// first sleep, as other sources scan at construction, and nothing waits
    /// on it. A failure counts like any poll's.
    pub async fn poll_loop(&self) {
        let shutdown = &self.shutdown;
        self.poll_loop_with(move |delay| shutdown.sleep(delay))
            .await;
    }

    /// [`poll_loop`](Self::poll_loop), waiting each delay out with `sleep`,
    /// whose `false` ends the loop: the shutdown's interruptible sleep, or a
    /// test's that records the delays.
    async fn poll_loop_with<F, S>(&self, mut sleep: F)
    where
        F: FnMut(Duration) -> S,
        S: std::future::Future<Output = bool>,
    {
        if matches!(self.store_mode, StoreMode::RemoteStac { .. }) {
            if !self.shutdown.is_shutdown() {
                self.poll_cycle().await;
            }
        } else {
            // No poll has warmed what the startup scan catalogued: warm its
            // newest frames before the first sleep (#1004).
            self.prewarm_new_frames(&Catalog::empty()).await;
        }

        loop {
            let failures = self.consecutive_poll_failures.load(Ordering::Relaxed);
            // Per-iteration delay (backoff), so an interruptible sleep rather
            // than the fixed-cadence ticker the other engines use.
            if !sleep(poll_delay(self.poll_interval, failures)).await {
                break;
            }
            self.poll_cycle().await;
        }
        tracing::info!("[{}] Poll loop shutting down", self.collection_id);
    }

    /// Signal the polling loop to stop.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// One poll cycle: rescan, then preload metadata for the STAC items the
    /// scan discovered (#90), then pre-warm the tiles of the remote frames it
    /// discovered (#1004). The preload is a no-op for other sources, whose
    /// scan already parses every header; the pre-warm for local ones.
    async fn poll_cycle(&self) {
        self.listings.drop_expired();
        let previous = self.catalog.load_full();
        self.poll_once();
        self.preload_stac_metadata(&previous).await;
        self.prewarm_new_frames(&previous).await;
    }

    /// Read the encoded tiles of the newest remote frames absent from
    /// `previous`, or republished since it ([`Catalog::fresh_since`], #1055),
    /// into the tile cache (#1004), so the first view of a new frame decodes
    /// from memory instead of paying a storage round trip per meta-tile. At
    /// most `PREWARM_MAX_FRAMES` frames, within the per-frame cap of
    /// [`prewarm::frame_cap`] and `PREWARM_BUDGET`; runs on the poll runtime
    /// with bounded concurrency, see [`prewarm`].
    ///
    /// A collection no request has read within [`prewarm::read_window`]
    /// warms only the frame a view without a time shows, when it is one of
    /// them, and its tile cache keeps only that frame's tiles (#1318): an
    /// LRU never shrinks on its own, so frames merely left unwarmed would
    /// still fill it. The next poll after a read warms every new frame again.
    /// The engine counts as read when it starts, so the polls after a
    /// restart warm as before.
    /// Returns the paths of the frames it had tiles to fetch for.
    async fn prewarm_new_frames(&self, previous: &Catalog) -> Vec<PathBuf> {
        if matches!(self.store_mode, StoreMode::Local { .. }) || self.shutdown.is_shutdown() {
            return Vec::new();
        }
        let keep = self.keep.get().map_or(0, |keep| keep.bytes);
        let cap = prewarm::frame_cap(self.tile_cache.capacity(), keep);
        if cap == 0 {
            return Vec::new();
        }
        let window = prewarm::read_window(self.poll_interval);
        let newest_only = self.last_read.scope(window) == prewarm::Scope::Newest;
        let changed = self
            .prewarm_newest_only
            .swap(newest_only, Ordering::Relaxed)
            != newest_only;
        let plans: Vec<prewarm::FramePlan> = {
            let catalog = self.catalog.load_full();
            let newest = catalog.select_timestamp(None);
            if newest_only {
                let keep = newest
                    .and_then(|time| catalog.entries.get(&time))
                    .map(|entry| entry.path.as_path());
                let freed = self.tile_cache.keep_only(keep);
                if changed {
                    tracing::info!(
                        "[{}] No read in the last {} min: pre-warming only the newest frame, \
                         and the tile cache keeps only its tiles{}",
                        self.collection_id,
                        window.as_secs() / 60,
                        if freed > 0 {
                            format!(" ({} of other frames dropped)", format_bytes(freed))
                        } else {
                            String::new()
                        }
                    );
                } else if freed > 0 {
                    tracing::debug!(
                        "[{}] Unread: dropped {} of tiles other than the newest frame's",
                        self.collection_id,
                        format_bytes(freed)
                    );
                }
            } else if changed {
                tracing::info!(
                    "[{}] Read in the last {} min: pre-warming every new frame",
                    self.collection_id,
                    window.as_secs() / 60
                );
            }
            catalog
                .fresh_since(previous)
                .filter(|(time, _)| !newest_only || Some(**time) == newest)
                .filter_map(|(_, entry)| {
                    prewarm::plan_frame(
                        &entry.path,
                        entry.metadata()?,
                        entry.source()?,
                        self.band_index,
                        &self.tile_cache,
                        cap,
                    )
                })
                .take(PREWARM_MAX_FRAMES)
                .filter(|plan| !plan.is_empty())
                .collect()
        };
        if plans.is_empty() {
            return Vec::new();
        }
        let started = std::time::Instant::now();
        let outcome = prewarm::warm(&plans, &self.tile_cache, PREWARM_BUDGET, || {
            self.shutdown.is_shutdown()
        })
        .await;
        let capped = if outcome.capped_levels > 0 {
            format!(
                "; {} finest level(s) over the {} per-frame cap left to requests",
                outcome.capped_levels,
                format_bytes(cap as u64)
            )
        } else {
            String::new()
        };
        if outcome.reads > 0 {
            tracing::info!(
                "[{}] Pre-warmed {} new frame(s) for first views: {} tiles, {} in {} range reads, {} ms{}",
                self.collection_id,
                outcome.frames,
                outcome.tiles,
                format_bytes(outcome.bytes as u64),
                outcome.reads,
                started.elapsed().as_millis(),
                capped
            );
        }
        if outcome.failed > 0 || outcome.unfinished > 0 || outcome.busy > 0 {
            tracing::warn!(
                "[{}] Pre-warm left tiles to first views: {} range read(s) failed, {} cut off after {}s, \
                 {} skipped while requests held over half the decode budget{}",
                self.collection_id,
                outcome.failed,
                outcome.unfinished,
                PREWARM_BUDGET.as_secs(),
                outcome.busy,
                outcome
                    .first_error
                    .as_deref()
                    .map(|e| format!(" (first error: {e})"))
                    .unwrap_or_default()
            );
        }
        if outcome.deferred > 0 {
            tracing::debug!(
                "[{}] Pre-warm skipped {} range read(s): shutting down, or a read over half the decode budget",
                self.collection_id,
                outcome.deferred
            );
        }
        plans.iter().map(|plan| plan.path().to_path_buf()).collect()
    }

    fn poll_once(&self) {
        let current = self.catalog.load();
        match self.do_scan(&current) {
            Ok(scan) => self.install_scan(&current, scan),
            Err(e) => {
                let failures = self
                    .consecutive_poll_failures
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                if failures >= POLL_LINES_BEFORE_ERROR {
                    tracing::error!(
                        "[{}] Scan failed for {} consecutive cycles: {e}. Serving stale data.",
                        self.collection_id,
                        failures
                    );
                } else {
                    tracing::warn!(
                        "[{}] Scan failed (attempt {}), keeping old catalog: {e}",
                        self.collection_id,
                        failures
                    );
                }
            }
        }
    }

    /// Store the catalog a poll's scan built over `current`: unless it found
    /// no file where `current` held some, which keeps `current`. That counts
    /// a failure, which backs the next poll off, only when a LIST or a read
    /// failed on the way; a listing with no file in it is an empty poll,
    /// after which the next comes at the interval (#1584). Moves
    /// `content_version` for the timesteps it finds republished (#1055)
    /// after the store.
    fn install_scan(&self, current: &Catalog, scan: PollScan) {
        let PollScan {
            catalog: mut new_catalog,
            faulted,
            without_band: _,
        } = scan;
        let old_count = current.entries.len();

        // A load that finished during the scan stays loaded, for the same
        // object only (#1055).
        new_catalog.keep_loads_from(current);

        let count = new_catalog.entries.len();
        let total_bytes: u64 = new_catalog.entries.values().map(|e| e.file_size).sum();

        if count == 0 && old_count > 0 {
            if faulted {
                let failures = self
                    .consecutive_poll_failures
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                self.log_kept_catalog(old_count, failures, failures, true);
            } else {
                // The source answered: no back-off.
                self.consecutive_poll_failures.store(0, Ordering::Relaxed);
                let empty = self.consecutive_empty_polls.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(line) = empty_poll_line(empty) {
                    self.log_kept_catalog(old_count, empty, line, false);
                }
            }
            return;
        }

        self.consecutive_poll_failures.store(0, Ordering::Relaxed);
        self.consecutive_empty_polls.store(0, Ordering::Relaxed);
        let republished = new_catalog.republished_since(current);
        self.catalog.store(Arc::new(new_catalog));
        self.note_republished(&republished);
        // Rebuild the cached RasterInfo off the request path (#211).
        self.refresh_raster_info();
        // Stamp the poll age only when the scan found files: an
        // empty scan over a catalog that was already empty must not
        // reset it (#1007).
        if count > 0 {
            *self
                .catalog_updated_at
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Utc::now());
        }
        let (hits, misses) = self.tile_cache.stats();
        tracing::debug!(
            "[{}] Poll: {} files ({}), tile cache: {} hits / {} misses",
            self.collection_id,
            count,
            format_bytes(total_bytes),
            hits,
            misses
        );
    }

    /// Log a poll that found no file and kept the catalog's `old_count`
    /// files: the `consecutive`th of its run, logged as the run's `line`th
    /// line, an ERROR from the [`POLL_LINES_BEFORE_ERROR`]th.
    fn log_kept_catalog(&self, old_count: usize, consecutive: u32, line: u32, faulted: bool) {
        // A clean listing that found nothing is a source that has not
        // published, not a connection fault.
        let hint = if faulted {
            "Check data source connectivity and filename pattern."
        } else {
            "The listing succeeded: the source has published nothing in the time window."
        };
        if line >= POLL_LINES_BEFORE_ERROR {
            tracing::error!(
                "[{}] Poll returned 0 files for {} consecutive cycles (was {}). \
                 Data source may be permanently unavailable. Serving stale data.",
                self.collection_id,
                consecutive,
                old_count
            );
        } else {
            tracing::warn!(
                "[{}] Poll returned 0 files (was {}, {} consecutive). Keeping old catalog. {hint}",
                self.collection_id,
                old_count,
                consecutive
            );
        }
    }
}

impl ds_poll::PollLoop for GeoTiffEngine {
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

impl GeoTiffEngine {
    /// Core query: extract a time series of pixel values at a given (lat, lon).
    fn query_point(
        &self,
        lat: f64,
        lon: f64,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
    ) -> Result<QueryResult, DataServerError> {
        ds_core::edr_engine::select_parameters(parameters, &[self.parameter.as_str()])?;

        // Lazily load STAC stubs for the requested time range
        self.ensure_entries_loaded(datetime, None)?;

        let catalog = self.catalog.load();
        let entries = filter_by_datetime(&catalog.entries, datetime);

        if entries.is_empty() {
            return Err(DataServerError::LocationNotFound(
                "No data available for the requested coordinates/time range".into(),
            ));
        }

        let times: Vec<DateTime<Utc>> = entries.iter().map(|(timestamp, _)| **timestamp).collect();
        // An entry without metadata stays null.
        let mut values = vec![None; entries.len()];
        let frames = frames::frames(&entries);
        // The finest of the files read, so no file's values lose digits.
        let precision = frames
            .iter()
            .map(|frame| frame.metadata.value_precision())
            .max();
        let tile_cache = self.shared_request_tile_cache();
        let band_index = self.band_index;
        let undetect = self.undetect;

        // A few frames at a time (#1495), each checking the deadline before
        // its read (#18): a local read checks none of its own.
        let read = frames::read_frames(
            frames::position_frame_reads(&frames),
            frames,
            move |frame| {
                // The point's longitude in the source's own frame (#1442):
                // near a Lambert cone's central meridian, on a geographic
                // raster's columns.
                let gt = &frame.metadata.geo_transform;
                let Some((col, row)) = gt.world_to_pixel(area::source_longitude(gt, lon), lat)
                else {
                    return Ok(None);
                };
                match reader::read_pixel(
                    &frame.source,
                    &frame.metadata,
                    col,
                    row,
                    Some(&tile_cache),
                    &frame.path,
                    band_index,
                ) {
                    Ok(v) => Ok(v.filter(|&v| !frame.metadata.is_undetect(v, undetect))),
                    // Admission, the deadline, and a store that kept
                    // refusing the read (`Unavailable`, #1523) fail the
                    // query: a 503 or 504, never a null with 200.
                    Err(e) if e.class().is_transient() => Err(e),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to read pixel from {}: {e}",
                            catalog::shown_path(&frame.path)
                        );
                        Ok(None)
                    }
                }
            },
            |index, value| values[index] = value,
        );
        // However the reads ended, and before an error is returned.
        self.note_frames_health(&entries);
        read?;

        let domain = DomainDescription::PointSeries {
            x: lon,
            y: lat,
            t: times,
            z: None,
        };

        let mut param_descs = HashMap::new();
        param_descs.insert(
            self.parameter.clone(),
            ParameterDescription {
                label: self.parameter.replace('_', " "),
                unit: self.unit.clone(),
                observed_property: self.parameter.clone(),
                standard_name: None,
            },
        );

        let mut ranges = HashMap::new();
        ranges.insert(
            self.parameter.clone(),
            NdArray {
                shape: vec![values.len()],
                axis_names: vec!["t".to_string()],
                values,
                precision: precision.unwrap_or_default(),
            },
        );

        Ok(QueryResult {
            domain,
            parameters: param_descs,
            ranges,
        })
    }

    /// Area query over a bounding box, unmasked: see [`Self::query_grid`].
    #[cfg(test)]
    fn query_bbox(
        &self,
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
    ) -> Result<QueryResult, DataServerError> {
        let bbox = ds_core::feature::Bbox {
            west,
            south,
            east,
            north,
        };
        self.query_grid(&bbox, None, datetime, parameters)
    }

    /// Area query: the values of every matching timestep on the grid
    /// [`area::AreaGrid`] gives `bbox`, masked by `polygon` when given, after
    /// the budgets on that grid and before any file is read.
    fn query_grid(
        &self,
        bbox: &ds_core::feature::Bbox,
        polygon: Option<&ds_core::feature::QueryPolygon>,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
    ) -> Result<QueryResult, DataServerError> {
        ds_core::edr_engine::select_parameters(parameters, &[self.parameter.as_str()])?;

        // Lazily load STAC stubs for the requested time range. `query_area`
        // already did, with its checks on the window's grid first (#1075).
        self.ensure_entries_loaded(datetime, None)?;

        let catalog = self.catalog.load();
        let entries = filter_by_datetime(&catalog.entries, datetime);

        if entries.is_empty() {
            return Err(DataServerError::LocationNotFound(
                "No data available for the requested time range".into(),
            ));
        }

        // The first entry's grid is the answer's; every entry is read over
        // the same pixel window. The shared budgets (#673) count EVERY
        // matching timestep, before the `timesteps × ny × nx` result is
        // allocated or a file read (#858). The answer stays at native
        // resolution, like GRIB: no `fit_grid` coarsening, so an
        // over-budget area is the 400.
        let first_entry = entries[0].1;
        let first_metadata = first_entry
            .metadata()
            .ok_or_else(|| DataServerError::Engine("First entry has no metadata loaded".into()))?;
        // A geographic source answers its native windows, two across a
        // global raster's seam (#1442); a projected one its regular CRS84
        // grid (#1435), each cell sampled from the native window
        // (`area::AreaRead`).
        let plan = area::AreaGrid::new(&first_metadata.geo_transform, bbox)?.plan(
            polygon,
            entries.len(),
            &self.collection_id,
        )?;
        let (nx, ny) = (plan.x.len(), plan.y.len());

        let times: Vec<DateTime<Utc>> = entries.iter().map(|(timestamp, _)| **timestamp).collect();
        // `[t][y][x]`; an entry without metadata, or a file that cannot be
        // read, stays a timestep of nulls.
        let cells = nx * ny;
        let mut all_values = vec![None; entries.len() * cells];
        let frames = frames::frames(&entries);
        // The finest of the files read, so no file's values lose digits.
        let precision = frames
            .iter()
            .map(|frame| frame.metadata.value_precision())
            .max();
        let tile_cache = self.shared_request_tile_cache();
        let band_index = self.band_index;
        let undetect = self.undetect;
        let plan = Arc::new(plan);
        let frame_plan = Arc::clone(&plan);

        // One frame at a time, its tiles on the shared tile-fetch pool
        // (#1495), and as in `query_point` no further file past the
        // deadline (#18).
        let read = frames::read_frames(
            frames::AREA_FRAME_READS,
            frames,
            move |frame| {
                let plan = &frame_plan;
                // Each window in turn: two where a global raster's seam
                // lies inside the bbox (#1442).
                let reads = plan
                    .windows()
                    .iter()
                    .map(|&(col_start, row_start, col_end, row_end)| {
                        reader::read_bbox(
                            &frame.source,
                            &frame.metadata,
                            col_start,
                            row_start,
                            col_end,
                            row_end,
                            Some(&tile_cache),
                            &frame.path,
                            band_index,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>();
                match reads {
                    Ok(reads) => {
                        let mut cells = plan.cells(reads);
                        if undetect.is_some() {
                            for cell in &mut cells {
                                *cell = cell.filter(|&v| !frame.metadata.is_undetect(v, undetect));
                            }
                        }
                        Ok(Some(cells))
                    }
                    Err(e) if is_unreadable_file(&e) => {
                        tracing::warn!(
                            "Failed to read bbox from {}: {e}",
                            catalog::shown_path(&frame.path)
                        );
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            },
            |index, values| {
                if let Some(values) = values {
                    let step = &mut all_values[index * cells..(index + 1) * cells];
                    for (cell, value) in step.iter_mut().zip(values) {
                        *cell = value;
                    }
                }
            },
        );
        // However the reads ended, and before an error is returned.
        self.note_frames_health(&entries);
        read?;

        if let Some(polygon) = polygon {
            mask_area(&mut all_values, &plan, polygon);
        }

        // Every entry has the time its filename or STAC item states, so the
        // steps served are always on a `t` axis, one step included (#1412):
        // `[t, y, x]` however many match.
        let domain = DomainDescription::Grid {
            x: plan.x.clone(),
            y: plan.y.clone(),
            t: Some(times),
            z: None,
            coarsened: None,
        };
        let shape = vec![entries.len(), ny, nx];
        let axis_names = vec!["t".to_string(), "y".to_string(), "x".to_string()];

        let mut param_descs = HashMap::new();
        param_descs.insert(
            self.parameter.clone(),
            ParameterDescription {
                label: self.parameter.replace('_', " "),
                unit: self.unit.clone(),
                observed_property: self.parameter.clone(),
                standard_name: None,
            },
        );

        let mut ranges = HashMap::new();
        ranges.insert(
            self.parameter.clone(),
            NdArray {
                shape,
                axis_names,
                values: all_values,
                precision: precision.unwrap_or_default(),
            },
        );

        Ok(QueryResult {
            domain,
            parameters: param_descs,
            ranges,
        })
    }
}

/// Null an area's cells outside `polygon`, every timestep's (`values` is
/// `[t][y][x]`). A projected source's regular CRS84 grid takes the shared
/// mask over its cell centres, as the other gridded engines' grids do
/// (#1435); a geographic source's native window masks each pixel by its
/// centre, as it always did.
fn mask_area(
    values: &mut [Option<f64>],
    plan: &area::AreaPlan,
    polygon: &ds_core::feature::QueryPolygon,
) {
    let inside: Vec<bool> = match &plan.read {
        // A geographic source's cells are its pixels, each in when its
        // centre is: the axes are those centres, `x` on past 180° across
        // the antimeridian. A centre on ±180° is in by either name.
        area::AreaRead::Native(_) => {
            let contains = |lon: f64, lat: f64| {
                let lon = crs84_lon(lon);
                polygon.contains(lon, lat) || (lon.abs() == 180.0 && polygon.contains(-lon, lat))
            };
            let cells = plan
                .y
                .iter()
                .flat_map(|&lat| plan.x.iter().map(move |&lon| (lon, lat)));
            cells.map(|(lon, lat)| contains(lon, lat)).collect()
        }
        area::AreaRead::Sampled { .. } => polygon.mask_cells(&plan.x, &plan.y),
    };
    for (i, value) in values.iter_mut().enumerate() {
        if !inside[i % inside.len()] {
            *value = None;
        }
    }
}

/// What a STAC metadata load answers for a HEAD or header read that failed
/// (#1025), as a tile read answers its own (#1051): a host that answered
/// 429, 502, 503 or 504 stays `Unavailable` (#1523), the 503
/// `SourceUnavailable` with `Retry-After: 10`; any other failure is
/// `ResourceExhausted`, the 503 `ServerBusy`.
fn failed_asset_read(e: DataServerError) -> DataServerError {
    match e {
        DataServerError::Unavailable(_) => e,
        _ => DataServerError::ResourceExhausted,
    }
}

/// Whether an EDR area read error means the file itself could not be read
/// (a local open, decode or I/O failure, an invalid remote tile layout),
/// which the query answers as a timestep of nulls. Every other error belongs
/// to the request and fails it (#858): admission and deadline (503/504),
/// and client errors such as `QueryTooLarge` / `InvalidParameter` (400) —
/// never nulls with HTTP 200. A remote tile fetch that still fails after its
/// retries arrives here as `Unavailable` (a store that kept answering 429,
/// 502, 503 or 504, #1523) or `ResourceExhausted`, so it is a 503 as on the
/// map path, not nulls; remote bytes that do not decode are already nulls in
/// the grid (#1051).
fn is_unreadable_file(e: &DataServerError) -> bool {
    matches!(
        e,
        DataServerError::Engine(_) | DataServerError::Storage(_) | DataServerError::Io(_)
    )
}

/// Filter catalog entries by an optional datetime range.
/// Returns references to matching (timestamp, entry) pairs, without the
/// entries whose object a tile read found gone (#1074).
fn filter_by_datetime(
    entries: &BTreeMap<DateTime<Utc>, catalog::FileEntry>,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<(&DateTime<Utc>, &catalog::FileEntry)> {
    let live = |(_, entry): &(&DateTime<Utc>, &catalog::FileEntry)| !entry.is_gone();
    match datetime {
        Some((start, end)) => entries.range(start..=end).filter(live).collect(),
        None => entries.iter().filter(live).collect(),
    }
}

/// Map a parsed [`Crs`](ds_core::geo::Crs) to the engine's native-CRS label
/// (stored in `RasterInfo.native_crs`, surfaced as OGC `storageCrs`).
///
/// Projected variants only claim a specific EPSG code when their parameters
/// match a grid with a stable code (TM35FIN → EPSG:3067, ETRS89-LAEA Europe →
/// EPSG:3035) on its earth figure, GRS 1980, or WGS 84 within the 0.1 mm
/// between them (#1192); any other zone, or the same parameters on a sphere
/// or another ellipsoid, gets a generic label so the API layer omits
/// `storageCrs` rather than asserting a wrong code. WGS84 maps to `"CRS:84"`
/// (lon-first), not `"EPSG:4326"` (lat-first), to match the engine's internal
/// axis order. Rotated lat/lon has no standard EPSG code.
fn crs_label(crs: &ds_core::geo::Crs) -> String {
    // Parameter tolerances: angles compared in radians, offsets in metres.
    const ANG: f64 = 1e-9;
    const OFF: f64 = 1e-3;
    match crs {
        ds_core::geo::Crs::Wgs84 => "CRS:84".to_string(),
        ds_core::geo::Crs::TransverseMercator {
            lat0,
            lon0,
            k0,
            false_e,
            false_n,
            figure,
        } => {
            let is_tm35fin = figure.is_wgs84_like()
                && lat0.abs() < ANG
                && (lon0 - 27.0_f64.to_radians()).abs() < ANG
                && (k0 - 0.9996).abs() < 1e-9
                && (false_e - 500_000.0).abs() < OFF
                && false_n.abs() < OFF;
            if is_tm35fin {
                "EPSG:3067".to_string()
            } else {
                "TM".to_string()
            }
        }
        ds_core::geo::Crs::LambertAzimuthalEqualArea {
            lat0,
            lon0,
            false_e,
            false_n,
            figure,
        } => {
            let is_etrs89_laea = figure.is_wgs84_like()
                && (lat0 - 52.0_f64.to_radians()).abs() < ANG
                && (lon0 - 10.0_f64.to_radians()).abs() < ANG
                && (false_e - 4_321_000.0).abs() < OFF
                && (false_n - 3_210_000.0).abs() < OFF;
            if is_etrs89_laea {
                "EPSG:3035".to_string()
            } else {
                "LAEA".to_string()
            }
        }
        // No stable EPSG code for arbitrary LCC/Stereographic params; use the
        // same descriptive labels as engine-odim so native_crs_uri (the single
        // storageCrs source of truth) treats both engines identically.
        ds_core::geo::Crs::LambertConformalConic { .. } => "LCC".to_string(),
        ds_core::geo::Crs::Stereographic { .. } => "stere".to_string(),
        // Rotated lat/lon is NOT EPSG:4326 — it has no standard EPSG code.
        ds_core::geo::Crs::RotatedLatLon { .. } => "rotated_ll".to_string(),
        ds_core::geo::Crs::Geostationary { .. } => "geos".to_string(),
        ds_core::geo::Crs::WebMercator => "EPSG:3857".to_string(),
    }
}

/// A map request's output CRS for a log line: its code, and for a projected
/// one its request rectangle in metres (the logged `bbox` is the WGS84 read
/// envelope).
fn output_crs_label(output_crs: &ds_core::map_engine::OutputCrs) -> String {
    use ds_core::map_engine::OutputCrs;
    match output_crs {
        OutputCrs::Wgs84 => "CRS:84".to_string(),
        OutputCrs::WebMercator => "EPSG:3857".to_string(),
        OutputCrs::Projected { crs, bbox } => format!("{} {bbox:?}", crs_label(crs)),
    }
}

#[cfg(test)]
thread_local! {
    /// Source-pixel projections made by this thread's map renders, so a
    /// test can pin what a render costs (#1129).
    static SOURCE_PROJECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl ds_core::map_engine::MapEngine for GeoTiffEngine {
    #[allow(clippy::too_many_arguments)]
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &ds_core::map_engine::OutputCrs,
        parameter: Option<&str>,
        z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<ds_core::map_engine::RasterTile, DataServerError> {
        let _ = (parameter, z); // GeoTIFF engine serves a single 2-D band per collection
                                // For STAC: ensure we have items around the requested time
        if let StoreMode::RemoteStac { ref client, .. } = self.store_mode {
            let catalog = self.catalog.load();
            let need_fetch = if let Some(t) = time {
                // Check if we have any entry near this time
                catalog.entries.range(..=t).next_back().is_none()
                    && catalog.entries.iter().next().is_none()
            } else {
                catalog.entries.is_empty()
            };
            if need_fetch {
                drop(catalog);
                // The breaker guards the listing: a frame the catalog holds
                // renders while it is open.
                self.check_stac_circuit_breaker()?;
                let now = time.unwrap_or_else(Utc::now);
                let range = (
                    now - chrono::Duration::hours(1),
                    now + chrono::Duration::minutes(5),
                );
                let current = self.catalog.load();
                let listing = client.fetch_items_until(Some(range), None, |_| false);
                // A request the host refused says nothing of its health.
                let refused = matches!(listing, Ok(stac::StacListing::Refused));
                match listing.and_then(|listing| {
                    catalog::merge_range_listing(listing, &current, range, &self.collection_id)
                }) {
                    Ok(updated) => {
                        self.record_stac_success();
                        self.store_stac_catalog(updated);
                    }
                    Err(e) => {
                        if !refused {
                            self.record_stac_listing_error(&e);
                        }
                        return Err(e);
                    }
                }
            }
        }

        // Find the target timestamp first, then ensure it's loaded. The
        // selection lives on Catalog so resolve_time (the cache-key
        // authority, #507) shares it verbatim. It finds none only in a
        // catalog without a live file, before the first file or after every
        // one went gone (#1074): a not-found with its message (404 in Maps
        // and Tiles), never an opaque engine failure (500, #1136).
        let target_timestamp = self.catalog.load().select_timestamp(time).ok_or_else(|| {
            DataServerError::LocationNotFound("No data available for this collection".into())
        })?;

        // Lazily load STAC stub if needed
        self.ensure_metadata(&target_timestamp)?;

        let catalog = self.catalog.load();
        let (_timestamp, entry) = catalog
            .entries
            .get_key_value(&target_timestamp)
            .ok_or_else(|| DataServerError::Engine("Entry disappeared after loading".into()))?;

        // A box across the antimeridian comes either way, `west > east`
        // or unwrapped with `east` past 180° as OGC API Maps and the WMS
        // meta-tiling pass it (#828): unwrapped from here on, so the
        // output's longitudes run east from `west` (#1540).
        let bbox = {
            let [west, south, east, north] = bbox;
            let east = if west > east { east + 360.0 } else { east };
            [west, south, east, north]
        };
        let total_pixels = (width as usize) * (height as usize);

        // A STAC item whose asset its load found gone (#1119) has nothing to
        // read. This request draws nodata, as one whose tile read finds the
        // object gone does (#1074); the item has left every accessor, so
        // later requests select another timestep.
        if entry.is_gone() && !entry.is_loaded() {
            return Ok(ds_core::map_engine::RasterTile {
                width,
                height,
                values: ds_core::map_engine::RasterValues::F64(vec![None; total_pixels]),
            });
        }
        let metadata = entry
            .metadata()
            .ok_or_else(|| DataServerError::Engine("Entry metadata not loaded".into()))?;
        let source = entry
            .source()
            .ok_or_else(|| DataServerError::Engine("Entry source not loaded".into()))?;
        // However the read below ends, act on what it learned about the
        // object (#1074).
        let _health = HealthNote {
            engine: self,
            timestamp: target_timestamp,
            entry,
        };

        // Domain guard against "ghost" echoes. The coarse projection grid
        // only approximates the output→source mapping; at low zoom / extreme
        // viewports (e.g. a whole-world Web Mercator view whose pixels wrap
        // past ±180° or reach the poles) it — and the source projection's own
        // out-of-domain forward — can map a far-away output pixel onto a valid
        // source pixel, painting the radar far from where it belongs (ghosts
        // in the Arctic/Antarctic, smear north of the data). An output pixel
        // may only carry data if its TRUE geography lies within the source's
        // footprint, so bound, in output-pixel space, the window the footprint
        // can occupy and treat everything outside it as nodata. Computed once
        // from the source's WGS84 envelope (no per-pixel projection).
        //
        // A footprint wholly off the image leaves nothing to draw, so answer
        // before choosing a level: no source read and no projection grid
        // (#1129). Far from its meridian a projected source's forward can
        // fold back onto the raster (the TM series past ±180°), so such a
        // tile would otherwise steer `select_overview`, decode that level
        // and refine a grid to its cell cap, all for pixels the guard then
        // empties. Every level shares the full-resolution extent, so its
        // envelope serves whichever level is read. The envelope reaches a
        // pole the grid holds and runs on past 180° across the
        // antimeridian (`GeoTransform::footprint_envelope`, #1194), and is
        // moved by whole turns to the view, every copy of it the view
        // meets (`map_read::footprint_window`, #1540); with none, every
        // pixel may draw.
        let footprint = match metadata.geo_transform.footprint_envelope() {
            Some(envelope) => map_read::footprint_window(output_crs, bbox, envelope, width, height),
            None => (width > 0 && height > 0).then(|| (0, width - 1, 0, height - 1)),
        };
        let Some(footprint) = footprint else {
            return Ok(ds_core::map_engine::RasterTile {
                width,
                height,
                values: ds_core::map_engine::RasterValues::F64(vec![None; total_pixels]),
            });
        };

        // A render whose deadline passed, during a STAC load it finished for
        // the retry or meanwhile, builds no grid and decodes nothing (#18):
        // its answer is gone. A local read checks no deadline of its own.
        ds_core::deadline::check()?;

        // Select the best overview level for the output resolution.
        // This avoids reading millions of full-resolution pixels for zoomed-out views.
        // If no overview matches but full res is too large, force the smallest overview.
        // Each level counts the pixels of the windows a render of it reads,
        // in the raster's own longitude frame (#1540): two across its seam.
        let level_pixels =
            |gt: &ds_core::geo::GeoTransform| map_read::MapRead::new(gt, bbox).dims();
        let overview = metadata
            .select_overview_by(width, height, level_pixels)
            .or_else(|| {
                // select_overview_by returned None, which now means one of: no
                // overviews exist; full resolution already fits the output; or
                // the output exceeds the biggest overview by more than the
                // bounded-upscale factor (i.e. it is at/near native resolution).
                // In the last two cases we'd read full resolution — but if that
                // would blow the MAX_MAP_PIXELS decode budget we must fall back
                // to an overview regardless of the upscale bound: the hard pixel
                // cap overrides the soft 2× quality preference (an over-cap
                // upscale is still logged by the `Using overview …` debug below).
                // Pick the finest overview that fits under the limit.
                if let Some((cols, rows)) = level_pixels(&metadata.geo_transform) {
                    let full_pixels = (cols as usize) * (rows as usize);
                    if full_pixels > reader::max_map_pixels() {
                        // Pick the finest overview that fits under the limit.
                        // Overviews are sorted finest-first, so iterate in order
                        // and take the first that fits — the highest quality
                        // within the pixel budget.
                        for ov in &metadata.overviews {
                            let ov_gt = metadata.overview_geo_transform(ov);
                            if let Some((ov_cols, ov_rows)) = level_pixels(&ov_gt) {
                                let ov_pixels = (ov_cols as usize) * (ov_rows as usize);
                                if ov_pixels <= reader::max_map_pixels() {
                                    return Some(ov);
                                }
                            }
                        }
                        // Even the coarsest overview exceeds the limit — use it
                        // anyway as the smallest available source.
                        metadata.overviews.last()
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
        let gt = if let Some(ov) = overview {
            tracing::debug!(
                "Using overview {}x{} (IFD {}) for {}x{} output",
                ov.width,
                ov.height,
                ov.ifd_index,
                width,
                height
            );
            metadata.overview_geo_transform(ov)
        } else {
            metadata.geo_transform.clone()
        };

        // The windows of the selected level, in the raster's own longitude
        // frame (#1540): one, or two across a geographic raster's seam.
        let read = map_read::MapRead::new(&gt, bbox);

        let values = if read.windows().is_empty() {
            // Bbox doesn't intersect raster at all — all nodata
            ds_core::map_engine::RasterValues::F64(vec![None; total_pixels])
        } else {
            for &(col_start, row_start, col_end, row_end) in read.windows() {
                tracing::debug!(
                    "Reading source pixels: cols {}..{} ({}), rows {}..{} ({}), total {} px",
                    col_start,
                    col_end,
                    col_end - col_start,
                    row_start,
                    row_end,
                    row_end - row_start,
                    ((col_end - col_start) as usize) * ((row_end - row_start) as usize)
                );
            }

            // Map output pixels to source pixels through a coarse projection
            // grid instead of projecting every pixel: the CRS forward transform
            // dominates render CPU for projected sources. The output→world axis
            // mapping (linear lon/lat, Mercator Y, or a projected output CRS) is
            // the shared `OutputCrs::project_node`, so EPSG:3067/3035 output is
            // handled here without per-engine axis math (#160). Only the
            // footprint's pixels are read, so only their error counts:
            // outside it the forward folds and refining for it never
            // converges (#1110, #1129). A node's longitude goes to the
            // source as `MapRead::source_pixel` takes it (#1540).
            let grid = ds_core::resample::ProjectionGrid::build_2d_within_quiet(
                width,
                height,
                footprint,
                gt.width,
                gt.height,
                |fx, fy| output_crs.project_node(bbox, fx, fy),
                |lon, lat| {
                    #[cfg(test)]
                    SOURCE_PROJECTIONS.with(|n| n.set(n.get() + 1));
                    read.source_pixel(&gt, lon, lat)
                },
            );
            if let Some(error_px) = grid.capped_error() {
                tracing::warn!(
                    collection = %self.collection_id,
                    ?bbox,
                    width,
                    height,
                    crs = %output_crs_label(output_crs),
                    source_level = ?(gt.width, gt.height),
                    error_px,
                    "Projection grid hit its cell cap over the interpolation budget; \
                     this render may be slightly misregistered"
                );
            }
            // Each read holds the cap itself; two across the seam hold it
            // together.
            if overview.is_none() && read.windows().len() > 1 {
                reader::check_map_pixels(read.pixels())?;
            }

            // Native u8 fast path (#206): keep raw bytes end to end — window
            // read, nearest resample, and (in ds-render) a 256-entry-LUT
            // colorize — instead of boxing every sample to a 16-byte
            // `Option<f64>`. `read_bbox_u8` gates itself (local source,
            // u8 chunks, integer u8 nodata) and returns `None` to fall back;
            // both branches render pixel-identically by construction.
            let reserve =
                |bytes: usize| reader::reserve_map_windows(read.pixels(), total_pixels, bytes);
            let permit = reserve(1)?;
            let mut native = Vec::with_capacity(read.windows().len());
            for &(col_start, row_start, col_end, row_end) in read.windows() {
                match reader::read_bbox_u8(
                    source,
                    metadata,
                    overview,
                    col_start,
                    row_start,
                    col_end,
                    row_end,
                    self.band_index,
                )? {
                    Some(window) => native.push(window),
                    None => break,
                }
            }
            if native.len() == read.windows().len() {
                let nodata = native[0].nodata;
                let windows: Vec<_> = read
                    .windows()
                    .iter()
                    .zip(&native)
                    .map(|(&window, read)| map_read::ReadWindow::new(window, &read.data))
                    .collect();
                let mut data = Vec::with_capacity(total_pixels);
                resample_nearest(
                    &grid,
                    width,
                    height,
                    &windows,
                    read.col_period(),
                    nodata,
                    |byte| byte,
                    footprint,
                    &mut data,
                );
                ds_core::map_engine::RasterValues::U8 {
                    data,
                    nodata: Some(nodata),
                    gain: metadata.scale.unwrap_or(1.0),
                    offset: metadata.offset.unwrap_or(0.0),
                }
            } else {
                // Boxed fallback: read from overview or full resolution.
                drop((native, permit));
                let _permit = reserve(std::mem::size_of::<f64>())?;
                let tile_cache = self.request_tile_cache();
                let mut reads = Vec::with_capacity(read.windows().len());
                for &(col_start, row_start, col_end, row_end) in read.windows() {
                    reads.push(if let Some(ov) = overview {
                        reader::read_bbox_overview(
                            source,
                            metadata,
                            ov,
                            col_start,
                            row_start,
                            col_end,
                            row_end,
                            Some(tile_cache),
                            &entry.path,
                            self.band_index,
                        )
                    } else {
                        reader::read_bbox_map(
                            source,
                            metadata,
                            col_start,
                            row_start,
                            col_end,
                            row_end,
                            Some(tile_cache),
                            &entry.path,
                            self.band_index,
                        )
                    }?);
                }
                let windows: Vec<_> = read
                    .windows()
                    .iter()
                    .zip(&reads)
                    .map(|(&window, pixels)| map_read::ReadWindow::new(window, pixels))
                    .collect();
                let mut values = Vec::with_capacity(total_pixels);
                resample_nearest(
                    &grid,
                    width,
                    height,
                    &windows,
                    read.col_period(),
                    None,
                    |value: f64| (!value.is_nan()).then_some(value),
                    footprint,
                    &mut values,
                );
                ds_core::map_engine::RasterValues::F64(values)
            }
        };

        Ok(ds_core::map_engine::RasterTile {
            width,
            height,
            values,
        })
    }

    fn raster_info(&self) -> ds_core::map_engine::RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    /// O(1): the snapshot rebuilt at the last catalog swap
    /// (`refresh_raster_info`), shared rather than cloned. No per-request
    /// CRS scan, timestamp `Vec` copy, or STAC metadata fetch on the request
    /// path (#211).
    fn raster_info_shared(&self) -> Arc<ds_core::map_engine::RasterInfo> {
        self.raster_info.load_full()
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The cache-key authority (#507): the exact timestep get_raster_tile
        // will render, via the SAME Catalog::select_timestamp the render
        // path uses. Snapshot-only — no STAC on-demand fetch here (this
        // runs before the cache lookup on the hot path). An empty catalog
        // falls back to the requested time: the render will error and cache
        // nothing, so the key value is moot.
        self.catalog.load().select_timestamp(time).or(time)
    }

    fn content_version(&self) -> u64 {
        // 0 until a timestep dropped because its object was gone holds a new
        // object (#1074), or a poll finds a catalogued timestep holding
        // another object (#1055). Renders cached under that timestep before
        // may show the gap the dropping request drew, the timestep the time
        // snapped to while it was gone, or the object it replaced. Both
        // counters only grow, so their sum moves whenever either does.
        self.gone
            .version()
            .wrapping_add(self.republished.load(Ordering::SeqCst))
    }
}

/// Calls [`GeoTiffEngine::note_object_health`] when dropped, so a map render
/// acts on what its read learned about the object however the read ended.
struct HealthNote<'a> {
    engine: &'a GeoTiffEngine,
    timestamp: DateTime<Utc>,
    entry: &'a catalog::FileEntry,
}

impl Drop for HealthNote<'_> {
    fn drop(&mut self) {
        self.engine.note_object_health(&self.timestamp, self.entry);
    }
}

/// Nearest-neighbour resample of source windows into the output grid,
/// generic over the sample representation (`Option<f64>` boxed path, raw
/// `u8` native path — #206). Byte-for-byte the same mapping in both: out-of
/// -footprint, non-finite-grid, and out-of-window pixels get `fill` (the
/// nodata representation of `U`), everything else copies the enclosing
/// source sample of the window holding it, as `value` gives it. With `col_period`, a
/// geographic level's columns per turn, a column no window holds as the
/// grid gives it takes the one a whole number of turns on that a window
/// holds (`map_read`, #1540): the raster's own frame.
///
/// One window without `col_period`, every render inside the raster's frame,
/// takes the loop it took before #1540: a lookup through the windows and a
/// turn per pixel cost the byte path 5–12 %.
#[allow(clippy::too_many_arguments)]
fn resample_nearest<T: Copy, U: Copy>(
    grid: &ds_core::resample::ProjectionGrid,
    width: u32,
    height: u32,
    windows: &[map_read::ReadWindow<'_, T>],
    col_period: Option<f64>,
    fill: U,
    value: impl Fn(T) -> U,
    (px_lo, px_hi, py_lo, py_hi): (u32, u32, u32, u32),
    out: &mut Vec<U>,
) {
    let columns = width as usize;
    // The columns of the footprint, empty when it lies off the image.
    let lo = (px_lo as usize).min(columns);
    let hi = (px_hi as usize).saturating_add(1).clamp(lo, columns);
    let mut positions = vec![(0.0, 0.0); hi - lo];
    for oy in 0..height {
        let row_end = out.len() + columns;
        if oy >= py_lo && oy <= py_hi {
            out.resize(out.len() + lo, fill);
            grid.sample_row(oy, lo as u32, &mut positions);
            if let ([window], None) = (windows, col_period) {
                // The window's fields in locals, as the loop had them before.
                let [col_start, row_start, col_end, row_end] = window.bounds;
                let (first_col, first_row) = window.start;
                let (pixels, columns) = (window.pixels, window.columns);
                out.extend(positions.iter().map(|&(col, row)| {
                    // The bounds are whole numbers, so these compare as the
                    // floored position does, and inside them truncating is
                    // the floor. A non-finite position is in no window.
                    if col >= col_start && col < col_end && row >= row_start && row < row_end {
                        let idx = (row as usize - first_row) * columns + (col as usize - first_col);
                        pixels.get(idx).map_or(fill, |&pixel| value(pixel))
                    } else {
                        fill
                    }
                }));
            } else {
                out.extend(positions.iter().map(|&(col_f, row_f)| {
                    if !col_f.is_finite() || !row_f.is_finite() {
                        return fill;
                    }
                    let row = row_f.floor();
                    windows
                        .iter()
                        .find_map(|window| window.at(col_f.floor(), row))
                        .or_else(|| {
                            let period = col_period?;
                            windows.iter().find_map(|window| {
                                window.at(window.turned(col_f, period).floor(), row)
                            })
                        })
                        .flatten()
                        .map_or(fill, &value)
                }));
            }
        }
        out.resize(row_end, fill);
    }
}

impl EdrEngine for GeoTiffEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }

    fn query_location(
        &self,
        _location_id: &str,
        _datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        Err(DataServerError::InvalidParameter(
            "GeoTIFF engine does not support named location queries. \
             Use the position query endpoint instead (e.g., /position?coords=POINT(lon lat))."
                .into(),
        ))
    }

    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let (lat, lon) = parse_coords(coords)?;
        Ok(CoverageResponse::Single(
            self.query_point(lat, lon, datetime, parameters)?,
        ))
    }

    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let polygon = ds_core::feature::parse_area_coords(coords)?;
        ds_core::edr_engine::select_parameters(parameters, &[self.parameter.as_str()])?;

        // On a STAC source, the checks in `query_grid` that need the
        // window's grid run before its cold items load, in the same order
        // (#1075): the bbox must meet the grid, then the budgets of
        // `AreaGrid::plan` on the answer's cells and the native window.
        let check = |metadata: &reader::TiffMetadata, timesteps: usize| {
            area::AreaGrid::new(&metadata.geo_transform, &polygon.bbox)?
                .plan(Some(&polygon), timesteps, &self.collection_id)
                .map(drop)
        };
        self.ensure_entries_loaded(datetime, Some(&check))?;

        // The mask tests every cell of the answer against every ring vertex:
        // the shared mask budget the other gridded engines apply (#889),
        // checked with the others before `query_grid` reads a file.
        let result = self.query_grid(&polygon.bbox, Some(&polygon), datetime, parameters)?;
        Ok(CoverageResponse::Single(result))
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec![
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
        ]
    }

    fn get_parameters(&self) -> Vec<String> {
        vec![self.parameter.clone()]
    }

    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        Arc::clone(&self.descriptions)
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.catalog.load().temporal_extent
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.catalog.load().spatial_extent
    }
}

/// Validate GeoTIFF config for common mistakes that would otherwise cause
/// confusing runtime behavior.
fn validate_config(
    collection_id: &str,
    data_path: Option<&str>,
    config: &GeoTiffConfig,
) -> Result<(), DataServerError> {
    // endpoint and bucket must both be set or both absent
    match (&config.endpoint, &config.bucket) {
        (Some(_), None) => {
            return Err(DataServerError::Engine(format!(
                "[{collection_id}] 'endpoint' is set but 'bucket' is missing — both are required for S3 access"
            )));
        }
        (None, Some(_)) => {
            return Err(DataServerError::Engine(format!(
                "[{collection_id}] 'bucket' is set but 'endpoint' is missing — both are required for S3 access"
            )));
        }
        _ => {}
    }

    // stac_url is mutually exclusive with data_path and endpoint+bucket
    if config.stac_url.is_some() {
        if data_path.is_some() {
            return Err(DataServerError::Engine(format!(
                "[{collection_id}] 'stac_url' and 'data_path' are mutually exclusive"
            )));
        }
        if config.endpoint.is_some() {
            return Err(DataServerError::Engine(format!(
                "[{collection_id}] 'stac_url' and 'endpoint+bucket' are mutually exclusive"
            )));
        }
        // stac_asset_allowlist is required for SSRF protection
        match &config.stac_asset_allowlist {
            None => {
                return Err(DataServerError::Engine(format!(
                    "[{collection_id}] 'stac_asset_allowlist' is required when 'stac_url' is set (SSRF protection)"
                )));
            }
            Some(list) if list.is_empty() => {
                return Err(DataServerError::Engine(format!(
                    "[{collection_id}] 'stac_asset_allowlist' must not be empty"
                )));
            }
            _ => {}
        }
    }

    // Warn if both endpoint+bucket and data_path are set (data_path is silently ignored)
    if config.endpoint.is_some() && data_path.is_some() {
        tracing::warn!(
            "[{}] Both endpoint+bucket and data_path are set; data_path will be ignored in favor of S3",
            collection_id
        );
    }

    // A dynamic S3 prefix is expanded on every poll; reject a template
    // discovery cannot expand now rather than on the first poll.
    if config.endpoint.is_some() && config.stac_url.is_none() {
        if let Some(pattern) = &config.prefix_pattern {
            let time_window = config
                .time_window
                .as_deref()
                .map(TimeWindow::parse)
                .transpose()?;
            validate_prefix_pattern(pattern, time_window.as_ref())?;
        }
    }

    if config.poll_interval_secs == 0 {
        return Err(DataServerError::Engine(format!(
            "[{collection_id}] poll_interval_secs must be > 0"
        )));
    }

    if config.band == 0 {
        return Err(DataServerError::Engine(format!(
            "[{collection_id}] band must be >= 1 (1-based index)"
        )));
    }

    if config.undetect.is_some_and(|raw| !raw.is_finite()) {
        return Err(DataServerError::Engine(format!(
            "[{collection_id}] undetect must be a finite raw value"
        )));
    }

    Ok(())
}

/// Build the collection's shared [`FilenameMatcher`] from
/// `filename_template`, or from `filename_pattern` + `timestamp_format`.
///
/// In STAC mode filenames are not matched (timestamps come from STAC
/// properties), so there is no matcher.
fn resolve_filename_config(
    config: &GeoTiffConfig,
) -> Result<Option<FilenameMatcher>, DataServerError> {
    // STAC mode: timestamps come from STAC item properties, not filenames
    if config.stac_url.is_some() {
        return Ok(None);
    }

    let matcher = if let Some(template) = &config.filename_template {
        FilenameMatcher::from_template(template)
    } else if let (Some(pattern), Some(format)) =
        (&config.filename_pattern, &config.timestamp_format)
    {
        FilenameMatcher::from_pattern(pattern, format)
    } else {
        return Err(DataServerError::Engine(
            "Either filename_template or both filename_pattern + timestamp_format must be set"
                .into(),
        ));
    }
    .map_err(|e| DataServerError::Engine(e.to_string()))?;
    tracing::debug!(
        "Filename matcher: regex='{}', format='{}'",
        matcher.pattern(),
        matcher.timestamp_format()
    );
    Ok(Some(matcher))
}

/// Format byte count as human-readable string.
fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

use parse::parse_coords;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_claim_then_done_wakes_waiter() {
        // Loser of the load race parks on the condvar and wakes as soon as
        // the loader's guard drops — no sleep-polling (#213).
        let loads = Arc::new(InFlightLoads::new());
        let path = PathBuf::from("a.tif");
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Loader claims the path.
        let loader_guard = loads.wait_then_claim(&path, || false, None).unwrap();
        assert!(loader_guard.is_some());

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let waiter = {
            let loads = Arc::clone(&loads);
            let path = path.clone();
            let done = Arc::clone(&done);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                loads
                    .wait_then_claim(&path, || done.load(Ordering::SeqCst), None)
                    .unwrap()
                    .is_none()
            })
        };

        // Sync to just before the waiter's call, give it a moment to park,
        // then finish the load successfully.
        barrier.wait();
        std::thread::sleep(Duration::from_millis(50));
        let start = std::time::Instant::now();
        done.store(true, Ordering::SeqCst);
        drop(loader_guard);

        // Waiter observed the completed work — nothing left to do. If the
        // guard's notify were broken, a parked waiter would sleep out the
        // full CONCURRENT_LOAD_WAIT, tripping the elapsed bound.
        assert!(waiter.join().unwrap());
        assert!(start.elapsed() < CONCURRENT_LOAD_WAIT / 2);
        let in_flight = loads.paths.lock().unwrap();
        assert!(!in_flight.contains(&path));
    }

    #[test]
    fn in_flight_loader_failure_hands_claim_to_waiter() {
        // If the loader errors out (guard drops without the work done), the
        // waiter takes over the claim instead of returning success.
        let loads = Arc::new(InFlightLoads::new());
        let path = PathBuf::from("b.tif");

        let loader_guard = loads.wait_then_claim(&path, || false, None).unwrap();
        assert!(loader_guard.is_some());

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let waiter = {
            let loads = Arc::clone(&loads);
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let takeover = loads.wait_then_claim(&path, || false, None).unwrap();
                let claimed = takeover.is_some();
                // While the takeover guard is alive, the claim is held.
                if claimed {
                    assert!(loads.paths.lock().unwrap().contains(&path));
                }
                claimed
            })
        };

        barrier.wait();
        std::thread::sleep(Duration::from_millis(50));
        let start = std::time::Instant::now();
        drop(loader_guard);

        assert!(waiter.join().unwrap());
        assert!(start.elapsed() < CONCURRENT_LOAD_WAIT / 2);
        // The waiter's guard dropped at thread end, releasing its claim.
        let in_flight = loads.paths.lock().unwrap();
        assert!(!in_flight.contains(&path));
    }

    #[test]
    fn in_flight_unclaimed_path_claims_immediately() {
        let loads = InFlightLoads::new();
        let path = PathBuf::from("c.tif");
        let guard = loads.wait_then_claim(&path, || false, None).unwrap();
        assert!(guard.is_some());
        assert!(loads.paths.lock().unwrap().contains(&path));
        // Already-done work short-circuits without claiming.
        let other = PathBuf::from("d.tif");
        assert!(loads
            .wait_then_claim(&other, || true, None)
            .unwrap()
            .is_none());
        assert!(!loads.paths.lock().unwrap().contains(&other));
        // Dropping the guard releases the claim.
        drop(guard);
        assert!(!loads.paths.lock().unwrap().contains(&path));
    }

    /// #18: the request's deadline bounds the wait for another loader. The
    /// wait ends there with `DeadlineExceeded` and no claim, so the loader
    /// keeps its load; no load is claimed past the deadline, while work done
    /// is still found done. Without a deadline the wait is as in the tests
    /// above.
    #[test]
    fn in_flight_wait_ends_at_the_deadline_and_leaves_the_claim() {
        use std::time::Instant;
        let loads = InFlightLoads::new();
        let path = PathBuf::from("e.tif");
        let loader = loads.wait_then_claim(&path, || false, None).unwrap();
        assert!(loader.is_some());

        let start = Instant::now();
        let until = start + Duration::from_millis(50);
        let waited = loads.wait_then_claim(&path, || false, Some(until));
        assert!(matches!(waited, Err(DataServerError::DeadlineExceeded)));
        assert!(Instant::now() >= until, "waits until the deadline");
        assert!(
            start.elapsed() < CONCURRENT_LOAD_WAIT / 2,
            "not until the stuck-loader bound"
        );
        assert!(
            loads.paths.lock().unwrap().contains(&path),
            "the loader keeps its claim"
        );
        // A load settled before its claim drops is found done.
        assert!(loads
            .wait_then_claim(&path, || true, Some(start))
            .unwrap()
            .is_none());

        drop(loader);
        let late = loads.wait_then_claim(&path, || false, Some(start));
        assert!(matches!(late, Err(DataServerError::DeadlineExceeded)));
        assert!(!loads.paths.lock().unwrap().contains(&path), "no claim");
        assert!(loads
            .wait_then_claim(&path, || true, Some(start))
            .unwrap()
            .is_none());
    }

    #[test]
    fn s3_prefix_pattern_is_validated_at_load() {
        let s3 = |prefix: &str, time_window: Option<&str>| GeoTiffConfig {
            endpoint: Some("https://s3.example.com".into()),
            bucket: Some("radar".to_string()),
            prefix_pattern: Some(prefix.to_string()),
            time_window: time_window.map(str::to_string),
            ..tm35fin_test_config()
        };
        assert!(validate_config("c", None, &s3("%Y/%m/%d/", None)).is_ok());
        assert!(validate_config("c", None, &s3("%Y/%j/%H/", Some("-PT3H"))).is_ok());
        // Hourly without a window, finer than an hour, or unknown: all
        // load errors, never a panic on the first poll.
        assert!(validate_config("c", None, &s3("%Y/%j/%H/", None)).is_err());
        assert!(validate_config("c", None, &s3("%Y/%H%M/", Some("-PT3H"))).is_err());
        assert!(validate_config("c", None, &s3("%Y/%!/", None)).is_err());
    }

    #[test]
    fn crs_label_wgs84_is_crs84_not_epsg4326() {
        // Internal data is lon-first; EPSG:4326 would imply lat-first.
        assert_eq!(crs_label(&ds_core::geo::Crs::Wgs84), "CRS:84");
    }

    fn tm35fin_test_config() -> ds_core::config::GeoTiffConfig {
        ds_core::config::GeoTiffConfig {
            filename_template: Some("radar_tm35_%Y%m%dT%H%MZ.tif".to_string()),
            filename_pattern: None,
            timestamp_format: None,
            parameter: "reflectivity".to_string(),
            unit: "dBZ".to_string(),
            poll_interval_secs: 3600,
            tile_cache_mb: Some(ds_core::config::CacheSize::Mib(16)),
            band: 1,
            max_files: None,
            nodata: None,
            undetect: None,
            scale: None,
            offset: None,
            exclude_patterns: vec![],
            endpoint: None,
            bucket: None,
            prefix_pattern: None,
            time_window: None,
            scan_days: None,
            stac_url: None,
            stac_asset_key: "data".to_string(),
            stac_asset_allowlist: None,
        }
    }

    /// #211 review, #322: `build_raster_info` is pure. A stub-only catalog
    /// fetches **no** metadata: `times` derive from the entry keys, and the
    /// CRS and grid stay what the last snapshot had (#322), never the
    /// `CRS:84` placeholder once a grid is known. A `Loaded` entry (as
    /// `do_load_metadata` installs) gives them again on refresh. Built over
    /// the committed local fixture so a real loaded entry is available; the
    /// placeholder before the first load is pinned in `stac_preload_tests`.
    #[test]
    fn raster_info_over_stubs_keeps_the_known_crs_then_takes_a_loaded_one() {
        use ds_core::map_engine::MapEngine;
        let config = tm35fin_test_config();
        let engine = GeoTiffEngine::new(
            "radar-tm35fin",
            Some("../../testdata/radar-tm35fin"),
            &config,
        )
        .expect("engine builds from the committed TM35FIN fixture");

        // Local entries are Loaded at scan → real projected CRS from construction.
        let known = engine.raster_info();
        assert_ne!(known.native_crs, "CRS:84");
        assert!(known.grid_size.is_some() && known.native_grid.is_some());

        // Borrow a real loaded entry to reuse for the transition half.
        let (loaded_ts, loaded_entry) = {
            let cat = engine.catalog.load();
            let (ts, e) = cat.entries.iter().next().expect("fixture has an entry");
            (*ts, e.clone())
        };

        // A stub-only catalog keeps the known CRS and grid, fetches nothing
        // and takes `times` from the keys.
        let stub_ts = loaded_ts + chrono::Duration::minutes(5);
        let mut stub_catalog = crate::catalog::Catalog::empty();
        stub_catalog.entries.insert(
            stub_ts,
            crate::catalog::FileEntry::stac_stub(
                std::path::PathBuf::from("stub.tif"),
                0,
                crate::catalog::StacStub {
                    bbox: None,
                    asset_url: "https://example.com/stub.tif".into(),
                },
            ),
        );
        engine.catalog.store(Arc::new(stub_catalog));
        engine.refresh_raster_info();
        let stub_info = engine.raster_info();
        assert_eq!(
            (
                &stub_info.native_crs,
                stub_info.grid_size,
                &stub_info.native_grid
            ),
            (&known.native_crs, known.grid_size, &known.native_grid),
            "stub entries keep the known CRS and grid (#322)"
        );
        assert!(
            !engine.catalog.load().entries[&stub_ts].is_loaded(),
            "the refresh fetched no metadata"
        );
        assert_eq!(
            stub_info.times,
            vec![stub_ts],
            "times derive from entry keys even for stubs"
        );

        // Transition: a Loaded entry + refresh gives the real CRS/grid.
        let mut loaded_catalog = crate::catalog::Catalog::empty();
        loaded_catalog.entries.insert(loaded_ts, loaded_entry);
        engine.catalog.store(Arc::new(loaded_catalog));
        engine.refresh_raster_info();
        let reloaded = engine.raster_info();
        assert_ne!(
            reloaded.native_crs, "CRS:84",
            "a Loaded entry yields the real CRS after refresh (do_load_metadata path)"
        );
        assert_eq!(reloaded.grid_size, known.grid_size);
        assert_eq!(reloaded.times, vec![loaded_ts]);
    }

    #[test]
    fn crs_label_tm_only_claims_3067_for_tm35fin() {
        let tm35fin = ds_core::geo::Crs::TransverseMercator {
            lat0: 0.0,
            lon0: 27.0_f64.to_radians(),
            k0: 0.9996,
            false_e: 500_000.0,
            false_n: 0.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        assert_eq!(crs_label(&tm35fin), "EPSG:3067");
        // On GRS 1980, EPSG:3067's own figure, too; on a sphere or Airy
        // 1830 the same parameters are another CRS (#1192).
        let on = |figure| match tm35fin {
            ds_core::geo::Crs::TransverseMercator {
                lat0,
                lon0,
                k0,
                false_e,
                false_n,
                ..
            } => ds_core::geo::Crs::TransverseMercator {
                lat0,
                lon0,
                k0,
                false_e,
                false_n,
                figure,
            },
            _ => unreachable!(),
        };
        assert_eq!(crs_label(&on(ds_core::geo::Ellipsoid::GRS80)), "EPSG:3067");
        for other in [
            ds_core::geo::Ellipsoid::sphere(6_371_000.0),
            ds_core::geo::Ellipsoid::from_inverse_flattening(6_377_563.396, 299.324_964_6),
        ] {
            assert_eq!(crs_label(&on(other)), "TM", "{other:?}");
        }
        // A different TM zone (e.g. UTM 33N central meridian 15°E) is not 3067.
        let utm33n = ds_core::geo::Crs::TransverseMercator {
            lat0: 0.0,
            lon0: 15.0_f64.to_radians(),
            k0: 0.9996,
            false_e: 500_000.0,
            false_n: 0.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        assert_eq!(crs_label(&utm33n), "TM");
    }

    #[test]
    fn crs_label_laea_only_claims_3035_for_etrs89() {
        let etrs89 = ds_core::geo::Crs::LambertAzimuthalEqualArea {
            lat0: 52.0_f64.to_radians(),
            lon0: 10.0_f64.to_radians(),
            false_e: 4_321_000.0,
            false_n: 3_210_000.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        assert_eq!(crs_label(&etrs89), "EPSG:3035");
        for (figure, label) in [
            (ds_core::geo::Ellipsoid::GRS80, "EPSG:3035"),
            (ds_core::geo::Ellipsoid::sphere(6_371_007.0), "LAEA"),
        ] {
            let crs = ds_core::geo::Crs::LambertAzimuthalEqualArea {
                lat0: 52.0_f64.to_radians(),
                lon0: 10.0_f64.to_radians(),
                false_e: 4_321_000.0,
                false_n: 3_210_000.0,
                figure,
            };
            assert_eq!(crs_label(&crs), label, "{figure:?}");
        }
        let other = ds_core::geo::Crs::LambertAzimuthalEqualArea {
            lat0: 0.0,
            lon0: 0.0,
            false_e: 0.0,
            false_n: 0.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        assert_eq!(crs_label(&other), "LAEA");
    }

    #[test]
    fn crs_label_rotated_has_no_epsg() {
        let rot = ds_core::geo::Crs::RotatedLatLon {
            south_pole_lat: (-30.0_f64).to_radians(),
            south_pole_lon: 0.0,
        };
        assert_eq!(crs_label(&rot), "rotated_ll");
        // And the generic labels have no storageCrs URI.
        assert!(ds_core::geo::native_crs_uri("rotated_ll").is_none());
        assert!(ds_core::geo::native_crs_uri("TM").is_none());
        assert_eq!(
            ds_core::geo::native_crs_uri("CRS:84"),
            Some("http://www.opengis.net/def/crs/OGC/1.3/CRS84")
        );
    }

    #[test]
    fn crs_label_lcc_and_stereographic_match_odim_vocabulary() {
        let lcc = ds_core::geo::Crs::LambertConformalConic {
            lat1: 0.0,
            lat2: 0.0,
            lat0: 0.0,
            lon0: 0.0,
            false_e: 0.0,
            false_n: 0.0,
            radius: None,
        };
        let stere = ds_core::geo::Crs::Stereographic {
            lat0: 0.0,
            lon0: 0.0,
            k0: 1.0,
            false_e: 0.0,
            false_n: 0.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        assert_eq!(crs_label(&lcc), "LCC");
        assert_eq!(crs_label(&stere), "stere");
        // Neither resolves to a storageCrs URI (no stable EPSG code).
        assert!(ds_core::geo::native_crs_uri("LCC").is_none());
        assert!(ds_core::geo::native_crs_uri("stere").is_none());
    }

    /// The shared matcher `resolve_filename_config` builds for `template`.
    fn template_matcher(template: &str) -> FilenameMatcher {
        let config = GeoTiffConfig {
            filename_template: Some(template.to_string()),
            ..tm35fin_test_config()
        };
        resolve_filename_config(&config)
            .unwrap()
            .expect("a directory source has a filename matcher")
    }

    fn utc(s: &str) -> Option<DateTime<Utc>> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn template_opera_acrr() {
        let m = template_matcher("OPERA@%Y%m%dT%H%M@0@ACRR.tiff");
        assert_eq!(m.timestamp_format(), "%Y%m%dT%H%M");
        // Verify the matcher actually reads real filenames
        assert_eq!(
            m.parse_timestamp("OPERA@20260324T2040@0@ACRR.tiff"),
            utc("2026-03-24T20:40:00Z")
        );
    }

    #[test]
    fn template_radar_with_trailing_z() {
        let m = template_matcher("radar_%Y%m%dT%H%MZ.tif");
        assert_eq!(m.timestamp_format(), "%Y%m%dT%H%MZ");
        assert_eq!(
            m.parse_timestamp("radar_20260324T2315Z.tif"),
            utc("2026-03-24T23:15:00Z")
        );
    }

    #[test]
    fn template_fmi_leading_timestamp() {
        let m = template_matcher("%Y%m%d%H%M_composite_cappi_600_dbzh_finrad_qc.tif");
        assert_eq!(m.timestamp_format(), "%Y%m%d%H%M");
        assert_eq!(
            m.parse_timestamp("202603251955_composite_cappi_600_dbzh_finrad_qc.tif"),
            utc("2026-03-25T19:55:00Z")
        );
    }

    #[test]
    fn template_with_dashes() {
        let m = template_matcher("data_%Y-%m-%dT%H:%M:%S.tif");
        assert_eq!(m.timestamp_format(), "%Y-%m-%dT%H:%M:%S");
        assert_eq!(
            m.parse_timestamp("data_2026-03-25T19:30:00.tif"),
            utc("2026-03-25T19:30:00Z")
        );
    }

    /// Partial uploads and names that merely contain a match are not the
    /// template (#817).
    #[test]
    fn template_matches_the_whole_name_only() {
        let m = template_matcher("radar_%Y%m%dT%H%MZ.tif");
        assert!(m.parse_timestamp("radar_20260324T2315Z.tif").is_some());
        for partial in [
            "radar_20260324T2315Z.tif.tmp",
            "radar_20260324T2315Z.tif.part",
            "old_radar_20260324T2315Z.tif",
        ] {
            assert_eq!(m.parse_timestamp(partial), None, "{partial}");
        }
    }

    /// A temporary directory removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "meteocore_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn radar_fixture() -> PathBuf {
        ["testdata/radar", "../../testdata/radar"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir())
            .expect("testdata/radar fixture")
            .join("radar_20260324T2315Z.tif")
    }

    /// The remote scan end to end, over two day prefixes of a
    /// filesystem-backed store: partial uploads next to finished files are
    /// never catalogued, and each finished file is, with its metadata
    /// (#817). The partial copies are real TIFFs, so only the anchored
    /// template keeps them out.
    #[test]
    fn remote_scan_skips_partial_uploads_across_prefixes() {
        let src = radar_fixture();
        let dir = TempDir::new("remote_partial_upload_test");
        for (day, name) in [
            ("2026/03/24", "radar_20260324T2315Z.tif"),
            ("2026/03/24", "radar_20260324T2320Z.tif.tmp"),
            ("2026/03/25", "radar_20260325T0005Z.tif"),
            ("2026/03/25", "radar_20260325T0010Z.tif.part"),
        ] {
            std::fs::create_dir_all(dir.0.join(day)).unwrap();
            std::fs::copy(&src, dir.0.join(day).join(name)).unwrap();
        }
        let (store, _) = ds_storage::build_store(dir.0.to_str().unwrap()).unwrap();
        let prefixes = ["2026/03/24", "2026/03/25"].map(ds_storage::object_store::path::Path::from);

        let matcher = template_matcher("radar_%Y%m%dT%H%MZ.tif");
        let catalog::RemoteCatalogScan {
            catalog, failed, ..
        } = catalog::scan_remote(
            &store,
            &prefixes,
            &ScanSpec::new(&matcher, "radar"),
            &HashMap::new(),
        )
        .unwrap();
        assert!(failed.is_empty());
        let entries: Vec<_> = catalog
            .entries
            .iter()
            .map(|(time, entry)| (*time, entry.path.clone(), entry.is_loaded()))
            .collect();
        assert_eq!(
            entries,
            [
                (
                    utc("2026-03-24T23:15:00Z").unwrap(),
                    PathBuf::from("2026/03/24/radar_20260324T2315Z.tif"),
                    true
                ),
                (
                    utc("2026-03-25T00:05:00Z").unwrap(),
                    PathBuf::from("2026/03/25/radar_20260325T0005Z.tif"),
                    true
                ),
            ]
        );
    }

    /// An unanchored `filename_pattern` also matches partial uploads, which
    /// the default `exclude_patterns` must drop before the scan picks one
    /// file per timestamp and caps: `….tif.part` sorts after its finished
    /// `….tif` and would win the timestamp, and a newest-only `….tif.tmp`
    /// would take a `max_files` slot (#817 review). All four files are real
    /// TIFFs, so only the exclusion keeps the partial ones out.
    const PARTIAL_LAYOUT: [&str; 4] = [
        "radar_20260324T2310Z.tif",
        "radar_20260324T2315Z.tif",
        "radar_20260324T2315Z.tif.part",
        "radar_20260324T2320Z.tif.tmp",
    ];
    const UNANCHORED_PATTERN: &str = r"radar_(?P<timestamp>\d{8}T\d{4}Z)\.tif";

    fn default_exclude_patterns() -> Vec<String> {
        vec!["*.tmp".to_string(), "*.part".to_string()]
    }

    /// The finished files the partial layout must yield: 23:10 and 23:15.
    fn finished_files(catalog: &Catalog) -> Vec<(DateTime<Utc>, String)> {
        catalog
            .entries
            .iter()
            .map(|(time, entry)| {
                let name = entry.path.file_name().unwrap().to_str().unwrap();
                (*time, name.to_string())
            })
            .collect()
    }

    fn expected_finished_files() -> Vec<(DateTime<Utc>, String)> {
        vec![
            (
                utc("2026-03-24T23:10:00Z").unwrap(),
                "radar_20260324T2310Z.tif".to_string(),
            ),
            (
                utc("2026-03-24T23:15:00Z").unwrap(),
                "radar_20260324T2315Z.tif".to_string(),
            ),
        ]
    }

    #[test]
    fn local_scan_excludes_partial_uploads_before_picking_a_file() {
        let src = radar_fixture();
        let dir = TempDir::new("local_excluded_partial_test");
        for name in PARTIAL_LAYOUT {
            std::fs::copy(&src, dir.0.join(name)).unwrap();
        }
        let config = GeoTiffConfig {
            filename_template: None,
            filename_pattern: Some(UNANCHORED_PATTERN.to_string()),
            timestamp_format: Some("%Y%m%dT%H%MZ".to_string()),
            exclude_patterns: default_exclude_patterns(),
            max_files: Some(2),
            ..tm35fin_test_config()
        };
        let engine = GeoTiffEngine::new("radar", dir.0.to_str(), &config).unwrap();
        assert_eq!(
            finished_files(&engine.catalog.load()),
            expected_finished_files()
        );
    }

    #[test]
    fn remote_scan_excludes_partial_uploads_before_picking_a_file() {
        let src = radar_fixture();
        let dir = TempDir::new("remote_excluded_partial_test");
        std::fs::create_dir_all(dir.0.join("d")).unwrap();
        for name in PARTIAL_LAYOUT {
            std::fs::copy(&src, dir.0.join("d").join(name)).unwrap();
        }
        let (store, _) = ds_storage::build_store(dir.0.to_str().unwrap()).unwrap();
        let matcher = FilenameMatcher::from_pattern(UNANCHORED_PATTERN, "%Y%m%dT%H%MZ").unwrap();
        let exclude = default_exclude_patterns();
        let spec = ScanSpec {
            exclude: &exclude,
            max_files: Some(2),
            ..ScanSpec::new(&matcher, "radar")
        };
        let prefixes = [ds_storage::object_store::path::Path::from("d")];
        let catalog::RemoteCatalogScan {
            catalog, failed, ..
        } = catalog::scan_remote(&store, &prefixes, &spec, &HashMap::new()).unwrap();
        assert!(failed.is_empty());
        assert_eq!(finished_files(&catalog), expected_finished_files());
    }

    /// A local scan never catalogues a partial upload next to its finished
    /// file, even with `exclude_patterns` emptied: the template itself is
    /// anchored (#817). The partial copies are real TIFFs, so only the
    /// filename match keeps them out.
    #[test]
    fn local_scan_skips_partial_uploads_without_exclude_patterns() {
        let src = ["testdata/radar", "../../testdata/radar"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir())
            .expect("testdata/radar fixture")
            .join("radar_20260324T2315Z.tif");
        let dir = std::env::temp_dir().join(format!(
            "meteocore_partial_upload_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        for name in [
            "radar_20260324T2315Z.tif",
            "radar_20260324T2320Z.tif.tmp",
            "radar_20260324T2325Z.tif.part",
        ] {
            std::fs::copy(&src, dir.join(name)).unwrap();
        }

        let config = GeoTiffConfig {
            filename_template: Some("radar_%Y%m%dT%H%MZ.tif".to_string()),
            exclude_patterns: vec![],
            ..tm35fin_test_config()
        };
        let engine = GeoTiffEngine::new("radar", dir.to_str(), &config).unwrap();
        let times: Vec<_> = engine.catalog.load().entries.keys().copied().collect();
        assert_eq!(times, [utc("2026-03-24T23:15:00Z").unwrap()]);
    }

    /// #1007: `data_age` is now minus the newest timestep, not the time
    /// since the last poll. A stalled feeder leaves its files in place, so
    /// every poll still finds them: that resets `poll_age` but not
    /// `data_age`, which drops only once a newer file is catalogued.
    #[test]
    fn data_age_follows_the_newest_timestep_not_the_last_poll() {
        let src = ["testdata/radar-tm35fin", "../../testdata/radar-tm35fin"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir())
            .expect("testdata/radar-tm35fin fixture")
            .join("radar_tm35_20260406T0640Z.tif");
        let dir = TempDir::new("data_age_test");
        std::fs::copy(&src, dir.0.join("radar_tm35_20260406T0640Z.tif")).unwrap();
        let engine = GeoTiffEngine::new("radar", dir.0.to_str(), &tm35fin_test_config()).unwrap();

        // `data_age` is now minus `newest`, bracketed by clock reads.
        let assert_data_age = |newest: &str| {
            let newest = utc(newest).unwrap();
            let before = Utc::now();
            let age = engine.data_age().expect("a catalogued timestep");
            let after = Utc::now();
            assert!(
                before - newest <= age && age <= after - newest,
                "data age {age} is not now minus {newest}"
            );
        };
        assert_data_age("2026-04-06T06:40:00Z");

        // The feeder stalls: a poll finds the same file. It resets the poll
        // age, set an hour back here, and leaves the data age growing.
        *engine.catalog_updated_at.lock().unwrap() = Some(Utc::now() - chrono::Duration::hours(1));
        engine.poll_once();
        let poll_age = engine.poll_age().unwrap();
        assert!(
            poll_age < chrono::Duration::minutes(1),
            "poll age {poll_age}"
        );
        assert_data_age("2026-04-06T06:40:00Z");

        // A newer file arrives. The scan takes a new file once its size held
        // for two more polls.
        std::fs::copy(&src, dir.0.join("radar_tm35_20260406T0645Z.tif")).unwrap();
        for _ in 0..3 {
            engine.poll_once();
        }
        assert_data_age("2026-04-06T06:45:00Z");
    }

    /// #1375: the expected interval is the spacing of the newest timesteps,
    /// the timeline `data_age` is measured on, from the newest six: a
    /// missing frame does not move it, an older hourly past is not read.
    #[test]
    fn expected_interval_is_the_spacing_of_the_newest_timesteps() {
        let src = ["testdata/radar-tm35fin", "../../testdata/radar-tm35fin"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir())
            .expect("testdata/radar-tm35fin fixture")
            .join("radar_tm35_20260406T0640Z.tif");
        let dir = TempDir::new("expected_interval_test");
        let copy = |stamp: &str| {
            std::fs::copy(
                &src,
                dir.0.join(format!("radar_tm35_20260406T{stamp}Z.tif")),
            )
            .unwrap();
        };
        copy("0640");
        let engine = GeoTiffEngine::new("radar", dir.0.to_str(), &tm35fin_test_config()).unwrap();
        assert_eq!(engine.expected_interval(), None, "one timestep");

        for stamp in [
            "0300", "0400", "0500", "0610", "0615", "0620", "0630", "0635",
        ] {
            copy(stamp);
        }
        let engine = GeoTiffEngine::new("radar", dir.0.to_str(), &tm35fin_test_config()).unwrap();
        // 06:40 back to 06:10: 5, 5, 10 (06:25 missing), 5 and 5 minutes.
        assert_eq!(
            engine.expected_interval(),
            Some(chrono::Duration::minutes(5))
        );
    }

    /// #1007: a poll that finds no files leaves `poll_age` growing, also
    /// when the catalog was empty already, and there is no data age.
    #[test]
    fn poll_age_grows_while_the_source_stays_empty() {
        let dir = TempDir::new("poll_age_empty_test");
        let engine = GeoTiffEngine::new("radar", dir.0.to_str(), &tm35fin_test_config()).unwrap();
        assert!(engine.data_age().is_none());

        *engine.catalog_updated_at.lock().unwrap() = Some(Utc::now() - chrono::Duration::hours(1));
        engine.poll_once();
        let poll_age = engine.poll_age().unwrap();
        assert!(
            poll_age >= chrono::Duration::hours(1),
            "poll age {poll_age}"
        );
        assert!(engine.data_age().is_none());
    }

    #[test]
    fn template_no_codes_rejected() {
        let config = GeoTiffConfig {
            filename_template: Some("radar_data.tif".to_string()),
            ..tm35fin_test_config()
        };
        assert!(resolve_filename_config(&config).is_err());
    }

    #[test]
    fn explicit_filename_pattern_needs_a_timestamp_capture() {
        let explicit = |pattern: &str| GeoTiffConfig {
            filename_template: None,
            filename_pattern: Some(pattern.to_string()),
            timestamp_format: Some("%Y%m%dT%H%MZ".to_string()),
            ..tm35fin_test_config()
        };
        let m = resolve_filename_config(&explicit(r"^radar_(?P<timestamp>\d{8}T\d{4}Z)\.tif$"))
            .unwrap()
            .unwrap();
        assert_eq!(
            m.parse_timestamp("radar_20260324T2315Z.tif"),
            utc("2026-03-24T23:15:00Z")
        );
        assert!(resolve_filename_config(&explicit(r"^radar_(\d{8}T\d{4}Z)\.tif$")).is_err());
    }

    /// The committed five-timestep WGS84 radar fixture: 3249 × 1750 pixels
    /// of ~0.0116°, so the whole raster (5.7 M) is over the 1 M area budget at
    /// one timestep, and an 8° × 4.6° window (~275 k) only across all five.
    fn radar_engine() -> GeoTiffEngine {
        let config = GeoTiffConfig {
            filename_template: Some("radar_%Y%m%dT%H%MZ.tif".to_string()),
            ..tm35fin_test_config()
        };
        GeoTiffEngine::new("radar", Some("../../testdata/radar"), &config)
            .expect("engine builds from the committed radar fixture")
    }

    fn area_values(result: &QueryResult) -> &[Option<f64>] {
        &result.ranges["reflectivity"].values
    }

    /// #858: the area budget counts every matching timestep and is checked
    /// before the `timesteps × ny × nx` result is allocated. Each timestep of
    /// this window is within budget on its own, so the old per-timestep check
    /// in `read_bbox` let the query return ~1.4 M values.
    #[test]
    fn area_budget_counts_every_timestep() {
        let engine = radar_engine();
        let times: Vec<_> = engine.catalog.load().entries.keys().copied().collect();
        assert_eq!(times.len(), 5);
        let (west, south, east, north) = (15.0, 60.0, 23.0, 64.6);

        match engine.query_bbox(west, south, east, north, None, None) {
            Err(DataServerError::QueryTooLarge(msg)) => {
                assert!(msg.contains("5 timesteps"), "{msg}");
                let limit = ds_core::feature::MAX_AREA_VALUES.to_string();
                assert!(msg.contains(&limit), "names the limit: {msg}");
            }
            other => panic!(
                "expected QueryTooLarge, got {:?} values",
                other.map(|r| area_values(&r).len())
            ),
        }

        let one = engine
            .query_bbox(west, south, east, north, Some((times[0], times[0])), None)
            .expect("one timestep of the window is within budget");
        let cells = area_values(&one).len();
        assert!(cells <= ds_core::feature::MAX_AREA_VALUES);
        assert!(cells * times.len() > ds_core::feature::MAX_AREA_VALUES);
    }

    /// #858: a window over the budget at a single timestep used to reach
    /// `read_bbox`'s own check, whose `QueryTooLarge` was logged and served as
    /// a timestep of nulls with HTTP 200.
    #[test]
    fn over_budget_area_is_query_too_large_not_nulls() {
        let engine = radar_engine();
        let t0 = *engine.catalog.load().entries.keys().next().unwrap();
        assert!(matches!(
            engine.query_bbox(0.5, 54.6, 37.9, 74.8, Some((t0, t0)), None),
            Err(DataServerError::QueryTooLarge(_))
        ));
    }

    #[test]
    fn small_area_answers_every_timestep() {
        let engine = radar_engine();
        let result = engine
            .query_bbox(24.5, 60.0, 25.0, 60.5, None, None)
            .unwrap();
        let DomainDescription::Grid { x, y, t, .. } = &result.domain else {
            panic!("expected a Grid domain, got {:?}", result.domain);
        };
        assert_eq!(t.as_ref().map(Vec::len), Some(5));
        let ndarray = &result.ranges["reflectivity"];
        assert_eq!(ndarray.shape, vec![5, y.len(), x.len()]);
        assert_eq!(ndarray.values.len(), 5 * y.len() * x.len());
    }

    /// #1412: an area or radius says which steps it served, on a `t` axis
    /// even for one: an instant, an interval around one file, and no
    /// datetime over a catalog of one file each answer that file's time and
    /// `[1, ny, nx]` ranges.
    #[test]
    fn area_reports_a_single_step_on_a_t_axis() {
        let engine = radar_engine();
        let (t0, entry) = {
            let catalog = engine.catalog.load();
            let (t, e) = catalog.entries.iter().next().unwrap();
            (*t, e.clone())
        };
        let polygon = "POLYGON((24.5 60, 25 60, 25 60.5, 24.5 60.5, 24.5 60))";
        let one_step = |response: Result<CoverageResponse, DataServerError>, what: &str| {
            let CoverageResponse::Single(result) = response.unwrap() else {
                panic!("{what}: expected one coverage");
            };
            let DomainDescription::Grid { x, y, t, .. } = &result.domain else {
                panic!("{what}: expected a Grid domain, got {:?}", result.domain);
            };
            assert_eq!(t.as_deref(), Some(&[t0][..]), "{what}");
            let range = &result.ranges["reflectivity"];
            assert_eq!(range.axis_names, ["t", "y", "x"], "{what}");
            assert_eq!(range.shape, [1, y.len(), x.len()], "{what}");
            assert_eq!(range.values.len(), y.len() * x.len(), "{what}");
        };
        // The fixture's files are five minutes apart.
        let minute = chrono::Duration::minutes(1);
        for (what, datetime) in [
            ("instant", (t0, t0)),
            ("interval", (t0 - minute, t0 + minute)),
        ] {
            one_step(
                engine.query_area(polygon, Some(datetime), None, None, None),
                what,
            );
        }

        let mut catalog = crate::catalog::Catalog::empty();
        catalog.entries.insert(t0, entry);
        engine.catalog.store(Arc::new(catalog));
        one_step(
            engine.query_area(polygon, None, None, None, None),
            "no datetime",
        );
        one_step(
            engine.query_radius("POINT(24.75 60.25)", 20_000.0, None, None, None, None),
            "radius",
        );
    }

    /// #18: a request past its deadline reads no further file. A local read
    /// checks no deadline of its own, so the EDR position and area loops
    /// check it before each file and a render before it decodes, instead of
    /// reading what nobody will receive. Without a deadline in scope, or
    /// within it, the same requests answer.
    #[test]
    fn a_request_past_its_deadline_reads_no_further_file() {
        use ds_core::map_engine::{MapEngine, OutputCrs};
        let engine = radar_engine();
        let requests = |deadline: Option<std::time::Instant>| {
            let _deadline = ds_core::deadline::enter(deadline);
            [
                engine.query_point(60.2, 24.7, None, None).map(drop),
                engine
                    .query_bbox(24.5, 60.0, 25.0, 60.5, None, None)
                    .map(drop),
                engine
                    .get_raster_tile(
                        [20.0, 59.0, 32.0, 70.0],
                        64,
                        64,
                        None,
                        &OutputCrs::Wgs84,
                        None,
                        None,
                        None,
                    )
                    .map(drop),
            ]
        };
        for result in requests(Some(std::time::Instant::now())) {
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "{result:?}"
            );
        }
        let later = std::time::Instant::now() + Duration::from_secs(60);
        for deadline in [None, Some(later)] {
            for result in requests(deadline) {
                assert!(result.is_ok(), "{deadline:?}: {result:?}");
            }
        }
    }

    /// A range's precision is its files' sample type (#1341): the float32
    /// radar fixture's values are `f32`, the 8-bit TM35FIN fixture's keep
    /// `f64`, an integer's unpacked type not being stated.
    #[test]
    fn ranges_carry_the_sample_type_precision() {
        let float32 = radar_engine();
        let area = float32
            .query_bbox(24.5, 60.0, 25.0, 60.5, None, None)
            .unwrap();
        assert_eq!(area.ranges["reflectivity"].precision, ValuePrecision::F32);
        let point = float32.query_point(60.2, 24.7, None, None).unwrap();
        assert_eq!(point.ranges["reflectivity"].precision, ValuePrecision::F32);

        let integer = GeoTiffEngine::new(
            "radar-tm35fin",
            Some("../../testdata/radar-tm35fin"),
            &tm35fin_test_config(),
        )
        .unwrap();
        let point = integer.query_point(61.0, 25.0, None, None).unwrap();
        assert_eq!(point.ranges["reflectivity"].precision, ValuePrecision::F64);
    }

    /// A closed WKT ring of `n` vertices on a circle of `r` degrees around
    /// (`lon`, `lat`).
    fn ring_wkt(lon: f64, lat: f64, r: f64, n: usize) -> String {
        let mut points: Vec<String> = (0..n)
            .map(|i| {
                let a = std::f64::consts::TAU * i as f64 / n as f64;
                format!("{:.6} {:.6}", lon + r * a.cos(), lat + r * a.sin())
            })
            .collect();
        points.push(points[0].clone());
        format!("POLYGON(({}))", points.join(", "))
    }

    /// #889: the polygon mask has the shared budget of the other gridded
    /// engines. A 5° × 5° window of this fixture is ~190 k native cells at
    /// one timestep, well within the area budget; a 200-vertex polygon over
    /// it would cost ~38 M edge tests, so it is the 400 naming the limit,
    /// while a 64-vertex one over the same window is answered and masked.
    #[test]
    fn complex_polygon_over_a_large_window_is_query_too_large() {
        use ds_core::feature::{parse_area_coords, MAX_MASK_EDGE_TESTS};
        let engine = radar_engine();
        let t0 = *engine.catalog.load().entries.keys().next().unwrap();
        let one = Some((t0, t0));
        let (complex, simple) = (
            ring_wkt(22.5, 62.5, 2.5, 200),
            ring_wkt(22.5, 62.5, 2.5, 64),
        );
        let vertices = |wkt: &str| parse_area_coords(wkt).unwrap().vertex_count();

        let CoverageResponse::Single(answered) = engine
            .query_area(&simple, one, None, None, None)
            .expect("a 64-vertex polygon over the window is within the mask budget")
        else {
            panic!("expected one coverage");
        };
        let DomainDescription::Grid { x, y, .. } = &answered.domain else {
            panic!("expected a Grid domain, got {:?}", answered.domain);
        };
        let cells = x.len() * y.len();
        assert!(cells <= ds_core::feature::MAX_AREA_VALUES);
        assert!(cells * vertices(&simple) <= MAX_MASK_EDGE_TESTS);
        assert!(cells * vertices(&complex) > MAX_MASK_EDGE_TESTS);
        // The window's corners lie outside the circle.
        assert_eq!(area_values(&answered)[0], None);

        match engine.query_area(&complex, one, None, None, None) {
            Err(DataServerError::QueryTooLarge(msg)) => {
                let polygon = format!("{}-vertex polygon", vertices(&complex));
                assert!(msg.contains(&polygon), "{msg}");
                let limit = MAX_MASK_EDGE_TESTS.to_string();
                assert!(msg.contains(&limit), "names the limit: {msg}");
            }
            Err(e) => panic!("expected QueryTooLarge, got {e:?}"),
            Ok(_) => panic!("expected QueryTooLarge, got a coverage"),
        }
    }

    /// The null fill stays for a file that cannot be read (#858): its
    /// timestep is nulls and the readable ones are answered.
    #[test]
    fn unreadable_file_is_a_timestep_of_nulls() {
        let engine = radar_engine();
        let (t0, readable) = {
            let catalog = engine.catalog.load();
            let (ts, entry) = catalog.entries.iter().next().unwrap();
            (*ts, entry.clone())
        };
        let metadata = (**readable.metadata().unwrap()).clone();
        let missing = PathBuf::from("../../testdata/radar/missing_20260324T2316Z.tif");
        let t1 = t0 + chrono::Duration::minutes(1);
        let mut catalog = crate::catalog::Catalog::empty();
        catalog.entries.insert(t0, readable);
        catalog.entries.insert(
            t1,
            crate::catalog::FileEntry::loaded(
                missing.clone(),
                reader::DataSource::from_path(&missing),
                metadata,
                0,
                None,
                None,
            ),
        );
        engine.catalog.store(Arc::new(catalog));

        let (west, south, east, north) = (24.5, 60.0, 25.0, 60.5);
        let alone = engine
            .query_bbox(west, south, east, north, Some((t0, t0)), None)
            .unwrap();
        let both = engine
            .query_bbox(west, south, east, north, None, None)
            .expect("an unreadable file does not fail the query");
        let (expected, values) = (area_values(&alone), area_values(&both));
        assert_eq!(values.len(), 2 * expected.len());
        assert_eq!(&values[..expected.len()], expected);
        assert!(values[expected.len()..].iter().all(Option::is_none));
    }

    /// A source with no files yet has nothing to draw: a not-found that
    /// Maps and Tiles answer with a 404 and its message, not an engine
    /// failure behind a 500 (#1136).
    #[test]
    fn empty_catalog_map_is_not_found() {
        use ds_core::map_engine::MapEngine;
        let engine = radar_engine();
        engine
            .catalog
            .store(Arc::new(crate::catalog::Catalog::empty()));
        for time in [None, Some(Utc::now())] {
            let result = engine.get_raster_tile(
                [20.0, 59.0, 32.0, 70.0],
                64,
                64,
                time,
                &ds_core::map_engine::OutputCrs::Wgs84,
                None,
                None,
                None,
            );
            match result {
                Err(DataServerError::LocationNotFound(message)) => {
                    assert_eq!(message, "No data available for this collection");
                }
                Err(e) => panic!("expected LocationNotFound, got {e:?}"),
                Ok(_) => panic!("expected LocationNotFound, got a tile"),
            }
        }
    }

    /// Only a file failure becomes nulls; request errors fail the query.
    #[test]
    fn only_file_failures_are_unreadable() {
        for e in [
            DataServerError::Engine("decode".into()),
            DataServerError::Storage("fetch".into()),
            DataServerError::Io(std::io::Error::other("read")),
        ] {
            assert!(is_unreadable_file(&e), "{e:?}");
        }
        for e in [
            DataServerError::QueryTooLarge("budget".into()),
            DataServerError::InvalidParameter("window".into()),
            DataServerError::InvalidBbox("bbox".into()),
            DataServerError::ResourceExhausted,
            DataServerError::DeadlineExceeded,
        ] {
            assert!(!is_unreadable_file(&e), "{e:?}");
        }
    }
}
