mod area;
#[cfg(test)]
mod azure_source_tests;
pub mod cache;
pub mod catalog;
mod catalog_state;
mod ccsds;
mod complex;
#[cfg(test)]
mod complex_fetch_tests;
mod cube;
mod diagnostics;
mod discovery;
#[cfg(test)]
mod display_units_tests;
#[cfg(test)]
mod empty_catalog_tests;
#[cfg(test)]
mod field_plan_tests;
mod files;
#[cfg(test)]
mod files_tests;
#[cfg(test)]
mod geopotential_tests;
pub mod index;
#[cfg(test)]
mod interrupted_scan_tests;
mod jpeg2000;
#[cfg(test)]
mod map_fault_tests;
#[cfg(test)]
mod map_version_tests;
mod mesh;
mod message_cache;
mod metadata;
#[cfg(test)]
mod moisture_tests;
#[cfg(test)]
mod parameter_name_tests;
#[cfg(test)]
mod parameter_times_tests;
mod passed_over;
#[cfg(test)]
mod passed_over_tests;
#[cfg(test)]
mod point_fetch_tests;
mod point_index;
#[cfg(test)]
mod point_index_tests;
mod position;
mod prewarm;
mod publication;
mod readahead;
pub mod reader;
#[cfg(test)]
mod real_index_tests;
mod refused;
#[cfg(test)]
mod refused_tests;
#[cfg(test)]
mod retained_runs_tests;
#[cfg(test)]
mod run_eviction_tests;
mod runtime;
#[cfg(test)]
mod scan_tests;
#[cfg(test)]
mod seam_tests;
pub mod step;
#[cfg(test)]
mod subhour_tests;
#[cfg(test)]
mod test_support;
mod trajectory;
pub mod units;
mod vertical;
pub mod wgrib2_index;
#[cfg(test)]
mod wind_tests;
mod wis2;
#[cfg(test)]
mod wis2_tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_poll::{FirstTick, Shutdown};

use ds_core::config::{AzureSourceConfig, GribConfig, GribLevelType};
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::instances::{self, RunInfo};
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};
use ds_core::model::*;
use ds_core::temp_files;

use crate::cache::{DecodedGrid, GridCache};
use crate::catalog::{Catalog, ForecastRun, ParameterKey, ParameterKeys, StepFile};
use crate::step::Step;
use crate::units::{DisplayConversion, SourceUnit};
use ds_storage::discovery::{
    expand_run_prefixes, validate_run_prefix_pattern, RunPrefix, TimeWindow,
};
use ds_storage::Capped;

/// Resolved metadata for a parameter, populated by a successful header probe
/// or decode of that parameter and level. Derived from the WMO triple
/// **and the Code Table 4.5 fixed surface type** read out of the GRIB2
/// message itself — never from hardcoded name tables.
#[derive(Debug, Clone)]
struct ParamMetadata {
    /// Base WMO label from Code Table 4.2, without any level qualifier.
    /// E.g. "Temperature", "Pressure", "u-component of wind".
    base_label: String,
    /// Canonical source unit from the WMO table. Kept for diagnostics and
    /// for potential config-driven display-unit overrides.
    #[allow(dead_code)]
    source_unit: SourceUnit,
    display: DisplayConversion,
    /// GRIB2 Code Table 4.5 first fixed surface type. `None` means no
    /// message has been probed yet (placeholder state).
    first_surface_type: Option<u8>,
    /// Scaled value of the first fixed surface. Units depend on the type;
    /// `None` for types where no numeric value applies (e.g. 1 surface,
    /// 101 MSL, 200 entire atmosphere).
    first_surface_value: Option<f64>,
    window_qualifier: Option<String>,
    /// WMO `(discipline, category, number)` of the probed or decoded
    /// message; `None` until one is read.
    triple: Option<(u8, u8, u8)>,
    /// The message's GRIB2 flag table 3.3 bit 5 (#897).
    uv_frame: ds_core::wind::VectorFrame,
}

impl ParamMetadata {
    /// Placeholder used when metadata has not yet been populated (no message
    /// for this parameter has been read yet). The label falls back to the
    /// short name and the display conversion is identity.
    fn placeholder(short_name: &str) -> Self {
        Self {
            base_label: short_name.to_string(),
            source_unit: SourceUnit::Dimensionless,
            display: DisplayConversion {
                display_unit: "",
                scale: 1.0,
                offset: 0.0,
            },
            first_surface_type: None,
            first_surface_value: None,
            window_qualifier: None,
            triple: None,
            uv_frame: ds_core::wind::VectorFrame::Unknown,
        }
    }

    /// Render the full display label, composing the base WMO label with a
    /// level qualifier derived from the Table 4.5 surface type.
    fn label(&self) -> String {
        let qualifier = self
            .first_surface_type
            .and_then(|t| units::format_level_qualifier(t, self.first_surface_value));
        let label = units::compose_label(&self.base_label, qualifier.as_deref());
        units::compose_label(&label, self.window_qualifier.as_deref())
    }
}

/// Exact metadata plus one known representative per (level type, name).
/// Both indexes are updated under the source's single metadata write lock.
#[derive(Default)]
struct ParamMetadataCache {
    by_level: HashMap<ParameterKey, ParamMetadata>,
    // Nested maps allow borrowed string lookups without allocating a key on
    // every unprobed-level request. Representatives keep their exact identity.
    by_type: HashMap<String, HashMap<String, ParameterKey>>,
}

impl ParamMetadataCache {
    fn insert(&mut self, key: ParameterKey, meta: ParamMetadata) {
        self.by_level.entry(key.clone()).or_insert(meta);
        self.by_type
            .entry(key.levtype.clone())
            .or_default()
            .entry(key.param.clone())
            .or_insert(key);
    }

    fn get(&self, key: &ParameterKey, allow_level_fallback: bool) -> Option<&ParamMetadata> {
        self.by_level.get(key).or_else(|| {
            if !allow_level_fallback {
                return None;
            }
            let representative = self.by_type.get(&key.levtype)?.get(&key.param)?;
            self.by_level.get(representative)
        })
    }
}

/// Number of days to scan back (today + yesterday handles overnight transitions).
const SCAN_DAYS: u32 = 2;

/// Bound both in-flight index GETs and the number of sidecar bodies retained
/// before parsing. Shared by all level collections of a source.
const INDEX_FETCH_CONCURRENCY: usize = 8;

/// The largest index sidecar a scan reads, 16 MiB, so a chunk of them holds
/// at most [`INDEX_FETCH_CONCURRENCY`] times that. The largest of the
/// 2026-12-27 public ones is 2.1 MB (ECMWF `enfo-ef`, every member of a step
/// of the 0.25° ensemble); IFS `oper` ones are 42 KB, GFS 0.25° 40 KB and
/// HRRR native levels 70 KB.
const MAX_INDEX_BYTES: u64 = 16 << 20;

/// How often to force a full re-list of all run prefixes, ignoring the settled
/// skip. NWP runs publish sequentially so older runs are normally static, but a
/// provider can append late/corrected step files to an already-scanned run; a
/// periodic full scan catches those new paths within this bound while still
/// skipping the per-poll re-list the rest of the time. (Same-key content
/// rewrites of an existing index file are a separate, pre-existing limitation
/// of the path-keyed `known_indexes` dedup, not addressed here.)
const SETTLED_REVALIDATE_INTERVAL: Duration = Duration::from_secs(3600);

/// How long an index file of a run `max_runs` evicted is remembered after a
/// scan last listed it (#1567): the [`SCAN_DAYS`] of run prefixes a scan
/// lists. A remote run prefix leaves the scan window first, and a file a
/// fixed-prefix source no longer lists is forgotten.
const EVICTED_MEMORY: chrono::Duration = chrono::Duration::days(SCAN_DAYS as i64);

/// How [`GribEngine::scan_once`] enumerates index files.
enum ScanMode {
    /// Remote S3/HTTP: expand `prefix_pattern` over recent dates × run hours
    /// (the "now"-relative NWP layout).
    Remote { prefix_pattern: String },
    /// A fixed-prefix source (a local directory, or a remote `data_path` URL):
    /// list a single literal prefix — no date/run-hour templating, since the
    /// data is static. `prefix` is the literal sub-prefix under the store root
    /// (`""` = root). Named for the *prefix* behavior, not the backend: the
    /// store may be local or remote.
    FixedPrefix { prefix: String },
    /// A source without index files, `[grib.files]`: one message a file,
    /// found by name ([`files`]).
    Files(Box<files::FileSource>),
}

/// The store of a remote source, S3 `endpoint` and `bucket` or an Azure
/// container (#1560); config load rejects one naming both or neither.
fn remote_store(
    endpoint: Option<&str>,
    bucket: Option<&str>,
    azure: Option<&AzureSourceConfig>,
) -> Result<ds_storage::DataStore, DataServerError> {
    if let Some(azure) = azure {
        return ds_storage::build_azure_store(azure);
    }
    let (Some(endpoint), Some(bucket)) = (endpoint, bucket) else {
        return Err(DataServerError::Config(
            "a remote source needs 'endpoint' and 'bucket', or [grib.azure]".into(),
        ));
    };
    // Construct URL from endpoint+bucket for S3 region detection.
    let (store, _prefix) = ds_storage::build_store(&format!("{endpoint}/{bucket}/"))?;
    Ok(store)
}

fn fixed_source_prefix(
    source: &ds_storage::object_store::path::Path,
    sub_prefix: Option<&str>,
) -> String {
    [source.as_ref(), sub_prefix.unwrap_or_default()]
        .into_iter()
        .map(|part| part.trim_matches('/'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Engine for serving GRIB2 NWP forecast data.
///
/// Discovers GRIB files via index sidecar files on S3/HTTP/local, fetches
/// individual parameters via byte-range reads, and serves them through EDR and
/// Maps APIs.
pub struct GribEngine {
    collection_id: String,
    family: Option<GribLevelType>,
    source: Arc<GribSource>,
}

/// One discovery/poll/cache owner, shared by all collection views.
struct GribSource {
    config: GribConfig,
    /// `config.time_window`, parsed once at load (#817) rather than on
    /// every poll.
    time_window: Option<TimeWindow>,
    catalog: ArcSwap<Catalog>,
    store: ds_storage::DataStore,
    scan_mode: ScanMode,
    grid_cache: Option<GridCache>,
    message_cache: Option<message_cache::MessageCache>,
    /// CCSDS indexes for position queries (#1300); `None` when
    /// `point_index_cache_mb` is 0.
    point_index: Option<point_index::PointIndex>,
    /// Position fields served by the point index and by decoded grids.
    point_fields: point_index::PointFields,
    /// GETs and bytes the point path fetched, by mode (#1301).
    point_fetches: point_index::PointFetches,
    /// The messages whose full decode failed, answered with that error
    /// again rather than decoded on every read.
    undecodable: reader::Undecodable,
    /// What position queries read, to pre-warm a new run's steps of it
    /// (#1335); `None` when `prewarm` is off or there is no message cache.
    prewarm: Option<prewarm::Prewarm>,
    /// The map read-ahead (#1335); `None` when `read_ahead` is 0 or there
    /// is no message cache.
    read_ahead: Option<readahead::ReadAhead>,
    /// The GETs the pre-warm and the read-ahead have in flight together.
    background_gets: prewarm::BackgroundGets,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481).
    shutdown: Shutdown,
    /// Allowed parameters (None = all).
    param_filter: Option<Vec<String>>,
    /// Index files already downloaded and parsed (by S3 path), each with
    /// its version as listed when it was read. Avoids re-downloading
    /// unchanged index files on every poll cycle; the catalog snapshot
    /// records the versions (#1559).
    known_indexes: Mutex<HashMap<String, publication::Version>>,
    /// The catalog snapshot's index files no scan has taken yet (#1559):
    /// one listed at the version the snapshot holds is taken instead of
    /// read. Empty without a state store.
    restored: Mutex<catalog_state::Restored>,
    /// The catalog snapshot's key in the server's state store and its write
    /// policy (#1559); `None` without `[server] state_dir`.
    state: Option<Mutex<ds_core::state::StateWriter>>,
    /// Run prefixes that have been fully listed in a previous scan and are no
    /// longer the newest run. Listing a run prefix returns *all* its (often
    /// hundreds of) step files; once a newer run exists, an older run is
    /// static (NWP runs publish sequentially), so we skip re-listing it. Only
    /// unknown prefixes (new/not-yet-published runs) and the single newest
    /// known run are listed each scan. See `scan_once`.
    settled_prefixes: Mutex<HashSet<String>>,
    /// When the last full re-list (ignoring `settled_prefixes`) ran. `None`
    /// until the first scan. Drives the periodic re-validation in `scan_once`
    /// (see [`SETTLED_REVALIDATE_INTERVAL`]).
    last_full_scan: Mutex<Option<Instant>>,
    /// Whether the catalog's newest run is still publishing, by the
    /// engine's own clock (#1562): it is kept on top of `max_runs` then.
    publication: Mutex<publication::Publication>,
    /// `config.expected_steps`, parsed once at load (#1569): a run with
    /// every step of its run hour's has finished publishing.
    schedule: publication::Schedule,
    /// The index files the last scan left unread because its source backed
    /// off (#1530): a run listing one is still publishing until it is read.
    deferred_indexes: Mutex<HashSet<String>>,
    /// The index files not to read again while listed unchanged: those
    /// larger than [`MAX_INDEX_BYTES`] (#1613), never read, and those
    /// of runs `max_runs` evicted (#1567), by path, with
    /// their version as the scan that evicted them listed them and when a
    /// scan last listed them. One listed unchanged is not read again: a
    /// fixed-prefix source, or a remote day's prefix holding several runs,
    /// lists them on every poll. One written again is read again, since a
    /// sync may reuse a file name for a newer run. Forgotten
    /// [`EVICTED_MEMORY`] after a scan last listed it; memory only, so a
    /// restart reads them once more.
    evicted_indexes: Mutex<HashMap<String, (publication::Version, DateTime<Utc>)>>,
    /// The index files read and not catalogued, by path: the `parameters`
    /// filter kept none of their messages (#1604), or their step was
    /// outside `time_window`. Not read again while listed unchanged, a
    /// step outside the window until it comes into it.
    passed_over: Mutex<passed_over::PassedOver>,
    /// The index files that gave no entries, by path: refused by the parser,
    /// or larger than their listing. Read once more while listed unchanged,
    /// then left alone.
    refused: Mutex<refused::Refused>,
    /// Which index file format this collection uses.
    index_format: index::IndexFormat,
    /// Parameter metadata keyed by short name AND level identity. Populated
    /// on the first successful header probe or decode of each selected product.
    param_meta: RwLock<ParamMetadataCache>,
    discovery: RwLock<discovery::Discovery>,
    /// Last attempted name, so failing probes cannot starve later parameters.
    probe_cursor: Mutex<Option<String>>,
    /// What the source needs of its decoded-grid and message caches
    /// (#1309), published as its grid geometry and catalog are.
    grid_demand: ds_cache::plan::DemandSlot,
    message_demand: ds_cache::plan::DemandSlot,
    /// The least elastic memory leaves its message cache (#1314): the
    /// default message of the newest run.
    message_keep: ds_cache::plan::DemandSlot,
}

/// At most how many values a decoded field of a grid of `grid_size` cells
/// (`RasterInfo::grid_size`) holds: cells count the intervals between
/// nodes, a global grid's cyclic closing cell included, so one more per
/// axis bounds the values from above.
fn decoded_nodes(grid_size: Option<[u32; 2]>) -> Option<u64> {
    grid_size.map(|[x, y]| (u64::from(x) + 1) * (u64::from(y) + 1))
}

/// Whether a field read may keep its decoded grid in the decoded-grid cache
/// (#1297).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GridFill {
    /// Share the read with concurrent readers and keep the grid: maps, and
    /// EDR queries whose fields the cache can hold.
    Insert,
    /// Use a resident grid or a fill already in flight, else read without
    /// inserting: an EDR query over more fields than the cache holds,
    /// which would otherwise evict its own fields and every map's grids.
    Bypass,
}

/// How a position query fetches the messages it reads through the CCSDS
/// point index (#1301).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldFetch {
    /// The whole message, kept in the compressed-message cache when one is
    /// set: it then serves every later point query and map from memory.
    Whole,
    /// Only the bytes the points need: a prefix of an unindexed message,
    /// else its indexed RSIs. Never kept in the message cache. For a source
    /// without one, or a query whose messages it cannot hold together.
    Partial,
}

/// How one EDR query reads its fields ([`GribEngine::field_plan`], #1297).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldPlan {
    /// Field jobs in flight at once.
    pub concurrency: usize,
    pub fill: GridFill,
    pub fetch: FieldFetch,
}

impl GribEngine {
    fn catalog(&self) -> Arc<Catalog> {
        let catalog = self.source.catalog.load_full();
        match self.family {
            Some(family) => catalog.families.get(&family).cloned().unwrap_or_default(),
            None => catalog,
        }
    }

    /// Cheap collection views: all share the source's single poll loop,
    /// storage client, metadata and decoded-grid cache.
    pub fn level_collections(&self) -> Vec<Self> {
        let catalog = self.source.catalog.load();
        catalog
            .families
            .iter()
            .filter(|(_, c)| !c.runs.is_empty())
            .map(|(&family, _)| Self {
                collection_id: format!("{}-{}", self.collection_id, family.suffix()),
                family: Some(family),
                source: self.source.clone(),
            })
            .collect()
    }

    pub fn level_type(&self) -> Option<GribLevelType> {
        self.family
    }

    /// Returns the collection ID.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// Return total bytes read from storage.
    pub fn storage_bytes_read(&self) -> u64 {
        self.source.store.bytes_read()
    }

    /// Return (hits, misses) for the grid cache, or (0, 0) if disabled.
    pub fn grid_cache_stats(&self) -> (u64, u64) {
        self.source
            .grid_cache
            .as_ref()
            .map(|c| c.stats())
            .unwrap_or((0, 0))
    }

    /// The grid cache's counters, its evictions, admitted bytes, ghost hits
    /// and the reads that went around it (#1308) included; zeroes if it is
    /// disabled.
    pub fn grid_cache_metrics(&self) -> ds_cache::CacheMetrics {
        self.source
            .grid_cache
            .as_ref()
            .map(|c| c.metrics())
            .unwrap_or_default()
    }

    /// Return grid cache utilization as (bytes_used, capacity_bytes, entries).
    /// Zeroes if the cache is disabled.
    pub fn grid_cache_utilization(&self) -> (u64, u64, usize) {
        self.source
            .grid_cache
            .as_ref()
            .map(|c| (c.weight(), c.capacity(), c.len()))
            .unwrap_or((0, 0, 0))
    }

    /// Whether [`Self::apply_cache_sizes`] can give this source's caches
    /// `config`'s sizes in place (#1311): each cache stays on or off, and
    /// each one resized keeps behaving as one built at its new size would
    /// ([`GridCache`]'s hot share). Otherwise the engine is built anew, its
    /// caches empty at the new sizes.
    pub fn resizes_caches_in_place(&self, config: &GribConfig) -> bool {
        fn fits<C>(cache: Option<&C>, mb: u64, in_place: impl Fn(&C, u64) -> bool) -> bool {
            match cache {
                Some(cache) => mb > 0 && in_place(cache, mb.saturating_mul(ds_cache::MIB)),
                None => mb == 0,
            }
        }
        let source = &*self.source;
        fits(
            source.grid_cache.as_ref(),
            config.effective_grid_cache_mb(),
            GridCache::resizes_in_place_to,
        ) && fits(
            source.message_cache.as_ref(),
            config.effective_message_cache_mb(),
            message_cache::MessageCache::resizes_in_place_to,
        ) && fits(
            source.point_index.as_ref(),
            config.effective_point_index_cache_mb(),
            point_index::PointIndex::resizes_in_place_to,
        )
    }

    /// Give this source's caches `config`'s sizes in place, keeping what
    /// fits (#1311): a reload that changed only cache sizes reuses the
    /// engine and calls this once it is accepted, after
    /// [`Self::resizes_caches_in_place`] said it can. Shared by every level
    /// view of the source.
    pub fn apply_cache_sizes(&self, config: &GribConfig) {
        let source = &*self.source;
        let resize = |name: &str, capacity: u64, mb: u64, resize: &dyn Fn(u64)| {
            let bytes = mb.saturating_mul(ds_cache::MIB);
            if capacity != bytes {
                tracing::info!(
                    "Collection '{}': {name} resized from {} to {mb} MiB in place",
                    self.collection_id,
                    capacity / ds_cache::MIB
                );
                resize(bytes);
            }
        };
        if let Some(cache) = &source.grid_cache {
            resize(
                "grid cache",
                cache.capacity(),
                config.effective_grid_cache_mb(),
                &|b| cache.resize(b),
            );
        }
        if let Some(cache) = &source.message_cache {
            resize(
                "message cache",
                cache.capacity_bytes(),
                config.effective_message_cache_mb(),
                &|b| cache.resize(b),
            );
        }
        if let Some(index) = &source.point_index {
            resize(
                "point-index cache",
                index.metrics().capacity_bytes,
                config.effective_point_index_cache_mb(),
                &|b| index.resize(b),
            );
        }
    }

    /// Resize the decoded-grid cache to `bytes` for the memory plan
    /// (#1312), keeping the grids that fit, when it can take that size in
    /// place ([`GridCache::resizes_in_place_to`]: its hot share, kept from
    /// its build, still holds a 0.1° fill); otherwise it keeps its size.
    /// One shard at any size, so its layout is the one a cache built at
    /// `bytes` would have. Returns the capacity it has: 0 without a grid
    /// cache, which the plan never turns on.
    pub fn resize_grid_cache(&self, bytes: u64) -> u64 {
        let Some(cache) = &self.source.grid_cache else {
            return 0;
        };
        let bytes = bytes.max(cache.least_capacity());
        if bytes != cache.capacity() && cache.resizes_in_place_to(bytes) {
            cache.resize(bytes);
        }
        cache.capacity()
    }

    /// The least size [`Self::resize_grid_cache`] takes the grid cache to
    /// now: where its hot share still holds a 0.1° fill; 0 without one.
    pub fn least_grid_cache(&self) -> u64 {
        self.source
            .grid_cache
            .as_ref()
            .map_or(0, GridCache::least_capacity)
    }

    /// Drop every decoded grid, keeping the capacity (#1312).
    pub fn clear_grid_cache(&self) {
        if let Some(cache) = &self.source.grid_cache {
            cache.clear();
        }
    }

    /// [`Self::resize_grid_cache`] for the compressed-message cache: 0
    /// without one, as a source with `message_cache_mb` unset has.
    pub fn resize_message_cache(&self, bytes: u64) -> u64 {
        let Some(cache) = &self.source.message_cache else {
            return 0;
        };
        let bytes = bytes.max(cache.least_capacity());
        if bytes != cache.capacity_bytes() && cache.resizes_in_place_to(bytes) {
            cache.resize(bytes);
        }
        cache.capacity_bytes()
    }

    /// [`Self::least_grid_cache`] for the compressed-message cache.
    pub fn least_message_cache(&self) -> u64 {
        self.source
            .message_cache
            .as_ref()
            .map_or(0, message_cache::MessageCache::least_capacity)
    }

    /// Drop every compressed message, keeping the capacity (#1312).
    pub fn clear_message_cache(&self) {
        if let Some(cache) = &self.source.message_cache {
            cache.clear();
        }
    }

    /// Resize the point-index cache to `bytes` for the memory plan
    /// (#1312), keeping the indexes that fit; 0 without one.
    pub fn resize_point_index_cache(&self, bytes: u64) -> u64 {
        let Some(index) = &self.source.point_index else {
            return 0;
        };
        index.resize(bytes);
        index.metrics().capacity_bytes
    }

    /// The least size [`Self::resize_point_index_cache`] takes it to now.
    pub fn least_point_index_cache(&self) -> u64 {
        self.source
            .point_index
            .as_ref()
            .map_or(0, point_index::PointIndex::least_capacity)
    }

    /// Drop every point index, keeping the capacity (#1312).
    pub fn clear_point_index_cache(&self) {
        if let Some(index) = &self.source.point_index {
            index.clear();
        }
    }

    /// Compressed-message cache counters and resident byte budget, per source.
    pub fn message_cache_metrics(&self) -> ds_cache::CacheMetrics {
        self.source
            .message_cache
            .as_ref()
            .map(|cache| cache.metrics())
            .unwrap_or_default()
    }

    /// Point-index cache counters and resident bytes, per source: CCSDS
    /// (#1300) and complex-packed (#1302) indexes; zeroes when
    /// `point_index_cache_mb` is 0.
    pub fn point_index_cache_metrics(&self) -> ds_cache::CacheMetrics {
        self.source
            .point_index
            .as_ref()
            .map(|index| index.metrics())
            .unwrap_or_default()
    }

    /// The bytes the tables of the source's unstructured grids hold, shared
    /// by its level collections.
    pub fn mesh_bytes(&self) -> u64 {
        self.source.undecodable.meshes.heap_bytes()
    }

    /// Position-query fields served `(partial, full)`: sampled through the
    /// CCSDS point index, and from a decoded grid. Per source.
    pub fn point_field_counts(&self) -> (u64, u64) {
        self.source.point_fields.counts()
    }

    /// GETs and bytes the point path fetched per source, as `(mode, GETs,
    /// bytes)` for `whole`, `prefix`, `range` and `continuation` (#1301).
    pub fn point_fetch_counts(&self) -> [(&'static str, u64, u64); 4] {
        self.source.point_fetches.counts()
    }

    /// Create a new GRIB engine from config, without a state store.
    pub fn new(collection_id: &str, config: &GribConfig) -> Result<Self, DataServerError> {
        Self::new_with_state(collection_id, config, None)
    }

    /// [`Self::new`] with the server's state store (`[server] state_dir`,
    /// #1559): the catalog snapshot under `<collection_id>.grib` is
    /// restored first, so the initial scan reads only the index files it
    /// lists changed or new, and the poll loop writes it back. A missing,
    /// unreadable, corrupt or foreign snapshot is a scan that reads every
    /// index file, as without a store, never an error.
    pub fn new_with_state(
        collection_id: &str,
        config: &GribConfig,
        state: Option<Arc<dyn ds_core::state::StateStore>>,
    ) -> Result<Self, DataServerError> {
        let engine = Self::build(collection_id, config, state)?;

        // Do initial scan
        if let Err(e) = engine.scan_once() {
            tracing::warn!(
                "Collection '{}': initial GRIB scan failed (will retry on poll): {}",
                collection_id,
                e
            );
        }

        Ok(engine)
    }

    /// [`Self::new_with_state`] before its initial scan: the source built
    /// and its catalog snapshot restored, nothing listed or read.
    fn build(
        collection_id: &str,
        config: &GribConfig,
        state: Option<Arc<dyn ds_core::state::StateStore>>,
    ) -> Result<Self, DataServerError> {
        // Parsed once: an invalid window fails the load instead of silently
        // widening, and the poll reuses the parsed value.
        let time_window = config
            .time_window
            .as_deref()
            .map(TimeWindow::parse)
            .transpose()?;
        let schedule = config
            .expected_step_hours()
            .map(publication::Schedule::new)
            .map_err(|why| {
                DataServerError::Config(format!(
                    "Collection '{collection_id}': grib expected_steps {why}"
                ))
            })?;
        // Data source: local `data_path` (a directory, or a fixed-prefix remote
        // URL) vs a remote one, S3 `endpoint`+`bucket` or an Azure container
        // (#1560). Mutual exclusivity is enforced at
        // config load (`GribConfig` validation); re-check the presence here so
        // the engine has a clear error if constructed directly.
        let (store, scan_mode) = if let Some(files) = &config.files {
            let (store, files) = files::FileSource::new(collection_id, config, files)?;
            (
                store.for_collection(collection_id),
                ScanMode::Files(Box::new(files)),
            )
        } else if let Some(data_path) = config.data_path.as_deref() {
            let (store, source_prefix) = ds_storage::build_store(data_path).map_err(|e| {
                DataServerError::Config(format!(
                    "Collection '{collection_id}': failed to build store for data_path \
                     '{}': {e}",
                    ds_core::redact::url(data_path)
                ))
            })?;
            // Local stores are rooted at data_path; remote stores return its
            // object prefix separately. Append the optional literal sub-prefix.
            let prefix = fixed_source_prefix(&source_prefix, config.prefix_pattern.as_deref());
            (
                store.for_collection(collection_id),
                ScanMode::FixedPrefix { prefix },
            )
        } else {
            let prefix_pattern = config.prefix_pattern.clone().ok_or_else(|| {
                DataServerError::Config(format!(
                    "Collection '{collection_id}': remote GRIB engine requires 'prefix_pattern'"
                ))
            })?;
            // The run prefixes are expanded on every poll; reject a template
            // (or run hour) they cannot be expanded from now, not then.
            validate_run_prefix_pattern(&prefix_pattern, config.effective_run_hours())?;
            let unbuilt = |e| {
                DataServerError::Config(format!(
                    "Collection '{collection_id}': failed to build store: {e}"
                ))
            };
            let mut store = remote_store(
                config.endpoint.as_deref(),
                config.bucket.as_deref(),
                config.azure.as_ref(),
            )
            .map_err(unbuilt)?;
            if let Some(fallback) = &config.fallback {
                let fallback = remote_store(
                    fallback.endpoint.as_deref(),
                    fallback.bucket.as_deref(),
                    fallback.azure.as_ref(),
                )
                .map_err(unbuilt)?;
                store = store.with_fallback(fallback);
            }
            (
                store.for_collection(collection_id),
                ScanMode::Remote { prefix_pattern },
            )
        };

        let grid_cache = GridCache::new(config.effective_grid_cache_mb());
        let mut message_cache =
            message_cache::MessageCache::new(config.effective_message_cache_mb());
        if config.prewarm || config.read_ahead > 0 {
            // Filled ahead of its reads, by the pre-warm or a map's
            // read-ahead: its churn reports say so (#1335), and elastic
            // memory neither lends nor decays it (#1314).
            message_cache = message_cache.map(message_cache::MessageCache::prewarmed);
        }
        let prewarm = prewarm::Prewarm::new(config.prewarm, message_cache.as_ref());
        let read_ahead = readahead::ReadAhead::new(config.read_ahead, message_cache.as_ref());

        let index_format = index::IndexFormat::from_config(config.index_format.as_deref())
            .ok_or_else(|| {
                DataServerError::Config(format!(
                    "Collection '{collection_id}': invalid grib index_format"
                ))
            })?;

        let mut engine = Self {
            collection_id: collection_id.to_string(),
            family: None,
            source: Arc::new(GribSource {
                config: config.clone(),
                catalog: ArcSwap::new(Arc::new(Catalog::new())),
                store,
                scan_mode,
                grid_cache,
                message_cache,
                point_index: point_index::PointIndex::new(config.effective_point_index_cache_mb()),
                point_fields: point_index::PointFields::default(),
                point_fetches: point_index::PointFetches::default(),
                undecodable: reader::Undecodable::default(),
                prewarm,
                read_ahead,
                background_gets: prewarm::BackgroundGets::default(),
                shutdown: Shutdown::new(),
                param_filter: config.parameters.clone(),
                time_window,
                known_indexes: Mutex::default(),
                passed_over: Mutex::default(),
                refused: Mutex::default(),
                restored: Mutex::default(),
                state: None,
                settled_prefixes: Mutex::new(HashSet::new()),
                last_full_scan: Mutex::new(None),
                publication: Mutex::default(),
                schedule,
                deferred_indexes: Mutex::default(),
                evicted_indexes: Mutex::default(),
                index_format,
                param_meta: RwLock::new(ParamMetadataCache::default()),
                probe_cursor: Mutex::new(None),
                discovery: RwLock::new(discovery::Discovery::default()),
                grid_demand: discovery::demand_slot("grid_cache", collection_id),
                message_demand: discovery::demand_slot("grib_message_cache", collection_id),
                message_keep: discovery::keep_slot("grib_message_cache", collection_id),
            }),
        };

        // A snapshot saves reading index files; a source without any has
        // nothing to restore, and finds its files again by name.
        let indexed = !matches!(engine.source.scan_mode, ScanMode::Files(_));
        if let Some(store) = state.filter(|_| indexed) {
            let writer = engine.restore_state(store);
            Arc::get_mut(&mut engine.source)
                .expect("the source is not shared before the build returns")
                .state = Some(Mutex::new(writer));
        }

        engine.refresh_discovery();
        Ok(engine)
    }

    /// Run the poll loop. Call from a spawned tokio task.
    pub async fn poll_loop(&self) {
        if let ScanMode::Files(files) = &self.source.scan_mode {
            if let Some(wis2) = files.wis2() {
                return wis2.run(self, files, &self.source.shutdown).await;
            }
        }
        let interval = std::time::Duration::from_secs(self.source.config.poll_interval_secs);
        let mut ticker = self.source.shutdown.ticker(interval, FirstTick::Skip);
        while ticker.tick().await {
            if let Err(e) = self.scan_once() {
                tracing::warn!(
                    "Collection '{}': GRIB poll failed: {}",
                    self.collection_id,
                    e
                );
            }
            // The catalog snapshot (#1559), on this runtime, rate-limited by
            // its write policy.
            self.write_state(false);
        }
        tracing::info!(
            "Collection '{}': GRIB poll loop shutting down",
            self.collection_id
        );
    }

    /// Signal the poll loop to stop and, with a state store, flush the
    /// catalog snapshot (#1559), so a restart fetches none of the index
    /// files read since the last periodic write. The flush is one encode
    /// and save, about 40 ms for three IFS runs: it never waits for a scan
    /// in progress, whose reads only the next restart then makes again.
    pub fn shutdown(&self) {
        self.source.shutdown.shutdown();
        self.write_state(true);
    }

    /// Perform one scan cycle: list index files across multiple dates and
    /// run hours, parse new ones, merge into the catalog. The poll loop's
    /// body: blocking storage I/O, for the poll runtime (Critical Rules 6
    /// and 7) or a test, never a request handler.
    pub fn scan_once(&self) -> Result<(), DataServerError> {
        self.scan_at(Utc::now())
    }

    fn scan_at(&self, now: DateTime<Utc>) -> Result<(), DataServerError> {
        if let ScanMode::Files(files) = &self.source.scan_mode {
            return self.scan_files(files, now);
        }
        // A scan's LISTs and index reads are background work (#1530): no
        // request waits on them, so they hold at most half a bucket's
        // permits and leave requests room.
        let scan_store = self.source.store.clone().for_background();
        let (index_suffix, data_suffix) = suffixes(&self.source.config);
        // Generate all prefixes to scan. Remote: expand over recent dates × run
        // hours, newest-first (skipping future runs). Local: a single literal
        // prefix (static data — no date/run templating).
        let prefixes = match &self.source.scan_mode {
            ScanMode::Remote { prefix_pattern } => build_scan_prefixes(
                prefix_pattern,
                now,
                self.source.config.effective_run_hours(),
            )?,
            ScanMode::FixedPrefix { prefix } => vec![RunPrefix {
                reference_time: now,
                prefix: prefix.clone(),
            }],
            ScanMode::Files(_) => Vec::new(),
        };

        // Optional filename substring filter. Applied in addition to the
        // index suffix match so that, for example, a GFS atmos directory
        // containing pgrb2.0p25 / pgrb2.0p50 / pgrb2b / goessimpgrb2 can be
        // narrowed to just the 0.25-degree product.
        let filename_contains = self.source.config.filename_contains.as_deref();

        // Cap how many runs we actually scan. `max_runs` is the number of
        // runs we want to keep in the catalog; there is no point scanning
        // older prefixes that would immediately be evicted. We iterate
        // prefixes newest-first and stop after collecting hits from exactly
        // that many runs, one more while the newest is still publishing, or
        // on a cold start, which cannot tell whether it is: it is kept on top
        // of them (#1562), so a start while a run publishes lists the run it is
        // about to replace too. A restart whose snapshot says the newest run
        // has finished lists no more than `max_runs`, once the newest prefix
        // with files shows it still is the newest (#1603). A settled run
        // prefix the scan skips counts as one of them, as when it was listed
        // (#1567): otherwise each poll after a restart would list, read and
        // evict the run below the runs it settled, walking back through the
        // scan window.
        //
        // Without `max_runs` set, we fall back to listing every prefix.
        let empty = self.source.catalog.load().runs.is_empty();
        let (publishing, finished_run) = {
            let publication = self
                .source
                .publication
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (publication.publishing(now), publication.finished_run())
        };
        let max_runs = self.source.config.max_runs;
        let mut scan_budget =
            max_runs.map(|max_runs| max_runs.saturating_add(usize::from(empty || publishing)));

        // Collect all index files across all prefixes, iterating newest-first
        // and stopping once we have collected enough runs to satisfy
        // `max_runs`.
        // Each with the rank of its run prefix, newest first, and its version
        // as listed.
        let mut all_index_paths: Vec<(
            usize,
            ds_storage::object_store::path::Path,
            publication::Version,
        )> = Vec::new();
        // The newest run prefix's index files as listed (#1562).
        let mut newest_listed: Option<HashMap<String, publication::Version>> = None;
        let mut runs_with_hits = 0usize;
        // The runs the scan budget counts: each prefix listed with files,
        // and each settled one skipped (#1567).
        let mut runs_counted = 0usize;
        let mut listed_prefixes = 0usize;
        // The prefixes listed in full: a file the catalog snapshot holds
        // below one, not listed, is gone from the store (#1559).
        let mut listed_in_full: Vec<ds_storage::object_store::path::Path> = Vec::new();
        let mut skipped_settled = 0usize;
        // Run prefixes we've already fully scanned and that are no longer the
        // newest run are "settled": NWP runs publish sequentially, so an older
        // run is static and re-listing its hundreds of step files every poll is
        // wasted work (and wasted `block_in_place` round-trips — #221). We skip
        // them and only list unknown prefixes (new / not-yet-published runs)
        // plus the newest run still gaining steps. Prefixes with hits this scan
        // are collected newest-first; after the loop all but the newest are
        // settled.
        // Periodically force a full re-list so late/corrected step files added
        // to an already-settled run are still picked up (bounded by
        // SETTLED_REVALIDATE_INTERVAL).
        // Pace full revalidation independently of individual listing failures;
        // the newest run is still retried on every poll.
        let force_full = self
            .source
            .last_full_scan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|t| t.elapsed() >= SETTLED_REVALIDATE_INTERVAL);
        let settled_snapshot = self
            .source
            .settled_prefixes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut listed_with_hits: Vec<String> = Vec::new();
        for (rank, RunPrefix { prefix, .. }) in prefixes.iter().enumerate() {
            if let Some(budget) = scan_budget {
                if runs_counted >= budget {
                    break;
                }
            }
            if !force_full && settled_snapshot.contains(prefix) {
                skipped_settled += 1;
                runs_counted += 1;
                continue;
            }
            listed_prefixes += 1;
            let obj_prefix = ds_storage::object_store::path::Path::from(prefix.as_str());
            let mut hits_in_this_prefix = 0usize;
            let mut versions = HashMap::new();
            match scan_store.list(&obj_prefix) {
                Ok(objects) => {
                    listed_in_full.push(obj_prefix.clone());
                    for obj in objects {
                        let loc = obj.location.as_ref();
                        // A publisher's in-progress `.name.index` is not an
                        // index yet: once parsed it would be marked known
                        // under its temporary name (#1009). Nor is one in a
                        // hidden folder below the prefix, where rsync
                        // `--delay-updates` stages files under their final
                        // names: the LIST is recursive (#1029).
                        if !loc.ends_with(index_suffix)
                            || temp_files::is_temporary_below(obj_prefix.as_ref(), loc)
                        {
                            continue;
                        }
                        if let Some(needle) = filename_contains {
                            if !loc.contains(needle) {
                                continue;
                            }
                        }
                        // Two sources' copies have modification times of
                        // their own: a listing from the other is no
                        // rewritten index (#1560).
                        let modified = if scan_store.has_fallback() {
                            DateTime::UNIX_EPOCH
                        } else {
                            obj.last_modified
                        };
                        let version = (obj.size, modified);
                        if listed_with_hits.is_empty() {
                            versions.insert(loc.to_owned(), version);
                        }
                        all_index_paths.push((rank, obj.location, version));
                        hits_in_this_prefix += 1;
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        "Collection '{}': failed to list prefix '{}': {}",
                        self.collection_id,
                        prefix,
                        e
                    );
                }
            }
            if hits_in_this_prefix > 0 {
                // The newest run is the first listed with files (#1562).
                if listed_with_hits.is_empty() {
                    let still_newest = |run| {
                        let restored = self.source.restored.lock();
                        restored
                            .unwrap_or_else(|e| e.into_inner())
                            .holds_run(run, &versions)
                    };
                    if empty && finished_run.is_some_and(still_newest) {
                        scan_budget = max_runs;
                    }
                    newest_listed = Some(versions);
                }
                runs_with_hits += 1;
                runs_counted += 1;
                listed_with_hits.push(prefix.clone());
            }
        }

        // Settle every run we listed with hits except the newest (first in the
        // newest-first iteration order), which may still be gaining steps,
        // and any whose indexes this scan left unread for a source that kept
        // refusing reads (#1530): the next poll lists it again and reads them.
        // Prune the settled set to the current scan window so it cannot grow
        // unbounded as old runs age out (and so a prefix that ever reappears is
        // rescanned).
        let settle = |unread: &[ds_storage::object_store::path::Path]| {
            let window: HashSet<&str> = prefixes.iter().map(|run| run.prefix.as_str()).collect();
            let mut settled = self
                .source
                .settled_prefixes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            settle_completed_runs(&mut settled, &listed_with_hits, &window, unread);
        };

        // Reset the re-validation clock after a forced full pass. The clock
        // only *paces* a best-effort hourly re-list of settled runs to catch
        // late/corrected steps; it is intentionally not conditioned on per-
        // prefix list success. A transient outage during the one forced scan
        // in an interval simply defers re-validation to the next interval —
        // harmless, because the newest (unsettled) run is still listed every
        // poll regardless. (Conditioning the reset on "no list errors" instead
        // lets a single chronically-unreachable prefix pin force_full on
        // forever, defeating the settled-skip optimization entirely.)
        if force_full {
            *self
                .source
                .last_full_scan
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        tracing::debug!(
            "Collection '{}': listed {}/{} prefixes ({} settled, skipped), {} runs produced hits, {} candidate index files",
            self.collection_id,
            listed_prefixes,
            prefixes.len(),
            skipped_settled,
            runs_with_hits,
            all_index_paths.len()
        );

        if all_index_paths.is_empty() {
            tracing::debug!(
                "Collection '{}': no index files found in {} prefixes",
                self.collection_id,
                prefixes.len()
            );
        }

        // Filter to only new index files (not seen before), the newest
        // run's first and each run's in step order (#1530): a scan the
        // source stops leaves the oldest unread, not the newest. Runs are
        // known by their prefix here; a fixed-prefix source, local or a
        // remote `data_path`, has one, so its indexes go in path order
        // only: it is static data, whose runs are all there at once.
        // Nor an evicted run's index listed unchanged (#1567). One the
        // catalog snapshot holds as listed is taken from it, not read
        // (#1559), but merged in the same order. Nor one read before that
        // the `parameters` filter emptied or whose step is still outside
        // the time window.
        // Nor one listed over MAX_INDEX_BYTES (#1613), logged once. It joins
        // the evicted ones, not `passed_over`: never read, it has no run or
        // step, and it must not count as read. Nor one that gave no entries
        // when it was read, for the same reason in a memory of its own,
        // `refused`.
        let window = self.source.time_window.as_ref().map(|tw| tw.to_range(now));
        let in_window =
            |valid: DateTime<Utc>| window.is_none_or(|(start, end)| start <= valid && valid <= end);
        let mut new_paths = Vec::new();
        let mut oversized: Option<(usize, &str, u64)> = None;
        {
            let known = self
                .source
                .known_indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut evicted = self
                .source
                .evicted_indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut restored = self
                .source
                .restored
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut passed_over = self
                .source
                .passed_over
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut refused = self
                .source
                .refused
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (rank, path, version) in &all_index_paths {
                if known.contains_key(path.as_ref())
                    || passed_over.skips(path.as_ref(), *version, now, in_window)
                    || refused.skips(path.as_ref(), *version, now)
                {
                    continue;
                }
                match evicted.get_mut(path.as_ref()) {
                    Some((evicted_version, listed)) if evicted_version == version => {
                        *listed = now;
                        continue;
                    }
                    Some(_) => {
                        // Written again: perhaps a newer run's.
                        evicted.remove(path.as_ref());
                    }
                    None => {}
                }
                if version.0 > MAX_INDEX_BYTES {
                    evicted.insert(path.as_ref().to_string(), (*version, now));
                    oversized.get_or_insert((0, path.as_ref(), version.0)).0 += 1;
                    tracing::debug!(
                        "Collection '{}': index file {path} is {} bytes; not read",
                        self.collection_id,
                        version.0
                    );
                    continue;
                }
                let snapshot = restored.take(path.as_ref(), *version);
                new_paths.push((*rank, path.clone(), *version, snapshot));
            }
            evicted.retain(|_, (_, listed)| now - *listed < EVICTED_MEMORY);
            passed_over.forget_unlisted(
                &listed_in_full,
                all_index_paths.iter().map(|(_, path, _)| path.as_ref()),
                now,
            );
            refused.forget_unlisted(
                &listed_in_full,
                all_index_paths.iter().map(|(_, path, _)| path.as_ref()),
                now,
            );
            restored.forget_below(&listed_in_full);
            restored.expire(now);
        }
        if let Some((count, path, bytes)) = oversized {
            tracing::warn!(
                "Collection '{}': skipping {count} index file(s) over the \
                 {MAX_INDEX_BYTES}-byte limit until they change, first {path} of {bytes} \
                 bytes; does 'index_suffix' name index files?",
                self.collection_id
            );
        }
        new_paths.sort_by(|(a_run, a, ..), (b_run, b, ..)| {
            a_run
                .cmp(b_run)
                .then_with(|| natural_order(a.as_ref(), b.as_ref()))
        });
        // Each new index file, its version as listed and its entries: the
        // snapshot's, or those read below.
        let mut new_paths: Vec<(
            ds_storage::object_store::path::Path,
            publication::Version,
            Option<index::IndexResult>,
        )> = new_paths
            .into_iter()
            .map(|(_, path, version, snapshot)| (path, version, snapshot))
            .collect();
        let from_snapshot = new_paths.iter().filter(|(.., e)| e.is_some()).count();

        if new_paths.is_empty() {
            tracing::debug!(
                "Collection '{}': no new index files ({} already known)",
                self.collection_id,
                all_index_paths.len()
            );
            // Metadata work is independent of discovery. With retention enabled,
            // continue below so existing steps can expire even during an outage.
            // So does the run kept on top of `max_runs` once the newest has
            // finished publishing (#1562): no new index says it has.
            let over_max_runs = self.source.config.max_runs.is_some_and(|max_runs| {
                let catalog = self.source.catalog.load();
                let publishing = self.observe_publication(
                    now,
                    &catalog,
                    &HashMap::new(),
                    newest_listed.as_ref(),
                    (index_suffix, data_suffix),
                );
                catalog.runs.len() > max_runs.saturating_add(usize::from(publishing))
            });
            if self.source.time_window.is_none() && !over_max_runs {
                settle(&[]);
                self.probe_new_parameters();
                // A pre-warm paused while the source backed off resumes
                // (#1530).
                self.resume_prewarm();
                return Ok(());
            }
        }

        tracing::debug!(
            "Collection '{}': found {} new index files ({} total; listed {}/{} prefixes)",
            self.collection_id,
            new_paths.len(),
            all_index_paths.len(),
            listed_prefixes,
            prefixes.len()
        );

        // Start from existing catalog for incremental merge
        let previous = self.source.catalog.load_full();
        let mut new_catalog = (*previous).clone();
        let mut ambiguities = diagnostics::IndexAmbiguities::default();

        // Fetch one bounded chunk at a time: get_many retains the completed
        // bodies until it returns. Results are in input order, preserving the
        // sorted merge order even when downloads finish out of order. The
        // reads in flight are the source's: an S3 bucket's request limit,
        // which its `SlowDown`s cut, bounds them below the chunk (#1530).
        // Once a chunk's own read failed, a timeout included, while the
        // source backs off, the scan reads no more: a bucket refusing GETs
        // refuses the next chunk too, and each read would spend its retries
        // on it. The collection keeps what it has; the chunk's failed
        // indexes and the rest are unread, so their runs stay unsettled and
        // the next poll reads them.
        let mut refused = false;
        let mut unread: Vec<ds_storage::object_store::path::Path> = Vec::new();
        // The index files to read: not those taken from the snapshot.
        let to_read: Vec<usize> = new_paths
            .iter()
            .enumerate()
            .filter_map(|(i, (.., entries))| entries.is_none().then_some(i))
            .collect();
        let mut read = 0usize;
        for chunk in to_read.chunks(INDEX_FETCH_CONCURRENCY) {
            let paths: Vec<ds_storage::object_store::path::Path> =
                chunk.iter().map(|&i| new_paths[i].0.clone()).collect();
            if refused {
                unread.extend(paths);
                continue;
            }
            let mut failed: Vec<ds_storage::object_store::path::Path> = Vec::new();
            // No HEAD per sidecar: the indexes are already listed and only
            // their contents are needed. Each GET keeps its own timeout, and
            // the size limit again, for a file larger than it was listed.
            let results = match scan_store.get_many_capped(
                &paths,
                INDEX_FETCH_CONCURRENCY,
                Some(MAX_INDEX_BYTES),
                ds_storage::FetchBudget::Request,
            ) {
                Ok(results) => results,
                Err(e) => {
                    tracing::warn!(
                        "Collection '{}': index batch fetch failed: {}",
                        self.collection_id,
                        e
                    );
                    failed.extend_from_slice(&paths);
                    Vec::new()
                }
            };
            for ((&i, path), result) in chunk.iter().zip(&paths).zip(results) {
                let body = match result {
                    Ok(body) => body,
                    Err(e) => {
                        failed.push(path.clone());
                        tracing::warn!(
                            "Collection '{}': failed to read index file {}: {}",
                            self.collection_id,
                            path,
                            e
                        );
                        continue;
                    }
                };

                // Parse the sidecar; a wgrib2 tail length is resolved on fetch.
                let format = self.source.index_format;
                let parsed = match &body {
                    Capped::Read(bytes) => std::str::from_utf8(bytes)
                        .map_err(|_| "it is not text".to_owned())
                        .and_then(|content| Self::parse_index(format, path.as_ref(), content)),
                    Capped::Over { size, cap } => Err(format!(
                        "it is {size} bytes, more than it was listed with, and exceeds the \
                         {cap}-byte limit"
                    )),
                };
                let mut refused_files = self
                    .source
                    .refused
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut parsed = match parsed {
                    Ok(parsed) => {
                        refused_files.remove(path.as_ref());
                        parsed
                    }
                    Err(reason) => {
                        // A file refused is not a failed read: the source
                        // answered, and no later chunk waits for it.
                        let id = &self.collection_id;
                        if refused_files.insert(path.as_ref(), new_paths[i].1, now) {
                            tracing::warn!(
                                "Collection '{id}': skipping index file {path} until it \
                                 changes: {reason}"
                            );
                        } else {
                            tracing::debug!(
                                "Collection '{id}': index file {path} is still refused: {reason}"
                            );
                        }
                        continue;
                    }
                };
                drop(refused_files);

                // Filter messages if param_filter is set
                if let Some(filter) = &self.source.param_filter {
                    parsed.messages.retain(|m| {
                        filter
                            .iter()
                            .any(|p| *p == m.param || m.step_kind.parameter_name(p) == m.param)
                    });
                }
                new_paths[i].2 = Some(parsed);
                read += 1;
            }
            refused = !failed.is_empty() && self.source_backing_off();
            if refused {
                unread.extend(failed);
            }
        }
        if from_snapshot > 0 {
            tracing::info!(
                "Collection '{}': {} index file(s) taken from the catalog snapshot, {} read",
                self.collection_id,
                from_snapshot,
                read
            );
        }

        // Merge what was read and what the snapshot held, in the sorted
        // order, whatever was read when.
        let candidates = new_paths.len();
        let undo = UnpublishedScan {
            source: &self.source,
            previous: &previous,
        };
        {
            let mut known = self
                .source
                .known_indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut passed_over = self
                .source
                .passed_over
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (path, version, entries) in new_paths {
                let Some(index::IndexResult {
                    reference_time: ref_time,
                    step,
                    mut messages,
                }) = entries
                else {
                    continue;
                };

                // The filter kept nothing: no step to serve from this file,
                // and none to advertise unless another file gives it data.
                if messages.is_empty() {
                    passed_over.insert(
                        path.as_ref().to_owned(),
                        version,
                        (ref_time, step),
                        passed_over::Why::Filter,
                        now,
                    );
                    continue;
                }

                // Derive GRIB file URL from index file path
                let grib_url = path.as_ref().replace(index_suffix, data_suffix);

                if self.source.index_format == index::IndexFormat::Wgrib2 {
                    ambiguities.record(
                        &grib_url,
                        &messages,
                        self.source.config.level_types.as_deref(),
                    );
                }

                let origin: Arc<str> = Arc::from(grib_url.as_str());
                for message in &mut messages {
                    message.source_url = Some(origin.clone());
                }

                let run = new_catalog
                    .runs
                    .entry(ref_time)
                    .or_insert_with(|| ForecastRun {
                        reference_time: ref_time,
                        steps: BTreeMap::new(),
                    });

                // Providers may publish separate surface/pressure/model files,
                // or one file per parameter, for the same valid time.
                run.steps
                    .entry(step)
                    .or_insert_with(|| StepFile {
                        grib_url,
                        messages: Vec::new(),
                        unpublished: Vec::new(),
                    })
                    .messages
                    .extend(messages);

                // Mark as known, with its version as listed.
                known.insert(path.as_ref().to_string(), version);
            }
        }
        if !unread.is_empty() {
            tracing::warn!(
                "Collection '{}': its source throttles (503 SlowDown or 429) and \
                 refused index reads; {} of {} new index files wait for the next poll",
                self.collection_id,
                unread.len(),
                candidates
            );
        }
        settle(&unread);
        *self
            .source
            .deferred_indexes
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            unread.iter().map(|path| path.as_ref().to_owned()).collect();

        ambiguities.emit(&self.collection_id);

        // Apply time_window filtering: remove steps whose valid times fall
        // outside the window, keeping the data files of those removed, with their run
        // and step.
        let mut outside: HashMap<String, (DateTime<Utc>, Step)> = HashMap::new();
        if window.is_some() {
            for run in new_catalog.runs.values_mut() {
                let reference_time = run.reference_time;
                run.steps.retain(|&step, file| {
                    let keep = in_window(step.valid_time(reference_time));
                    if !keep {
                        for url in step_data_files(file) {
                            if !outside.contains_key(url) {
                                outside.insert(url.to_owned(), (reference_time, step));
                            }
                        }
                    }
                    keep
                });
            }
            // Remove runs that have no steps left
            new_catalog.runs.retain(|_, run| !run.steps.is_empty());
        }

        // Apply max_runs eviction: the newest run, while it publishes, is
        // kept on top of `max_runs` (#1562).
        let mut evicted_runs = Vec::new();
        if let Some(max_runs) = self.source.config.max_runs {
            let publishing = self.observe_publication(
                now,
                &new_catalog,
                &outside,
                newest_listed.as_ref(),
                (index_suffix, data_suffix),
            );
            evicted_runs = new_catalog.evict(max_runs, publishing);
        }

        // Clean up known_indexes: remove entries for runs that were evicted.
        // An index of a run `max_runs` evicted that this scan listed is
        // remembered as listed, and not read again while listed unchanged
        // (#1567), and so is one the time window dropped, until its step
        // comes into the window.
        {
            let mut known = self
                .source
                .known_indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let valid_prefixes = data_files(new_catalog.runs.values());
            let evicted_files = data_files(&evicted_runs);
            let listed: HashMap<&str, publication::Version> = if evicted_files.is_empty() {
                HashMap::new()
            } else {
                all_index_paths
                    .iter()
                    .map(|(_, path, version)| (path.as_ref(), *version))
                    .collect()
            };
            let mut evicted = self
                .source
                .evicted_indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut passed_over = self
                .source
                .passed_over
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            known.retain(|path, version| {
                // Keep if the corresponding grib URL is still in the catalog
                let grib_path = path.replace(index_suffix, data_suffix);
                if valid_prefixes.contains(grib_path.as_str()) {
                    return true;
                }
                if let Some(&step) = outside.get(&grib_path) {
                    let why = passed_over::Why::Window;
                    passed_over.insert(path.clone(), *version, step, why, now);
                    return false;
                }
                if evicted_files.contains(grib_path.as_str()) {
                    if let Some(&version) = listed.get(path.as_str()) {
                        evicted.insert(path.clone(), (version, now));
                    }
                }
                false
            });
        }

        let total_steps: usize = new_catalog.runs.values().map(|r| r.steps.len()).sum();
        let filtered = self
            .source
            .passed_over
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filtered()
            .count();
        tracing::info!(
            "Collection '{}': catalog updated: {} runs, {} total steps; {} index file(s) \
             hold none of the configured parameters",
            self.collection_id,
            new_catalog.runs.len(),
            total_steps,
            filtered
        );

        new_catalog.refresh_metadata();
        new_catalog.refresh_families(
            self.source
                .config
                .level_types
                .as_deref()
                .unwrap_or_default(),
        );
        self.publish_catalog(new_catalog);
        std::mem::forget(undo);

        // Probe one message per advertised parameter, in the newest run that
        // has it, to populate the parameter metadata cache. Without this, the EDR
        // /collections endpoint returns empty labels/units until the first
        // actual query is served.
        self.probe_new_parameters();

        // Fetch the new steps' messages of what position queries read
        // (#1335), so their first query of the new run reads none.
        self.prewarm_new_steps(&previous);

        Ok(())
    }

    /// Record a scan at `now` of `catalog` (#1562), from which `time_window`
    /// just dropped the data files `outside`, each with its run and step, and
    /// whose newest run prefix listed `listed`, and return whether the
    /// catalog's newest run is still publishing: see
    /// [`publication::Publication::observe`]. An index file
    /// is the newest run's when its data file, the path with `suffixes`'
    /// index suffix replaced by its data suffix, is one of that run's, or
    /// when it was read as that run's and nothing of it kept.
    ///
    /// A run with every step `expected_steps` names for its run hour read,
    /// and no listed index left unread by a back-off, has finished at once
    /// (#1569). One that ends its grace without them all logs a WARN naming
    /// those missing: the schedule is out of date, or the run incomplete.
    fn observe_publication(
        &self,
        now: DateTime<Utc>,
        catalog: &Catalog,
        outside: &HashMap<String, (DateTime<Utc>, Step)>,
        listed: Option<&HashMap<String, publication::Version>>,
        (index_suffix, data_suffix): (&str, &str),
    ) -> bool {
        let newest = catalog.latest_run();
        let known = self
            .source
            .known_indexes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let passed_over = self
            .source
            .passed_over
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Built only for a new or rewritten file.
        let urls = std::cell::OnceCell::new();
        let in_newest = |path: &str| match passed_over.run(path) {
            Some(run) => newest.is_some_and(|newest| newest.reference_time == run),
            None => urls
                .get_or_init(|| data_files(newest))
                .contains(path.replace(index_suffix, data_suffix).as_str()),
        };
        let deferred = self
            .source
            .deferred_indexes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let read = |path: &str| known.contains_key(path) || passed_over.contains(path);
        let mut publication = self
            .source
            .publication
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let unfinished = publication.unfinished_run();
        let publishing = publication.observe(
            now,
            newest.map(|run| run.reference_time),
            listed,
            publication::Reads {
                read,
                deferred: |path: &str| deferred.contains(path),
                in_newest,
            },
        );

        let Some(newest) = newest else {
            return publishing;
        };
        let run = newest.reference_time;
        let grace_ended = !publishing && unfinished == Some(run);
        if !publishing && !grace_ended {
            return false;
        }
        let Some(expected) = self.source.schedule.of(run) else {
            return publishing;
        };
        let mut steps: HashSet<Step> = passed_over.steps_of(run).collect();
        let dropped = outside.values().filter(|(of, _)| *of == run);
        steps.extend(dropped.map(|&(_, step)| step));
        let missing: Vec<Step> = expected
            .iter()
            .filter(|step| !newest.steps.contains_key(step) && !steps.contains(step))
            .copied()
            .collect();
        if grace_ended {
            if !missing.is_empty() {
                tracing::warn!(
                    "Collection '{}': the {} run has had no new index file for {} minutes and \
                     counts as finished without {} of its {} expected_steps: {}",
                    self.collection_id,
                    instances::format_instance_id(run),
                    publication::PUBLISHING_GRACE.num_minutes(),
                    missing.len(),
                    expected.len(),
                    publication::listed_steps(&missing)
                );
            }
            return false;
        }
        let waiting = listed.is_some_and(|listed| {
            let mut paths = listed.keys();
            paths.any(|path| deferred.contains(path) && !read(path))
        });
        if !missing.is_empty() || waiting {
            return true;
        }
        publication.finish();
        tracing::info!(
            "Collection '{}': the {} run has all {} of its expected_steps",
            self.collection_id,
            instances::format_instance_id(run),
            expected.len()
        );
        false
    }

    /// For each advertised parameter whose key (that of the newest run that
    /// has it) has not yet been seen, read the message headers via
    /// byte-range so the WMO triple populates the parameter metadata cache.
    ///
    /// Any failures are logged and swallowed — the probe is best-effort and
    /// the metadata cache will eventually fill in as real queries land on
    /// the missing parameters anyway. None while the source backs off
    /// (#1530): a bucket refusing GETs would refuse the probes too, each
    /// through its retries; a poll after the back-off probes them.
    fn probe_new_parameters(&self) {
        if self.source_backing_off() {
            tracing::debug!(
                "Collection '{}': no metadata probes while the source backs off",
                self.collection_id
            );
            return;
        }
        let catalog = self.source.catalog.load_full();
        let catalogs: Vec<&Catalog> = if self.source.config.level_types.is_some() {
            catalog.families.values().map(AsRef::as_ref).collect()
        } else {
            vec![&catalog]
        };
        let geometry_probes = self.geometry_probes(&catalog);
        let geometry_ids: HashSet<_> = geometry_probes
            .iter()
            .map(|&(file, entry)| (file.message_url(entry), entry.offset))
            .collect();
        let mut todo = {
            let cache = self
                .source
                .param_meta
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let mut todo = BTreeMap::new();
            for catalog in catalogs {
                // Each advertised parameter at the key of the newest run
                // that has it: one only an older run still has needs its
                // label and unit too (#1026).
                for (name, key) in catalog
                    .advertised_keys()
                    .iter()
                    .filter(|(_, key)| !cache.by_level.contains_key(*key))
                {
                    let found = catalog
                        .runs
                        .values()
                        .rev()
                        .filter(|run| {
                            catalog
                                .parameter_keys(&run.reference_time)
                                .and_then(|keys| keys.get(name))
                                == Some(key)
                        })
                        .flat_map(|run| run.steps.values())
                        .find_map(|sf| {
                            sf.messages.iter().find(|m| key.matches(m)).map(|m| (sf, m))
                        });
                    if let Some((sf, m)) = found {
                        todo.insert(
                            format!("{}:{}:{:?}", key.param, key.levtype, key.level),
                            (sf, m),
                        );
                    }
                }
            }
            for (file, entry) in geometry_probes {
                todo.insert(
                    format!("~geometry:{}:{}", file.message_url(entry), entry.offset),
                    (file, entry),
                );
            }
            let mut seen = HashSet::new();
            todo.into_iter()
                .filter(|(_, (file, entry))| seen.insert((file.message_url(entry), entry.offset)))
                .collect::<Vec<_>>()
        };

        if todo.is_empty() {
            return;
        }

        tracing::debug!(
            "Collection '{}': probing {} message headers to populate metadata",
            self.collection_id,
            todo.len()
        );

        // Cap the probe budget to avoid a 700-request burst on an unfiltered
        // wgrib2 catalog. Users are expected to set `parameters` when using
        // wgrib2 — see the warning emitted elsewhere.
        const MAX_PROBES_PER_SCAN: usize = 32;
        if let Some(last) = self
            .source
            .probe_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
        {
            let start = todo.partition_point(|(key, _)| key.as_str() <= last);
            let start = start % todo.len();
            todo.rotate_left(start);
        }
        // Publish bounds promptly even when hundreds of parameter labels are
        // pending. Stable ordering preserves the cursor among the other jobs;
        // these (at most four) reads remain inside the same 32-message budget.
        todo.sort_by_key(|(_, (file, entry))| {
            !geometry_ids.contains(&(file.message_url(entry), entry.offset))
        });
        todo.truncate(MAX_PROBES_PER_SCAN);
        let entries: Vec<_> = todo
            .iter()
            .map(|(_, (file, entry))| (file.message_url(entry), *entry))
            .collect();
        // Background work, as the scan's index reads are (#1530).
        let store = self.source.store.clone().for_background();
        let results = metadata::read_batch(&store, &entries);
        // Apply in cursor order, preserving deterministic metadata fallback
        // representatives even when the reads complete out of order.
        let mut changed = false;
        for ((cursor, (file, entry)), result) in todo.into_iter().zip(results) {
            *self
                .source
                .probe_cursor
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(cursor);
            match result {
                Ok(header) => {
                    let meta = header.message;
                    let meshes = &self.source.undecodable.meshes;
                    let geometry = header.mesh.map_or(meta.geometry, |id| meshes.geometry(id));
                    changed |= self.populate_message_metadata(&entry.key(), &meta, entry.step_kind);
                    changed |= self.populate_geometry(file.message_url(entry), entry, geometry);
                }
                Err(e) => tracing::debug!(
                    "Collection '{}': probe for parameter '{}' failed: {e}",
                    self.collection_id,
                    entry.param
                ),
            }
        }
        if changed {
            self.refresh_discovery();
        }
    }

    /// Parse an index file's contents into the engine's catalog shape.
    ///
    /// For `EcmwfJson` this is a straight call into the JSON parser —
    /// lengths are explicit and every message entry has `length = Some(_)`.
    ///
    /// For `Wgrib2` the parser derives lengths from next-record offsets and
    /// leaves the final record with `length = None`. We deliberately do NOT
    /// resolve the tail via a HEAD request here — that would cost one HEAD
    /// per index file during scan (hundreds of serial round-trips) for a
    /// record that users typically never query. Instead, the length is
    /// resolved lazily on the first actual fetch of the tail message.
    ///
    /// `path` names the file in the warnings about what is left out of it.
    /// The error says why a file is refused.
    fn parse_index(
        format: index::IndexFormat,
        path: &str,
        content: &str,
    ) -> Result<index::IndexResult, String> {
        match format {
            index::IndexFormat::EcmwfJson => index::read_ecmwf_json(path, content),
            index::IndexFormat::Wgrib2 => {
                let parsed = wgrib2_index::read_wgrib2(content)?;

                // An index is catalogued at one step, which its messages
                // share, windows by their end. HRRR's sub-hourly files hold
                // four (15 to 60 minutes) and are refused.
                let mut steps = parsed.messages.iter().map(|m| m.nominal_step);
                let nominal_step = steps.next().ok_or("it holds no message")?;
                if let Some(other) = steps.find(|&step| step != nominal_step) {
                    return Err(format!(
                        "it holds several forecast steps ({nominal_step} and {other})"
                    ));
                }

                // Convert ParsedMessage → MessageEntry directly. The tail
                // record keeps `length = None` and is resolved lazily in
                // `fetch_grid` when someone actually asks for it.
                let messages: Vec<catalog::MessageEntry> = parsed
                    .messages
                    .into_iter()
                    .map(|m| catalog::MessageEntry {
                        source_url: None,
                        param: m.step_kind.parameter_name(&m.short_name),
                        step_kind: m.step_kind,
                        levtype: m.levtype.into_owned(),
                        level: m.level,
                        offset: m.offset,
                        length: m.length,
                        at_most: None,
                    })
                    .collect();

                Ok(index::IndexResult {
                    reference_time: parsed.reference_time,
                    step: nominal_step,
                    messages,
                })
            }
        }
    }

    /// [`Self::parse_index`] of a file whose name does not matter.
    #[cfg(test)]
    fn parse_and_resolve(format: index::IndexFormat, content: &str) -> Option<index::IndexResult> {
        Self::parse_index(format, "test.idx", content).ok()
    }

    /// Resolve the run's canonical level exactly; never substitute another
    /// level when that product is absent from an individual forecast step.
    #[cfg(test)]
    fn fetch_grid(
        &self,
        step_file: &StepFile,
        param: &str,
        keys: &ParameterKeys,
    ) -> Result<Arc<DecodedGrid>, DataServerError> {
        let entry = canonical_message(step_file, param, keys.get(param), None)?.unwrap();
        self.fetch_grid_by_entry(step_file.message_url(entry), entry, GridFill::Insert)
    }

    /// The level a map of `name` in `run` is drawn at: the level of the
    /// parameter's own in the run nearest the requested `z` (#1477: WMS
    /// declares `nearestValue="1"`; midway between two, the lower one,
    /// nearer the ground, by `ds_core::vertical::nearest`'s tie rule), else
    /// its own first level; `None` on a view without a vertical axis. Of
    /// the parameter's own levels in the run
    /// ([`Catalog::parameter_levels`], built at scan time), never the run's
    /// union over every parameter nor the union every run together
    /// advertises: a level only other parameters, or only an older run,
    /// have would draw nothing. `render_field`, `content_version_for`
    /// (through `map_message`) and `resolve_elevation` share it, so the map
    /// APIs key their caches on, and GetFeatureInfo queries, the level the
    /// map draws (#1064). EDR's `z` stays exact
    /// ([`Self::selected_levels`]). A parameter without a level in the run
    /// is a 400.
    fn map_level(
        &self,
        catalog: &Catalog,
        run: DateTime<Utc>,
        name: &str,
        z: Option<f64>,
    ) -> Result<Option<f64>, DataServerError> {
        if self.vertical_kind().is_none() {
            return match z {
                None => Ok(None),
                Some(_) => Err(DataServerError::InvalidParameter(
                    "This collection has no vertical axis".into(),
                )),
            };
        }
        // Read in place: every map request, cache hits included, selects
        // its frame's message through here (#1334), and copying a model
        // view's 137 levels would cost each of them. Bottom first.
        let available = catalog.parameter_levels(&run, name);
        let level = match z {
            None => available.first().copied(),
            Some(z) => ds_core::vertical::nearest(available, z, |&&level| level).copied(),
        };
        level.map(Some).ok_or_else(|| {
            DataServerError::InvalidParameter(format!(
                "Parameter '{name}' has no level in this run to draw at; its levels: \
                 {available:?}"
            ))
        })
    }

    /// What a map field of `run`'s `step_file` draws: the message of `parameter`,
    /// else the step's default product ([`map_name`]), at the run's
    /// canonical key moved to the map level ([`Self::map_level`]).
    /// `render_field` and `content_version_for` share it, so a frame's
    /// cache-key version names the message rendered (#1334), or that the
    /// source published none (#1776). From the snapshot, without copying
    /// the run's keys.
    fn map_message<'a>(
        &self,
        catalog: &'a Catalog,
        run: &ForecastRun,
        step_file: &'a StepFile,
        parameter: Option<&'a str>,
        z: Option<f64>,
    ) -> Result<Drawn<'a>, DataServerError> {
        let name = map_name(step_file, parameter);
        let level = self.map_level(catalog, run.reference_time, name, z)?;
        let key = catalog
            .parameter_keys(&run.reference_time)
            .and_then(|keys| keys.get(name));
        let entry = canonical_message(step_file, name, key, level)?;
        Ok(entry.map_or(Drawn::Unpublished, |entry| {
            Drawn::Message(MapMessage {
                name,
                entry,
                url: step_file.message_url(entry),
            })
        }))
    }

    /// One map field of `run`'s `step_file`: `parameter` (else the step's
    /// default product) at the level `map_level` selects: the parameter's
    /// own level in the run nearest the requested one, else its first,
    /// resampled onto the request in display units. Nodata where the source
    /// published no such field ([`Drawn::Unpublished`]); a field that cannot
    /// be read is an error, never nodata.
    fn render_field(
        &self,
        catalog: &Catalog,
        run: &ForecastRun,
        step_file: &StepFile,
        parameter: Option<&str>,
        field: &MapField<'_>,
    ) -> Result<RasterTile, DataServerError> {
        let drawn = match self.map_message(catalog, run, step_file, parameter, field.z)? {
            Drawn::Message(message) => message,
            Drawn::Unpublished => {
                let pixels = field.width as usize * field.height as usize;
                return Ok(RasterTile {
                    width: field.width,
                    height: field.height,
                    values: RasterValues::F32 {
                        data: vec![f32::NAN; pixels],
                        nodata: None,
                    },
                });
            }
        };
        let grid = self.fetch_grid_by_entry(drawn.url, drawn.entry, GridFill::Insert)?;

        // Apply unit conversion so colormap ranges use display units.
        // fetch_grid_by_entry populates the metadata cache from the decoded
        // message's WMO triple on first decode, so this lookup is safe here.
        // The message's own key is its run's canonical key at the map level.
        let meta = self.param_metadata_at(Some(&drawn.entry.key()), drawn.name);
        let MapField {
            bbox,
            width,
            height,
            output_crs,
            ..
        } = *field;
        // Compact f32 tile (#475): 4 B/px instead of a boxed Option<f64>;
        // the conversion is fused into the sampling pass.
        let data = if meta.display.has_conversion() {
            grid.resample_f32(bbox, width, height, output_crs, |raw| {
                meta.display.convert(raw)
            })
        } else {
            grid.resample_f32(bbox, width, height, output_crs, |raw| raw)
        };

        Ok(RasterTile {
            width,
            height,
            values: RasterValues::F32 { data, nodata: None },
        })
    }

    /// How one EDR query reads its `fields` (#1297), from the view's
    /// published grid geometry (`RasterInfo::grid_size`, an `Arc` clone):
    /// [`runtime::field_concurrency`] jobs at once, and [`GridFill::Bypass`]
    /// when the decoded-grid cache cannot hold all of them
    /// ([`GridCache::holds`]). Before the geometry is published the query
    /// reads as before #1297: four at a time, filling the cache.
    ///
    /// `point_bytes` is the indexed length of the messages a position query
    /// reads through the point index, `None` for other queries: those fetch
    /// whole messages. A position query fetches only parts of them
    /// ([`FieldFetch::Partial`], #1301) when the source has no message cache,
    /// or one that cannot hold them all.
    pub(crate) fn field_plan(&self, fields: usize, point_bytes: Option<u64>) -> FieldPlan {
        let nodes = decoded_nodes(self.raster_info_shared().grid_size);
        let fill = match (&self.source.grid_cache, nodes) {
            (Some(cache), Some(nodes)) if !cache.holds(fields, nodes) => GridFill::Bypass,
            _ => GridFill::Insert,
        };
        let fetch = match (
            point_bytes,
            &self.source.point_index,
            &self.source.message_cache,
        ) {
            (Some(bytes), Some(_), Some(cache)) if !cache.holds(fields, bytes) => {
                FieldFetch::Partial
            }
            (Some(_), Some(_), None) => FieldFetch::Partial,
            _ => FieldFetch::Whole,
        };
        FieldPlan {
            concurrency: runtime::field_concurrency(nodes),
            fill,
            fetch,
        }
    }

    /// One decoded field. [`GridFill::Insert`] shares the fetch with
    /// concurrent readers of the message and keeps the grid in the
    /// decoded-grid cache; [`GridFill::Bypass`] uses a resident grid or
    /// waits for a fill already in flight, else reads the field without
    /// inserting it (#1297). Both fill the compressed-message cache when it
    /// is enabled. Either waits for another reader's fill no longer than the
    /// request's deadline (#1399).
    fn fetch_grid_by_entry(
        &self,
        grib_url: &str,
        entry: &catalog::MessageEntry,
        fill: GridFill,
    ) -> Result<Arc<DecodedGrid>, DataServerError> {
        let load = || {
            let path = ds_storage::object_store::path::Path::from(grib_url);
            let key = message_cache::MessageKey::new(path.as_ref(), entry);
            let undecodable = &self.source.undecodable;
            // A message that failed to decode answers that error again,
            // neither fetched nor decoded.
            undecodable.check(&key)?;
            match &self.source.message_cache {
                Some(cache) => cache.read_with(&self.source.store, &path, entry, undecodable),
                None => reader::fetch_message_bytes(&self.source.store, &path, entry)
                    .and_then(|bytes| undecodable.decode(&key, &bytes, &entry.param)),
            }
            .map(Arc::new)
        };
        let grid = match (&self.source.grid_cache, fill) {
            (Some(cache), GridFill::Insert) => cache.get_or_insert_until(
                grib_url,
                entry.offset,
                ds_core::deadline::current(),
                load,
                || DataServerError::DeadlineExceeded,
            )?,
            (Some(cache), GridFill::Bypass) => {
                // Wait for another reader's fill no longer than the query.
                let wait = ds_core::deadline::current()
                    .map(|end| end.saturating_duration_since(Instant::now()));
                match cache.get_or_join(grib_url, entry.offset, wait) {
                    ds_cache::Joined::Value(grid) => grid,
                    ds_cache::Joined::Absent => load()?,
                    ds_cache::Joined::Timeout => return Err(DataServerError::DeadlineExceeded),
                }
            }
            (None, _) => load()?,
        };
        self.note_grid(grib_url, entry, &grid);
        Ok(grid)
    }

    /// Record what a decoded (or resident) field reports: its parameter
    /// metadata and, for a representative message, its geometry.
    fn note_grid(&self, grib_url: &str, entry: &catalog::MessageEntry, grid: &DecodedGrid) {
        self.populate_metadata(&entry.key(), grid, entry.step_kind);
        if self.populate_geometry(
            grib_url,
            entry,
            metadata::MessageMetadata::from(grid).geometry,
        ) {
            self.refresh_discovery();
        }
    }

    /// Populate the parameter metadata cache from a decoded grid, using the
    /// WMO triple *and* the Code Table 4.5 surface type carried by the
    /// message itself (not a hardcoded short-name table). No-op if the
    /// parameter and level identity are already cached.
    fn populate_metadata(
        &self,
        key: &ParameterKey,
        grid: &DecodedGrid,
        step_kind: wgrib2_index::StepKind,
    ) {
        if self.populate_message_metadata(key, &metadata::MessageMetadata::from(grid), step_kind) {
            self.refresh_discovery();
        }
    }

    fn populate_message_metadata(
        &self,
        key: &ParameterKey,
        message: &metadata::MessageMetadata,
        step_kind: wgrib2_index::StepKind,
    ) -> bool {
        let short_name = &key.param;
        {
            let cache = self
                .source
                .param_meta
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if cache.by_level.contains_key(key) {
                return false;
            }
        }

        let (discipline, category, number) = message.triple;
        let centre = message.centre;
        let mut meta = match units::lookup_with_statistic(
            centre,
            discipline,
            category,
            number,
            message.statistic,
        ) {
            Some(info) => ParamMetadata {
                base_label: info.label.to_string(),
                source_unit: info.source_unit,
                display: units::default_display(info.source_unit),
                first_surface_type: None,
                first_surface_value: None,
                window_qualifier: None,
                triple: None,
                uv_frame: ds_core::wind::VectorFrame::Unknown,
            },
            None => {
                tracing::debug!(
                    "Unknown WMO triple ({centre}, {discipline}, {category}, {number}) \
                     for short name '{short_name}'; falling back to identity conversion"
                );
                ParamMetadata::placeholder(short_name)
            }
        };

        // Attach the surface type from the message headers so that
        // otherwise-identical parameters at different levels (e.g. msl vs
        // sp, both under WMO triple (0, 3, 0) "Pressure") can be told apart
        // in the rendered label.
        meta.window_qualifier = step_kind.qualifier();
        meta.first_surface_type = Some(message.first_surface_type);
        meta.first_surface_value = message.first_surface_value;
        meta.triple = Some(message.triple);
        meta.uv_frame = message.uv_frame;

        let mut cache = self
            .source
            .param_meta
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cache.insert(key.clone(), meta);
        true
    }

    /// Look up cached parameter metadata at the canonical key of the newest
    /// run that has the parameter (#1026). Returns a placeholder (identity
    /// conversion, empty unit string) if the short name has not yet been
    /// populated — typically because its headers have not been read yet.
    fn param_metadata(&self, catalog: &Catalog, short_name: &str) -> ParamMetadata {
        self.param_metadata_for(catalog.advertised_keys(), short_name)
    }

    fn param_metadata_for(&self, keys: &ParameterKeys, short_name: &str) -> ParamMetadata {
        self.param_metadata_at(keys.get(short_name), short_name)
    }

    /// [`Self::param_metadata_for`] at `short_name`'s key itself.
    fn param_metadata_at(&self, key: Option<&ParameterKey>, short_name: &str) -> ParamMetadata {
        let metadata = self
            .source
            .param_meta
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut meta = key
            .and_then(|key| metadata.get(key, self.vertical_kind().is_some()))
            .cloned()
            .unwrap_or_else(|| ParamMetadata::placeholder(short_name));
        // A vertical collection's parameter describes the whole axis. Its
        // level belongs in the domain, not a misleading fixed-level label.
        if self.vertical_kind().is_some() {
            meta.first_surface_type = None;
            meta.first_surface_value = None;
        }
        meta
    }
}

impl ds_poll::PollLoop for GribEngine {
    fn collection_id(&self) -> &str {
        &self.collection_id
    }

    fn lifecycle(&self) -> &ds_poll::Shutdown {
        &self.source.shutdown
    }

    fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.source.config.poll_interval_secs)
    }

    async fn run_poll_loop(&self) {
        self.poll_loop().await;
    }
}

/// Undoes a scan that panicked between marking its index files known and
/// publishing their messages, when dropped. Without it the restarted poll
/// loop would skip those files as read already, and the collection would
/// miss their steps while it looked healthy: the previous catalog serves
/// again, and the next scan lists and reads what it lacks.
struct UnpublishedScan<'a> {
    source: &'a GribSource,
    previous: &'a Arc<Catalog>,
}

impl Drop for UnpublishedScan<'_> {
    fn drop(&mut self) {
        let source = self.source;
        source.catalog.store(self.previous.clone());
        let (index_suffix, data_suffix) = suffixes(&source.config);
        let served = data_files(self.previous.runs.values());
        source
            .known_indexes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|path, _| served.contains(path.replace(index_suffix, data_suffix).as_str()));
        source
            .settled_prefixes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// The request geometry of a map field: everything but the step and the
/// parameter.
#[derive(Clone, Copy)]
struct MapField<'a> {
    bbox: [f64; 4],
    width: u32,
    height: u32,
    output_crs: &'a OutputCrs,
    z: Option<f64>,
}

/// What a map field draws ([`GribEngine::map_message`]).
enum Drawn<'a> {
    Message(MapMessage<'a>),
    /// Nodata: the source published no such field at the step
    /// ([`StepFile::unpublished`], #1776).
    Unpublished,
}

impl<'a> Drawn<'a> {
    fn message(self) -> Option<MapMessage<'a>> {
        match self {
            Self::Message(message) => Some(message),
            Self::Unpublished => None,
        }
    }

    /// The cache-key version of the frame. A frame without a field has one
    /// of its own, so its nodata tiles do not outlive a file that comes
    /// later.
    fn content_version(&self) -> u64 {
        match self {
            Self::Message(message) => message.content_version(),
            Self::Unpublished => 1,
        }
    }
}

/// The message a map field draws.
struct MapMessage<'a> {
    /// The parameter drawn: the requested one, else the step's default.
    name: &'a str,
    entry: &'a catalog::MessageEntry,
    /// The file it is read from ([`StepFile::message_url`]).
    url: &'a str,
}

impl MapMessage<'_> {
    /// The cache-key version of the frame drawing this message (#1334):
    /// the message's identity, its origin, offset and indexed length. A
    /// late file that changes the message a frame draws (another default or
    /// canonical level of its step) changes it; a file at another step or
    /// run does not, so the frames it leaves alone keep their cache
    /// entries. Nonzero: explicit-`TIME` responses still revalidate, since
    /// a newer run can take over a valid time.
    fn content_version(&self) -> u64 {
        let mut hasher = std::hash::DefaultHasher::new();
        (self.url, self.entry.offset, self.entry.size_hint()).hash(&mut hasher);
        // 1 is a frame without a message.
        hasher.finish().max(2)
    }
}

/// `param`'s message in `step_file` at its run's canonical `key`, moved to
/// `level` when one is given: exactly, never another level when that
/// product is absent from an individual forecast step.
///
/// A map reaches it only once the request has been checked: the parameter
/// against what the collection advertises and the run and step against the
/// time (`select_run_step`, whose errors stay the client's 400 and 404),
/// the level against the parameter's own levels in the run (`map_level`).
/// What is still missing here is a fault of the data, an `Engine` error
/// (#1506): a parameter the run selected for it lacks (`key` `None`), or a
/// step without the field at that level, an incomplete step file, unless the
/// source is known not to have published it: `None` (#1776). Retrying
/// will not draw it, so neither is a 503. WMS draws the error tile its
/// `WmsErrorTiles` alert counts; Maps and Tiles answer 500.
fn canonical_message<'a>(
    step_file: &'a StepFile,
    param: &str,
    key: Option<&ParameterKey>,
    level: Option<f64>,
) -> Result<Option<&'a catalog::MessageEntry>, DataServerError> {
    let key = key.ok_or_else(|| {
        DataServerError::Engine(format!(
            "Parameter '{param}' is missing from the run selected to draw it ({})",
            step_file.grib_url
        ))
    })?;
    let level = GribEngine::key_level(key, level);
    let entry = step_file.messages.iter().find(|m| key.matches_at(m, level));
    let unpublished = |absent: &ParameterKey| {
        absent.param == key.param && absent.levtype == key.levtype && absent.level == level
    };
    if entry.is_none() && !step_file.unpublished.iter().any(unpublished) {
        return Err(DataServerError::Engine(format!(
            "Parameter '{param}' ({} level {level:?}) is missing from its forecast step \
             {}: an incomplete step file",
            key.levtype, step_file.grib_url
        )));
    }
    Ok(entry)
}

/// The parameter a map of `step_file` draws: `parameter`, else the step's
/// first near-surface product. `map_message` and `resolve_elevation` share
/// it, so the level is selected among the drawn parameter's own.
fn map_name<'a>(step_file: &'a StepFile, parameter: Option<&'a str>) -> &'a str {
    parameter.unwrap_or_else(|| {
        step_file
            .default_message()
            .map(|m| m.param.as_str())
            .unwrap_or("2t")
    })
}

/// The run+step a map render (WMS/Maps/Tiles) of `parameters` reads at
/// `time`. Shared by `get_raster_tile(s)` and every `resolve_*` override,
/// so the #507/#521 cache keys name the step rendered. EDR queries match
/// times exactly instead ([`resolve_run`], [`grid_steps`]).
///
/// With no parameters (the collection's default layer): the nearest step
/// of [`covering_run`], so a map `TIME` snaps, or the run's last step for
/// `None`.
///
/// With parameters, only the steps carrying all of them count (#1005): an
/// hour-window aggregate exists at some steps of a run, never at its
/// analysis. Of the pinned run, else of the runs newest first:
/// 1. the first whose carrying steps span `time`, at its nearest such step,
///    so a newer run lacking the parameter then does not hide an older one;
/// 2. else, `time` within any run's steps, the carrying step nearest `time`
///    of any of them, the newer run's on a tie: what a WMS
///    `nearestValue` time dimension promises;
/// 3. else `time` is outside the data: the no-parameter error.
///
/// A pinned run without the parameters is
/// [`DataServerError::LocationNotFound`] (404), a parameter no run has
/// [`DataServerError::InvalidParameter`]. `None` is the last carrying step
/// of the pinned run, else of the newest run that has one.
///
/// Pinning the run this picks, as the API layers do, picks the same step
/// at `time` and at that step's valid time: the cache key names it.
fn select_run_step<'a>(
    catalog: &'a Catalog,
    parameters: &[&str],
    reference_time: Option<DateTime<Utc>>,
    time: Option<DateTime<Utc>>,
) -> Result<(&'a ForecastRun, Step, &'a StepFile), DataServerError> {
    if parameters.is_empty() {
        return select_default_run_step(catalog, reference_time, time);
    }
    let pinned = pinned_run(catalog, reference_time)?;
    if let Some(unknown) = parameters.iter().find(|&&p| !catalog.has_parameter(p)) {
        return Err(DataServerError::InvalidParameter(format!(
            "Parameter '{unknown}' is unavailable in this collection"
        )));
    }
    let runs = || {
        pinned.into_iter().chain(
            catalog
                .runs
                .values()
                .rev()
                .filter(move |_| pinned.is_none()),
        )
    };
    let carried = |run: &'a ForecastRun| catalog.carried_steps(run, parameters);
    let missing = || {
        DataServerError::LocationNotFound(format!(
            "Parameter '{}' has no forecast step in the selected run",
            parameters.join("', '")
        ))
    };
    let Some(time) = time else {
        return runs()
            .find_map(|run| carried(run).last().map(|(step, file)| (run, step, file)))
            .ok_or_else(missing);
    };
    let valid = |run: &ForecastRun, step: Step| step.valid_time(run.reference_time);
    let spanning = runs().find_map(|run| {
        let steps = carried(run);
        steps
            .covers(time)
            .then(|| steps.nearest(time))
            .flatten()
            .map(|(step, file)| (run, step, file))
    });
    if let Some(found) = spanning {
        return Ok(found);
    }
    let within = |run: &ForecastRun| catalog::CarriedSteps::Every(run).covers(time);
    let outside = match pinned {
        None => !catalog.runs.values().any(within),
        // A pinned run serves a time outside its own steps only where the
        // unpinned selection chooses that run: the API layers resolve the
        // run first and pin it (#521), so the pinned render must reproduce
        // that choice. Any other pin keeps the default layer's error rather
        // than snapping to a step of a run that cannot answer the time.
        Some(pin) => {
            !within(pin)
                && !matches!(
                    select_run_step(catalog, parameters, None, Some(time)),
                    Ok((run, ..)) if run.reference_time == pin.reference_time
                )
        }
    };
    if outside {
        // Outside the data: the default layer's errors.
        return Err(DataServerError::InvalidParameter(match pinned {
            Some(_) => format!("No forecast step for time {time}"),
            None => format!("No forecast run covers time {time}"),
        }));
    }
    // `min_by_key` keeps the first of equals: the newer run.
    runs()
        .filter_map(|run| {
            carried(run)
                .nearest(time)
                .map(|(step, file)| (run, step, file))
        })
        .min_by_key(|&(run, step, _)| (valid(run, step) - time).abs())
        .ok_or_else(missing)
}

/// [`select_run_step`] without parameters: the collection's default layer.
fn select_default_run_step(
    catalog: &Catalog,
    reference_time: Option<DateTime<Utc>>,
    time: Option<DateTime<Utc>>,
) -> Result<(&ForecastRun, Step, &StepFile), DataServerError> {
    let run = covering_run(catalog, reference_time, time, &[])?;
    let (step, sf) = match time {
        Some(time) => run.find_step_for_time(time).ok_or_else(|| {
            DataServerError::InvalidParameter(format!("No forecast step for time {time}"))
        })?,
        None => {
            let (&step, sf) =
                run.steps.iter().next_back().ok_or_else(|| {
                    DataServerError::Engine("forecast run has no steps".to_string())
                })?;
            (step, sf)
        }
    };
    Ok((run, step, sf))
}

/// The run `reference_time` pins: exactly that run (absent ⇒
/// [`DataServerError::ReferenceTimeNotFound`] → 404), or `None` to let the
/// caller choose. See [`instances::select_run`]. A catalog without runs is
/// [`DataServerError::no_data_yet`] (404, #1499) before any selection, on
/// every EDR query and map render.
fn pinned_run(
    catalog: &Catalog,
    reference_time: Option<DateTime<Utc>>,
) -> Result<Option<&ForecastRun>, DataServerError> {
    if catalog.runs.is_empty() {
        return Err(DataServerError::no_data_yet());
    }
    reference_time
        .map(|rt| {
            instances::select_run(&catalog.runs, Some(rt))
                .map(|(_, r)| r)
                .ok_or_else(|| {
                    DataServerError::ReferenceTimeNotFound(format!(
                        "no forecast run for reference time {rt}"
                    ))
                })
        })
        .transpose()
}

/// The run a map render of the default layer at `time`, or an M trajectory
/// starting at `time`, reads: the pinned run, else the newest run whose
/// published valid-time extent covers `time` (both snap to its nearest
/// step), else the latest run for `None`. An incomplete newer run does not
/// hide a covering older one. A trajectory naming `parameters` prefers the
/// runs that have them all ([`preferring_runs_with`], #1026).
fn covering_run<'a>(
    catalog: &'a Catalog,
    reference_time: Option<DateTime<Utc>>,
    time: Option<DateTime<Utc>>,
    parameters: &[&str],
) -> Result<&'a ForecastRun, DataServerError> {
    if let Some(run) = pinned_run(catalog, reference_time)? {
        return Ok(run);
    }
    preferring_runs_with(catalog, parameters, |eligible| {
        let mut newest_first = catalog.runs.values().rev().filter(|run| eligible(run));
        match time {
            Some(time) => newest_first.find(|r| r.find_step_for_time(time).is_some()),
            None => newest_first.next(),
        }
    })
    .ok_or_else(|| match time {
        Some(time) => {
            DataServerError::InvalidParameter(format!("No forecast run covers time {time}"))
        }
        None => DataServerError::no_data_yet(),
    })
}

/// Select the forecast run an EDR query serves (position, area, radius,
/// cube, 2-D and Z trajectories), so run selection and its error mapping
/// are identical on every query.
///
/// The pinned run, else, for a `datetime` window, a run with a step valid
/// inside it (`/req/core/datetime-response` A and F): the newest that also
/// covers the window's start, else the newest with any step inside, which
/// is how an open start (`../end`) or a window starting before a run finds
/// one. An instant `(t, t)` needs a step valid at exactly `t`, never the
/// nearest. No run with a step inside ⇒ [`no_step_within`] (404). No
/// datetime: the latest run. Either way among the runs that have every
/// named parameter first ([`preferring_runs_with`], #1026): a new run with
/// only its analysis does not answer for its missing windows.
fn resolve_run<'a>(
    catalog: &'a Catalog,
    reference_time: Option<DateTime<Utc>>,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    parameters: &[&str],
) -> Result<&'a ForecastRun, DataServerError> {
    if let Some(run) = pinned_run(catalog, reference_time)? {
        return Ok(run);
    }
    preferring_runs_with(catalog, parameters, |eligible| {
        let newest_first = || catalog.runs.values().rev().filter(|run| eligible(run));
        let Some((start, end)) = datetime else {
            return newest_first().next();
        };
        let intersects = |run: &&ForecastRun| run.steps_within(start, end).next().is_some();
        newest_first()
            .filter(intersects)
            .find(|run| run.find_step_for_time(start).is_some())
            .or_else(|| newest_first().find(intersects))
    })
    .ok_or_else(|| match datetime {
        Some((start, end)) => no_step_within(start, end),
        None => DataServerError::no_data_yet(),
    })
}

/// `select` over the runs that have every one of `parameters`, newest
/// first (#1026); when it finds none there, over every run, as without
/// parameters. A parameter only older runs still have (dropped from the
/// newest, or one its analysis lacks) is then read from a run that has it,
/// while a request no such run can answer keeps its answer from before.
fn preferring_runs_with<'a>(
    catalog: &'a Catalog,
    parameters: &[&str],
    select: impl Fn(&dyn Fn(&ForecastRun) -> bool) -> Option<&'a ForecastRun>,
) -> Option<&'a ForecastRun> {
    if !parameters.is_empty() {
        if let Some(run) = select(&|run| catalog.run_has(run, parameters)) {
            return Some(run);
        }
    }
    select(&|_| true)
}

/// A query's `parameter-name` in the catalog's spelling (#1493), the one
/// rule of position, trajectory, area, radius and cube on every layout:
/// each name matched case-insensitively against every advertised parameter
/// (`get_parameters`), in request order, each once
/// ([`ds_core::edr_engine::select_parameters`]). An unknown name is that
/// rule's 400 listing them, before a run is chosen, so run selection
/// ([`named`]) sees the canonical names. A known name the chosen run lacks
/// stays as it was: [`GribEngine::validate_parameters`]' 400 on area, cube
/// and level views, a range of nulls on a legacy-layout position or
/// trajectory. `None` stays `None`, the query's defaults. A catalog without
/// runs keeps the names as sent: its run selection answers first.
fn requested_parameters(
    catalog: &Catalog,
    parameters: Option<&[String]>,
) -> Result<Option<Vec<String>>, DataServerError> {
    let Some(requested) = parameters else {
        return Ok(None);
    };
    if catalog.runs.is_empty() {
        return Ok(Some(requested.to_vec()));
    }
    let available: Vec<&str> = catalog.param_names().iter().map(String::as_str).collect();
    let selected = ds_core::edr_engine::select_parameters(Some(requested), &available)?;
    Ok(Some(selected.into_iter().map(str::to_owned).collect()))
}

/// The names a query's `parameter-name` lists: the runs having them are
/// preferred ([`preferring_runs_with`]).
fn named(parameters: Option<&[String]>) -> Vec<&str> {
    parameters
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .collect()
}

/// The steps an area, radius or cube query reads from `run`: every step
/// valid inside the `datetime` window (an instant: the step at exactly that
/// time, never the nearest). None inside ⇒ [`no_step_within`] (404). No
/// datetime: the last step carrying every named parameter, as a map
/// without `TIME` renders (#1026): a window only some steps carry, such as
/// `TCDC_avg_3h`, is not the 400 of a field the run's last step lacks.
/// Without parameters, or when no step carries them all, the run's last
/// step.
fn grid_steps<'a>(
    catalog: &'a Catalog,
    run: &'a ForecastRun,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
    parameters: &[&str],
) -> Result<Vec<(DateTime<Utc>, &'a StepFile)>, DataServerError> {
    let Some((start, end)) = datetime else {
        let carried = if parameters.is_empty() {
            None
        } else {
            catalog.carried_steps(run, parameters).last()
        };
        let (step, file) = carried
            .or_else(|| {
                run.steps
                    .iter()
                    .next_back()
                    .map(|(&step, file)| (step, file))
            })
            .ok_or_else(|| DataServerError::Engine("forecast run has no steps".to_string()))?;
        let time = step.valid_time(run.reference_time);
        return Ok(vec![(time, file)]);
    };
    let steps: Vec<_> = run.steps_within(start, end).collect();
    if steps.is_empty() {
        return Err(no_step_within(start, end));
    }
    Ok(steps)
}

/// No forecast step is valid inside the requested `datetime`: the 404 an
/// instant without data gets, which a datetime list skips.
fn no_step_within(start: DateTime<Utc>, end: DateTime<Utc>) -> DataServerError {
    let bound = |time: DateTime<Utc>| {
        if time == DateTime::<Utc>::MIN_UTC || time == DateTime::<Utc>::MAX_UTC {
            "..".to_string()
        } else {
            time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        }
    };
    let datetime = if start == end {
        bound(start)
    } else {
        format!("{}/{}", bound(start), bound(end))
    };
    DataServerError::LocationNotFound(format!("No forecast step matches datetime {datetime}"))
}

// ---------------------------------------------------------------------------
// Engine trait (EDR)
// ---------------------------------------------------------------------------

/// The precision of every EDR range (#1341): each value is sampled from
/// `f32`s, as the `grib` crate decodes every packing it reads and the CCSDS
/// point reader decodes alike. Neither reads template 5.4's IEEE values, the
/// one packing that can hold `f64`. Interpolation and display conversion add
/// no digits.
const VALUE_PRECISION: ValuePrecision = ValuePrecision::F32;

impl EdrEngine for GribEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        // Gridded data has no discrete locations
        Ok(LocationSnapshot::empty())
    }

    /// Each forecast run is an EDR instance (latest last). Valid times are
    /// `reference_time + step` for every step retained in that run.
    fn get_instances(&self) -> Vec<RunInfo> {
        let catalog = self.catalog();
        instances::build_instances(&catalog.runs, |_, run| run.valid_times())
    }

    fn has_instances(&self) -> bool {
        !self.catalog().runs.is_empty()
    }

    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        self.catalog().runs.keys().copied().collect()
    }

    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        self.catalog().runs.keys().next_back().copied()
    }

    fn find_instance(&self, reference_time: DateTime<Utc>) -> Option<RunInfo> {
        let catalog = self.catalog();
        catalog.runs.get(&reference_time).map(|run| RunInfo {
            reference_time,
            valid_times: run.valid_times(),
        })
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
            "GRIB engine does not support location queries; use position or area instead"
                .to_string(),
        ))
    }

    fn get_parameters(&self) -> Vec<String> {
        self.catalog().all_params()
    }

    /// The view's snapshot, rebuilt with its `RasterInfo` (#1500).
    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        let discovery = self
            .source
            .discovery
            .read()
            .unwrap_or_else(|e| e.into_inner());
        discovery
            .descriptions
            .get(&self.family)
            .unwrap_or(&discovery.no_descriptions)
            .clone()
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.catalog().temporal_extent()
    }

    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        let times = self.catalog().all_valid_times();
        if times.is_empty() {
            None
        } else {
            Some(times)
        }
    }

    /// A parameter some steps lack (an hour-window aggregate, #1005)
    /// advertises the valid times of the steps that carry it: the map
    /// layers' axis (`MapEngine::parameter_times`).
    fn get_parameter_available_times(&self, parameter: &str) -> Option<Vec<DateTime<Utc>>> {
        self.catalog()
            .parameter_times(parameter)
            .map(|times| times.to_vec())
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.raster_info_shared().spatial_extent
    }

    fn get_vertical_extent(&self) -> Option<ds_core::vertical::VerticalDimension> {
        self.vertical_extent(&self.catalog())
    }

    /// Cube only on the pressure and model-level views: a cube is a
    /// bbox × vertical levels query (#925).
    fn supported_query_types(&self) -> Vec<String> {
        let mut types = vec![
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
            "trajectory".to_string(),
        ];
        if self.vertical_kind().is_some() {
            types.push("cube".to_string());
        }
        types
    }

    /// Values along a WKT `LINESTRING` / `Z` / `M` / `ZM` path (#926), each
    /// field it crosses read once; see `trajectory.rs`.
    fn query_trajectory(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.query_batched_trajectory(coords, datetime, parameters, z, reference_time)
    }

    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let mut result = None;
        self.query_positions(
            &[coords.to_owned()],
            datetime,
            parameters,
            z,
            reference_time,
            &mut |response| {
                result = Some(response);
                Ok(())
            },
        )?;
        result.ok_or_else(|| DataServerError::Engine("Position query produced no response".into()))
    }

    fn query_positions(
        &self,
        points: &[String],
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
        emit: &mut dyn FnMut(CoverageResponse) -> Result<(), DataServerError>,
    ) -> Result<(), DataServerError> {
        self.query_batched_positions(points, datetime, parameters, z, reference_time, emit)
    }

    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.query_batched_area(coords, datetime, parameters, z, reference_time)
    }

    fn query_cube(
        &self,
        bbox: &ds_core::feature::Bbox,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        resolution: ds_core::cube::CubeResolution,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.query_batched_cube(bbox, datetime, parameters, z, resolution, reference_time)
    }
}

// ---------------------------------------------------------------------------
// MapEngine trait (WMS/Maps/Tiles)
// ---------------------------------------------------------------------------

impl MapEngine for GribEngine {
    fn content_version(&self) -> u64 {
        // Separate files can extend the same run/step and change the default
        // level without changing either resolved time. Each view's immutable
        // snapshot carries its own version; unrelated families keep cache hits.
        // Nonzero also prevents explicit-TIME HTTP responses being immutable.
        // The map caches key on `content_version_for`, one frame's.
        self.catalog().content_version.max(1)
    }

    /// One frame's cache-key version (#1334): the identity of the message
    /// `get_raster_tile` draws, through the SAME `select_run_step` and
    /// `map_message`. A scan that adds steps or runs the frame does not
    /// draw from keeps it, where the catalog's version orphaned every
    /// cached frame; a late file that changes the frame's message moves
    /// it. A failed selection is the catalog's version: the render fails
    /// the same way and caches nothing.
    fn content_version_for(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
        z: Option<f64>,
    ) -> u64 {
        let catalog = self.catalog();
        select_run_step(&catalog, parameter.as_slice(), reference_time, time)
            .and_then(|(run, _, step_file)| {
                self.map_message(&catalog, run, step_file, parameter, z)
            })
            .map(|drawn| drawn.content_version())
            .unwrap_or_else(|_| catalog.content_version.max(1))
    }

    #[allow(clippy::too_many_arguments)] // bbox/size/time/crs/parameter/z/reference_time are all genuine selectors
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        parameter: Option<&str>,
        z: Option<f64>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let catalog = self.catalog();
        let (run, step, step_file) =
            select_run_step(&catalog, parameter.as_slice(), reference_time, time)?;
        let field = MapField {
            bbox,
            width,
            height,
            output_crs,
            z,
        };
        let tile = self.render_field(&catalog, run, step_file, parameter, &field)?;
        // The next frames' messages, in the background (#1335).
        self.read_ahead_after(&catalog, run, step, parameter.as_slice(), &field);
        Ok(tile)
    }

    /// Every band from the one step carrying them all that
    /// `resolve_parameters_time` names (#507): never a band snapped to
    /// another step.
    #[allow(clippy::too_many_arguments)] // mirrors get_raster_tile
    fn get_raster_tiles(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        parameters: &[&str],
        z: Option<f64>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<Vec<RasterTile>, DataServerError> {
        if parameters.is_empty() {
            return Ok(Vec::new());
        }
        let catalog = self.catalog();
        let (run, step, step_file) = select_run_step(&catalog, parameters, reference_time, time)?;
        let field = MapField {
            bbox,
            width,
            height,
            output_crs,
            z,
        };
        let tiles = parameters
            .iter()
            .map(|&parameter| self.render_field(&catalog, run, step_file, Some(parameter), &field))
            .collect::<Result<_, _>>()?;
        // The next frames' messages, in the background (#1335).
        self.read_ahead_after(&catalog, run, step, parameters, &field);
        Ok(tiles)
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.resolve_parameter_time(None, time, reference_time)
    }

    fn resolve_reference_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.resolve_parameter_reference_time(None, time, reference_time)
    }

    /// The cache-key authority (#507): the exact valid time
    /// `get_raster_tile` renders for `parameter`, through the SAME
    /// `select_run_step`, so an aggregate keys the step that carries it
    /// (#1005). Borrowing form: no `StepFile` clone on the per-request
    /// resolve path. A failed selection echoes the requested time: the
    /// render fails the same selection and caches nothing.
    fn resolve_parameter_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.resolve_parameters_time(parameter.as_slice(), time, reference_time)
    }

    /// The run-axis cache-key authority (#521): the exact run
    /// `get_raster_tile` renders for `parameter`, through the SAME
    /// `select_run_step`, cross-run fallback included: a valid time the
    /// newest run does not carry the parameter at keys the older run
    /// rendered. A failed selection echoes the request, as above.
    fn resolve_parameter_reference_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.resolve_parameters_reference_time(parameter.as_slice(), time, reference_time)
    }

    /// The run `get_raster_tiles` renders `parameters` from, through the
    /// SAME `select_run_step`: the newest whose steps carry them all at
    /// that time, so a wind component only an older run still has renders
    /// with its partner from that run (#1026). A failed selection echoes
    /// the request, as above.
    fn resolve_parameters_reference_time(
        &self,
        parameters: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let catalog = self.catalog();
        select_run_step(&catalog, parameters, reference_time, time)
            .map(|(run, _, _)| Some(run.reference_time))
            .unwrap_or(reference_time)
    }

    /// The step `get_raster_tiles` renders: the nearest carrying every one
    /// of `parameters`, of the run `select_run_step` picks for them all.
    /// GRIB's selection is not the default's latest-not-after over the
    /// union axes, which ignores the run.
    fn resolve_parameters_time(
        &self,
        parameters: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let catalog = self.catalog();
        select_run_step(&catalog, parameters, reference_time, time)
            .map(|(run, step, _)| step.valid_time(run.reference_time))
            .ok()
            .or(time)
    }

    /// The level `get_raster_tile` draws, through the SAME `select_run_step`,
    /// `map_name` and `map_level`: the drawn parameter's own level in the
    /// selected run nearest `z` (#1477), without `z` its first, which need
    /// not be the first of the levels every run together advertise. The level depends on the run, and the
    /// run and step do not depend on the level, so it is resolved after
    /// them, as WMS resolves it. A failed run or step selection echoes `z`:
    /// the render, and the position query GetFeatureInfo runs at it, fail
    /// the same way. A parameter without a level to draw in the run is
    /// `None`, WMS's `InvalidDimensionValue`.
    fn resolve_elevation(
        &self,
        parameter: Option<&str>,
        z: Option<f64>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        let catalog = self.catalog();
        match select_run_step(&catalog, parameter.as_slice(), reference_time, time) {
            Ok((run, _, step_file)) => self
                .map_level(
                    &catalog,
                    run.reference_time,
                    map_name(step_file, parameter),
                    z,
                )
                .ok()
                .flatten(),
            Err(_) => z,
        }
    }

    /// The valid times of the steps carrying `parameter` (#1005), over
    /// every retained run, where some steps lack it: from the snapshot.
    fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
        self.catalog().parameter_times(parameter)
    }

    /// A run's own valid times (#337): every step's, or the steps carrying
    /// `parameter` where some of the run's steps lack it, none where the run
    /// lacks it (#1451). From the snapshot.
    fn run_times(
        &self,
        parameter: Option<&str>,
        run: DateTime<Utc>,
    ) -> Option<Arc<[DateTime<Utc>]>> {
        self.catalog().run_times(parameter, run)
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        let discovery = self
            .source
            .discovery
            .read()
            .unwrap_or_else(|e| e.into_inner());
        discovery
            .views
            .get(&self.family)
            .unwrap_or(&discovery.empty)
            .clone()
    }
}

/// Each view's wind components for `ds_core::wind::DerivedWind` (#897): an
/// `Arc` clone of the snapshot rebuilt with the view's `RasterInfo`.
impl ds_core::wind::WindSource for GribEngine {
    fn wind_facts(&self) -> Arc<ds_core::wind::WindFacts> {
        let discovery = self
            .source
            .discovery
            .read()
            .unwrap_or_else(|e| e.into_inner());
        discovery
            .wind
            .get(&self.family)
            .cloned()
            .unwrap_or_else(ds_core::wind::WindFacts::none)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Parse "POINT(lon lat)" or "lon,lat" coordinates.
fn parse_coords(coords: &str) -> Result<(f64, f64), DataServerError> {
    ds_core::feature::parse_point_coords(coords).map(|(lat, lon)| (lon, lat))
}

/// The index and data file suffixes: `index_suffix` (`.index`) and
/// `data_suffix` (`.grib2`) unless set.
fn suffixes(config: &GribConfig) -> (&str, &str) {
    (
        config.index_suffix.as_deref().unwrap_or(".index"),
        config.data_suffix.as_deref().unwrap_or(".grib2"),
    )
}

/// The run prefixes to scan at `now`: every run of the last [`SCAN_DAYS`]
/// UTC days, today included, up to `now`.
///
/// The shared [`expand_run_prefixes`] formats each day's strftime date and
/// substitutes each run hour into `{run}`, zero-padded (`00`, `06`, …).
/// Runs come newest first, so the scan can stop once it has `max_runs`
/// runs (one more while the newest publishes, #1562), the newest run's
/// files are the first listed, and `settle_completed_runs` relies on that
/// order. A future run is skipped, since a run cannot be published before
/// its reference time. A pattern without `{run}` is one prefix per day,
/// ordered by the day's 00 UTC.
fn build_scan_prefixes(
    pattern: &str,
    now: DateTime<Utc>,
    run_hours: &[u32],
) -> Result<Vec<RunPrefix>, DataServerError> {
    let first_day = now.date_naive() - chrono::Days::new(u64::from(SCAN_DAYS - 1));
    let start = first_day.and_time(chrono::NaiveTime::MIN).and_utc();
    expand_run_prefixes(pattern, run_hours, start, now)
}

/// The data files `runs` hold: each step's file and its messages' origins.
fn data_files<'a>(runs: impl IntoIterator<Item = &'a ForecastRun>) -> HashSet<&'a str> {
    runs.into_iter()
        .flat_map(|run| run.steps.values())
        .flat_map(step_data_files)
        .collect()
}

/// The data files of one step: its file and its messages' origins, each
/// possibly repeated.
fn step_data_files(file: &StepFile) -> impl Iterator<Item = &str> {
    std::iter::once(file.grib_url.as_str())
        .chain(file.messages.iter().map(|entry| file.message_url(entry)))
}

/// Update the set of "settled" run prefixes after a scan.
///
/// `listed_with_hits_newest_first` are the run prefixes that produced index
/// files this scan, **ordered newest-first** — this ordering is load-bearing:
/// the first element is treated as the still-active newest run and left
/// unsettled, every other element is marked settled. (NWP runs publish
/// sequentially, so once a newer run exists an older one is static and need not
/// be re-listed; the newest stays unsettled so its still-trickling steps keep
/// being picked up.) The caller derives the order from `build_scan_prefixes`,
/// which returns runs newest first. `window` is the current scan window;
/// settled prefixes outside it are pruned so the set cannot grow unbounded as
/// old runs age out.
fn settle_completed_runs(
    settled: &mut HashSet<String>,
    listed_with_hits_newest_first: &[String],
    window: &HashSet<&str>,
    unread: &[ds_storage::object_store::path::Path],
) {
    for prefix in listed_with_hits_newest_first.iter().skip(1) {
        let run = ds_storage::object_store::path::Path::from(prefix.as_str());
        if unread.iter().any(|path| path.prefix_matches(&run)) {
            continue;
        }
        settled.insert(prefix.clone());
    }
    settled.retain(|p| window.contains(p.as_str()));
}

/// `a` against `b` with each run of digits compared as the number it is,
/// so ECMWF's `-6h-` comes before `-12h-` and `-102h-` (#1530); equal
/// numbers spelt apart (`06`, `6`) by their bytes.
fn natural_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let (mut x, mut y) = (a, b);
    loop {
        match (x.chars().next(), y.chars().next()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(cx), Some(cy)) if cx.is_ascii_digit() && cy.is_ascii_digit() => {
                let (nx, rx) = x.split_at(digits(x));
                let (ny, ry) = y.split_at(digits(y));
                let (nx, ny) = (nx.trim_start_matches('0'), ny.trim_start_matches('0'));
                let order = nx.len().cmp(&ny.len()).then_with(|| nx.cmp(ny));
                if order != Ordering::Equal {
                    return order;
                }
                (x, y) = (rx, ry);
            }
            (Some(cx), Some(cy)) => {
                if cx != cy {
                    return cx.cmp(&cy);
                }
                (x, y) = (&x[cx.len_utf8()..], &y[cy.len_utf8()..]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{message, TestSource};

    #[test]
    fn canonical_level_is_shared_by_metadata_position_area_and_maps() {
        let source = TestSource::new();
        // The pressure level has the same numeric value as the height level,
        // and occurs first. Matching (name, numeric level) is insufficient.
        source.write(
            "f000",
            &[
                ("TMP", "2 mb", message(0, 200.0, [0; 4], 100, 200)),
                ("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2)),
            ],
            0,
        );
        // Canonical temperature is missing here; it must not switch to 2 hPa.
        source.write(
            "f001",
            &[("TMP", "2 mb", message(0, 200.0, [0; 4], 100, 200))],
            1,
        );
        let engine = GribEngine::new("levels", &source.config()).unwrap();
        let reference: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
        assert!(engine.get_parameter_descriptions()["TMP"]
            .label
            .contains("2 m above ground"));
        let CoverageResponse::Single(series) = engine
            .query_position("POINT(0.5 0.5)", None, None, None, None)
            .unwrap()
        else {
            panic!()
        };
        let values = &series.ranges["TMP"].values;
        assert!((values[0].unwrap() - 6.85).abs() < 1e-9);
        assert_eq!(values[1], None);
        assert!(series.parameters["TMP"].label.contains("2 m above ground"));
        let CoverageResponse::Single(area) = engine
            .query_area(
                "0,0,1,1",
                Some((reference, reference)),
                Some(&["TMP".into()]),
                None,
                None,
            )
            .unwrap()
        else {
            panic!()
        };
        assert!(area.ranges["TMP"]
            .values
            .iter()
            .all(|v| (v.unwrap() - 6.85).abs() < 1e-9));
        let tile = engine
            .get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                1,
                1,
                Some(reference),
                &OutputCrs::Wgs84,
                Some("TMP"),
                None,
                None,
            )
            .unwrap();
        // Map tiles store f32 (#475): exact to f32 precision.
        assert_eq!(tile.values.value_at(0).unwrap() as f32, 6.85);
        // f001 lacks the canonical level: the map snaps to the nearest step
        // that has it (#1005), never to the 2 hPa field, and keys that step.
        let later = Some(reference + chrono::Duration::hours(1));
        let tile = engine
            .get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                1,
                1,
                later,
                &OutputCrs::Wgs84,
                Some("TMP"),
                None,
                None,
            )
            .unwrap();
        assert_eq!(tile.values.value_at(0).unwrap() as f32, 6.85);
        assert_eq!(
            engine.resolve_parameter_time(Some("TMP"), later, None),
            Some(reference)
        );
        assert_eq!(engine.resolve_time(later, None), later);
    }

    #[test]
    fn named_surfaces_do_not_alias_or_replace_missing_ground_fields() {
        for split in [false, true] {
            let source = TestSource::new();
            source.write(
                "f000",
                &[
                    ("TMP", "tropopause", message(0, 200.0, [0; 4], 7, 0)),
                    ("TMP", "surface", message(0, 280.0, [0; 4], 1, 0)),
                ],
                0,
            );
            source.write(
                "f001",
                &[("TMP", "tropopause", message(0, 200.0, [0; 4], 7, 0))],
                1,
            );
            let mut config = source.config();
            if split {
                config.level_types = Some(vec![
                    GribLevelType::Single,
                    GribLevelType::Pressure,
                    GribLevelType::Model,
                ]);
            }
            let owner = GribEngine::new("named-levels", &config).unwrap();
            let views = owner.level_collections();
            let engine = if split {
                assert_eq!(views.len(), 1);
                assert_eq!(views[0].family, Some(GribLevelType::Single));
                &views[0]
            } else {
                &owner
            };
            assert!(engine.vertical_extent(&engine.catalog()).is_none());
            assert_eq!(
                engine.get_parameter_descriptions()["TMP"].label,
                "Temperature (surface)"
            );
            let CoverageResponse::Single(series) = engine
                .query_position("POINT(0.5 0.5)", None, Some(&["TMP".into()]), None, None)
                .unwrap()
            else {
                panic!()
            };
            assert!((series.ranges["TMP"].values[0].unwrap() - 6.85).abs() < 1e-9);
            assert_eq!(series.ranges["TMP"].values[1], None);
            let reference: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
            let CoverageResponse::Single(area) = engine
                .query_area("0,0,1,1", Some((reference, reference)), None, None, None)
                .unwrap()
            else {
                panic!()
            };
            assert!(area.ranges["TMP"]
                .values
                .iter()
                .all(|v| (v.unwrap() - 6.85).abs() < 1e-9));
            let tile = engine
                .get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    Some(reference),
                    &OutputCrs::Wgs84,
                    Some("TMP"),
                    None,
                    None,
                )
                .unwrap();
            // Map tiles store f32 (#475): exact to f32 precision.
            assert_eq!(tile.values.value_at(0).unwrap() as f32, 6.85);
            // f001 has only the tropopause: the map draws f000's surface
            // field (#1005), never the tropopause, and keys f000.
            let later = Some(reference + chrono::Duration::hours(1));
            let tile = engine
                .get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    later,
                    &OutputCrs::Wgs84,
                    Some("TMP"),
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(tile.values.value_at(0).unwrap() as f32, 6.85);
            assert_eq!(
                engine.resolve_parameter_time(Some("TMP"), later, None),
                Some(reference)
            );
        }
    }

    #[test]
    fn metadata_probes_continue_without_new_indexes_and_past_failures() {
        for failures in [false, true] {
            let source = TestSource::new();
            let names: Vec<_> = (0..40).map(|i| format!("P{i:02}")).collect();
            let records: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let data = if failures && i < 32 {
                        vec![0; 183]
                    } else {
                        message(0, 280.0, [0; 4], 103, 2)
                    };
                    (name.as_str(), "2 m above ground", data)
                })
                .collect();
            source.write("many", &records, 0);
            let engine = GribEngine::new("probes", &source.config()).unwrap();
            let ready = || {
                engine
                    .get_parameter_descriptions()
                    .values()
                    .filter(|m| !m.unit.is_empty())
                    .count()
            };
            assert_eq!(ready(), if failures { 0 } else { 32 });
            engine.scan_once().unwrap();
            assert_eq!(ready(), if failures { 8 } else { 40 });
        }
    }

    #[test]
    fn pinned_run_metadata_uses_its_own_level_identity() {
        let source = TestSource::new();
        source.write(
            "old",
            &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
            0,
        );
        source.write(
            "new",
            &[(
                "TMP",
                "10 m above ground",
                message(0, 290.0, [0; 4], 103, 10),
            )],
            0,
        );
        let index_path = source.dir.join("new.idx");
        let index = std::fs::read_to_string(&index_path)
            .unwrap()
            .replace("d=2026040500", "d=2026040512");
        std::fs::write(index_path, index).unwrap();
        let engine = GribEngine::new("run-levels", &source.config()).unwrap();
        let old = "2026-04-05T00:00:00Z".parse().unwrap();
        let CoverageResponse::Single(series) = engine
            .query_position("POINT(0.5 0.5)", None, None, None, Some(old))
            .unwrap()
        else {
            panic!()
        };
        assert!(series.parameters["TMP"].label.contains("2 m above ground"));
        assert!((series.ranges["TMP"].values[0].unwrap() - 6.85).abs() < 1e-9);
        assert!(engine.get_parameter_descriptions()["TMP"]
            .label
            .contains("10 m above ground"));
    }

    #[test]
    fn retention_expires_without_new_indexes_or_listing_hits() {
        for remove_index in [false, true] {
            let source = TestSource::new();
            source.write(
                "f000",
                &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
                0,
            );
            let mut engine = GribEngine::new("retention", &source.config()).unwrap();
            Arc::get_mut(&mut engine.source).unwrap().time_window =
                Some(TimeWindow::parse("-PT2H").unwrap());
            let version = engine.content_version();
            engine
                .scan_at("2026-04-05T01:00:00Z".parse().unwrap())
                .unwrap();
            assert!(engine.get_temporal_extent().is_some());
            assert_eq!(
                engine.content_version(),
                version,
                "unchanged retention rebuild"
            );
            if remove_index {
                std::fs::remove_file(source.dir.join("f000.idx")).unwrap();
            }
            engine
                .scan_at("2026-04-05T03:00:00Z".parse().unwrap())
                .unwrap();
            assert!(engine.get_temporal_extent().is_none());
            assert!(engine.get_parameters().is_empty());
            assert_ne!(engine.content_version(), version, "expired catalog");
            assert_ne!(
                engine.content_version(),
                0,
                "empty catalogs still revalidate"
            );
        }
    }

    #[test]
    fn fixed_remote_source_preserves_its_prefix() {
        // Store construction parses the URL without issuing network requests.
        let (_store, prefix) =
            ds_storage::build_store("https://bucket.s3.eu-west-1.amazonaws.com/subdirectory/")
                .unwrap();
        assert_eq!(fixed_source_prefix(&prefix, None), "subdirectory");
        assert_eq!(
            fixed_source_prefix(&prefix, Some("/nested/")),
            "subdirectory/nested"
        );
        let local = ds_storage::object_store::path::Path::from("");
        assert_eq!(fixed_source_prefix(&local, None), "");
        assert_eq!(fixed_source_prefix(&local, Some("nested")), "nested");
    }

    #[test]
    fn real_gfs_index_converts_to_qualified_catalog_and_rejects_mixed_end_times() {
        let fixture = include_str!("../../../testdata/gfs/gfs.t00z.pgrb2.0p25.f006.idx");
        let parsed = GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, fixture).unwrap();
        assert_eq!(parsed.step, Step::hours(6));
        assert!(parsed.messages.iter().any(|m| m.param == "APCP_acc_6h"));
        assert!(parsed.messages.iter().any(|m| m.param == "DSWRF_avg_6h"));
        let duplicates: Vec<_> = catalog::duplicate_message_keys(&parsed.messages).collect();
        assert_eq!(duplicates.len(), 2);
        assert!(duplicates
            .iter()
            .all(|(m, _)| matches!(m.param.as_str(), "APCP_acc_6h" | "ACPCP_acc_6h")));
        let (first, duplicate) = duplicates
            .iter()
            .find(|(first, _)| first.param == "APCP_acc_6h")
            .unwrap();
        assert_eq!((first.offset, duplicate.offset), (426827357, 427200871));
        assert_eq!(first.length, Some(373514));
        assert_eq!(duplicate.length, Some(373514));
        let step = StepFile {
            grib_url: "fixture".into(),
            messages: parsed.messages.clone(),
            unpublished: Vec::new(),
        };
        assert_eq!(
            step.find_message("APCP_acc_6h", None).unwrap().offset,
            426827357
        );
        let mixed = fixture.replace("0-6 hour acc fcst", "0-12 hour acc fcst");
        assert!(GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, &mixed).is_none());
    }

    #[test]
    fn reported_gfs_index_has_no_ambiguous_keys() {
        let fixture = include_str!("../../../testdata/gfs/gfs.t00z.pgrb2.0p25.f384.idx");
        let parsed = GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, fixture).unwrap();
        assert_eq!(parsed.step, Step::hours(384));
        assert!(parsed.messages.len() > 300);
        assert_eq!(catalog::duplicate_message_keys(&parsed.messages).count(), 0);
        // The run totals (`0-16 day acc fcst`) beside the 6 h windows.
        for param in ["APCP", "ACPCP"] {
            for (window, start) in [("384h", 0), ("6h", 378)] {
                let name = format!("{param}_acc_{window}");
                let entry = parsed.messages.iter().find(|m| m.param == name);
                assert_eq!(
                    entry.map(|m| m.step_kind),
                    Some(wgrib2_index::StepKind::Accumulation {
                        start: Step::hours(start),
                        end: Step::hours(384)
                    }),
                    "{name}"
                );
            }
        }
        // Reading days only adds entries: the others are those the file
        // gives when its day records are in a unit the parser refuses.
        let hours_only = fixture.replace(" day acc fcst", " month acc fcst");
        let hours_only =
            GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, &hours_only).unwrap();
        let (days, others): (Vec<_>, Vec<_>) = parsed
            .messages
            .iter()
            .partition(|m| m.param.ends_with("_acc_384h"));
        assert_eq!(days.len(), 2);
        assert_eq!(
            format!("{others:?}"),
            format!("{:?}", hours_only.messages.iter().collect::<Vec<_>>())
        );
        // A day window ending at another step rejects the file, and a
        // repeated one is ambiguous, as for hour windows.
        let mixed = fixture.replace("0-16 day acc fcst", "0-15 day acc fcst");
        assert!(GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, &mixed).is_none());
        let repeated = fixture.replace("378-384 hour acc fcst", "0-16 day acc fcst");
        let repeated =
            GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, &repeated).unwrap();
        let ambiguous: Vec<_> = catalog::duplicate_message_keys(&repeated.messages)
            .map(|(first, _)| first.param.as_str())
            .collect();
        assert_eq!(ambiguous, ["APCP_acc_384h", "ACPCP_acc_384h"]);
        for message in parsed.messages.iter().filter(|m| m.level.is_none()) {
            assert_eq!(message.level_type(), Some(GribLevelType::Single));
        }
        for (offset, param, levtype) in [
            (425405878, "HGT", "sfc"),
            (464273613, "HGT", "cloud_ceiling"),
            (424563425, "PRES", "sfc"),
            (465498833, "PRES", "convective_cloud_bottom"),
            (470130954, "PRES", "convective_cloud_top"),
            (462575838, "TCDC", "atmosphere"),
            (477887843, "TCDC", "convective_cloud"),
            (487869505, "PRES", "tropopause"),
            (490779458, "HGT", "tropopause"),
            (425898321, "TMP", "sfc"),
            (492265846, "TMP", "tropopause"),
            (5033274, "UGRD", "pbl"),
            (493248351, "UGRD", "tropopause"),
            (5640829, "VGRD", "pbl"),
            (493955379, "VGRD", "tropopause"),
        ] {
            let entry = parsed.messages.iter().find(|m| m.offset == offset).unwrap();
            assert_eq!(entry.param, param);
            assert_eq!(entry.levtype, levtype);
            assert_eq!(entry.level_type(), Some(GribLevelType::Single));
        }
        for message in parsed
            .messages
            .iter()
            .filter(|m| m.levtype.starts_with("sol:"))
        {
            assert_eq!(message.level_type(), None);
        }
        for reverse in [false, true] {
            let mut messages = parsed.messages.clone();
            if reverse {
                messages.reverse();
            }
            let mut catalog = Catalog::new();
            catalog.runs.insert(
                parsed.reference_time,
                ForecastRun {
                    reference_time: parsed.reference_time,
                    steps: [(
                        parsed.step,
                        StepFile {
                            grib_url: "fixture".into(),
                            messages,
                            unpublished: Vec::new(),
                        },
                    )]
                    .into(),
                },
            );
            catalog.refresh_metadata();
            let keys = catalog.parameter_keys(&parsed.reference_time).unwrap();
            assert_eq!(keys["HGT"].levtype, "sfc");
            assert_eq!(keys["TCDC"].levtype, "atmosphere");
            assert_eq!(keys["PRMSL"].levtype, "msl");
            assert_eq!(keys["UGRD"].levtype, "hag");
            assert_eq!(keys["UGRD"].level, Some(10));
        }
    }

    /// #1311: a source's caches take new sizes in place while each stays
    /// on or off and keeps its behaviour; turning one on or off, or a
    /// share that would no longer hold a fill, needs a new engine.
    #[test]
    fn cache_sizes_apply_in_place_while_each_cache_keeps_its_behaviour() {
        let with = |change: serde_json::Value| -> GribConfig {
            let mut value = serde_json::json!({
                "data_path": "../../testdata/grib-local", "index_format": "ecmwf-json",
                "grid_cache_mb": 32, "message_cache_mb": 256
            });
            for (key, v) in change.as_object().unwrap() {
                value[key] = v.clone();
            }
            serde_json::from_value(value).unwrap()
        };
        let cfg = with(serde_json::json!({}));
        let engine = GribEngine::new("resize-test", &cfg).unwrap();
        assert!(engine.resizes_caches_in_place(&cfg));
        let resized = with(serde_json::json!({
            "grid_cache_mb": 48, "message_cache_mb": 1024, "point_index_cache_mb": 32
        }));
        assert!(engine.resizes_caches_in_place(&resized));
        for off_or_on in [
            serde_json::json!({ "grid_cache_mb": 0 }),
            serde_json::json!({ "message_cache_mb": 0 }),
            serde_json::json!({ "point_index_cache_mb": 0 }),
            // 32 MiB holds no 0.1° field at any share; 256 MiB does.
            serde_json::json!({ "grid_cache_mb": 256 }),
            serde_json::json!({ "message_cache_mb": 128 }),
        ] {
            assert!(
                !engine.resizes_caches_in_place(&with(off_or_on.clone())),
                "{off_or_on}"
            );
        }
        engine.source.grid_cache.as_ref().unwrap().insert(
            "kept",
            0,
            Arc::new(DecodedGrid {
                ni: 2,
                nj: 2,
                lon_first: 0.0,
                lat_first: 1.0,
                lon_inc: 1.0,
                lat_inc: -1.0,
                values: Arc::new(vec![1.0; 4]),
                triple: (0, 0, 0),
                centre: 7,
                first_surface_type: 1,
                first_surface_value: None,
                statistic: None,
                uv_frame: ds_core::wind::VectorFrame::Earth,
            }),
        );
        engine.apply_cache_sizes(&resized);
        assert_eq!(
            engine.grid_cache_metrics().capacity_bytes,
            48 * ds_cache::MIB
        );
        assert_eq!(
            engine.message_cache_metrics().capacity_bytes,
            1024 * ds_cache::MIB
        );
        assert_eq!(
            engine.point_index_cache_metrics().capacity_bytes,
            32 * ds_cache::MIB
        );
        assert!(engine
            .source
            .grid_cache
            .as_ref()
            .unwrap()
            .get_untracked("kept", 0)
            .is_some());
    }

    #[test]
    fn aggregate_windows_coexist_and_reach_edr_and_maps() {
        let cfg: GribConfig = serde_json::from_value(serde_json::json!({
            "data_path": "../../testdata/grib-local", "index_format": "ecmwf-json",
            "grid_cache_mb": 16
        }))
        .unwrap();
        let engine = GribEngine::new("aggregate-test", &cfg).unwrap();
        let index = "1:0:d=2026040800:APCP:surface:6 hour fcst:\n2:100:d=2026040800:APCP:surface:0-6 hour acc fcst:\n3:200:d=2026040800:APCP:surface:3-6 hour acc fcst:\n4:300:d=2026040800:DSWRF:surface:0-6 hour ave fcst:\n";
        let parsed = GribEngine::parse_and_resolve(index::IndexFormat::Wgrib2, index).unwrap();
        assert_eq!(catalog::duplicate_message_keys(&parsed.messages).count(), 0);
        let rt = parsed.reference_time;
        let mut sf = StepFile {
            grib_url: "synthetic".into(),
            messages: parsed.messages,
            unpublished: Vec::new(),
        };
        for (i, entry) in sf.messages.iter().enumerate() {
            // Decoded-grid injection isolates catalog/statistic selection from
            // binary packing. The committed GFS index separately covers real
            // APCP/DSWRF descriptors; source units still come from WMO triples.
            engine.source.grid_cache.as_ref().unwrap().insert(
                "synthetic",
                entry.offset,
                Arc::new(DecodedGrid {
                    ni: 2,
                    nj: 2,
                    lon_first: 0.0,
                    lat_first: 1.0,
                    lon_inc: 1.0,
                    lat_inc: -1.0,
                    values: Arc::new(vec![(i + 1) as f32 * 10.0; 4]),
                    triple: if i == 3 { (0, 4, 7) } else { (0, 1, 8) },
                    centre: 7,
                    first_surface_type: 1,
                    first_surface_value: None,
                    statistic: None,
                    uv_frame: ds_core::wind::VectorFrame::Earth,
                }),
            );
        }
        sf.messages.rotate_left(1); // aggregate records precede the instant in the index
        let empty_analysis = StepFile {
            grib_url: "analysis".into(),
            messages: vec![],
            unpublished: Vec::new(),
        };
        let mut catalog = Catalog::new();
        catalog.runs.insert(
            rt,
            ForecastRun {
                reference_time: rt,
                steps: [(Step::ZERO, empty_analysis), (Step::hours(6), sf)]
                    .into_iter()
                    .collect(),
            },
        );
        catalog.refresh_metadata();
        engine.publish_catalog(catalog);
        let params = engine.get_parameters();
        assert!(
            params.contains(&"APCP_acc_6h".to_owned()),
            "aggregate absent from f000 must be advertised"
        );
        assert!(params.contains(&"APCP_acc_3h".to_owned()));
        let CoverageResponse::Single(response) = engine
            .query_position("POINT(0.5 0.5)", None, None, None, None)
            .unwrap()
        else {
            panic!("expected point series")
        };
        assert_eq!(
            response.ranges["APCP_acc_6h"].values,
            vec![None, Some(20.0)]
        );
        assert_eq!(
            response.ranges["APCP_acc_3h"].values,
            vec![None, Some(30.0)]
        );
        assert_eq!(response.ranges["APCP"].values, vec![None, Some(10.0)]);
        assert_eq!(
            response.ranges["DSWRF_avg_6h"].values,
            vec![None, Some(40.0)],
            "averages are not divided by duration"
        );
        assert!(response.parameters["APCP_acc_6h"]
            .label
            .contains("6 h accumulation"));
        assert!(response.parameters["DSWRF_avg_6h"]
            .label
            .contains("6 h average"));
        let tile = engine
            .get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                2,
                2,
                Some(rt + chrono::Duration::hours(6)),
                &OutputCrs::Wgs84,
                Some("APCP_acc_3h"),
                None,
                Some(rt),
            )
            .unwrap();
        assert_eq!(engine.raster_info().parameter, "APCP");
        let default = engine
            .get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                2,
                2,
                Some(rt + chrono::Duration::hours(6)),
                &OutputCrs::Wgs84,
                None,
                None,
                Some(rt),
            )
            .unwrap();
        assert_eq!(
            default.values.value_at(0),
            Some(10.0),
            "default remains instant despite index ordering"
        );
        let CoverageResponse::Single(area) = engine
            .query_area("0,0,1,1", None, None, None, Some(rt))
            .unwrap()
        else {
            panic!("grid")
        };
        assert!(area.parameters.contains_key("APCP"));
        assert_eq!(tile.width, 2);
        assert_eq!(tile.height, 2);
        assert!((tile.values.value_at(0).unwrap() - 30.0).abs() < 1e-9);
        let DomainDescription::PointSeries { t, .. } = response.domain else {
            panic!("time axis")
        };
        assert_eq!(t, vec![rt, rt + chrono::Duration::hours(6)]);
        let mut catalog = (*engine.source.catalog.load_full()).clone();
        catalog
            .runs
            .get_mut(&rt)
            .unwrap()
            .steps
            .get_mut(&Step::hours(6))
            .unwrap()
            .messages
            .retain(|m| m.step_kind != wgrib2_index::StepKind::Instant);
        catalog.refresh_metadata();
        engine.publish_catalog(catalog);
        assert_eq!(engine.raster_info().parameter, "APCP_acc_6h");
        let aggregate_only = engine
            .get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                2,
                2,
                Some(rt + chrono::Duration::hours(6)),
                &OutputCrs::Wgs84,
                None,
                None,
                Some(rt),
            )
            .unwrap();
        assert_eq!(aggregate_only.values.value_at(0), Some(20.0));
    }

    fn win<'a>(prefixes: &'a [&'a str]) -> HashSet<&'a str> {
        prefixes.iter().copied().collect()
    }

    fn two_runs() -> (Catalog, DateTime<Utc>, DateTime<Utc>) {
        fn step_file() -> StepFile {
            StepFile {
                grib_url: "unused".into(),
                messages: Vec::new(),
                unpublished: Vec::new(),
            }
        }
        let run_a: DateTime<Utc> = "2026-06-07T00:00:00Z".parse().unwrap();
        let run_b: DateTime<Utc> = "2026-06-07T12:00:00Z".parse().unwrap();
        let mut catalog = Catalog::new();
        catalog.runs.insert(
            run_a,
            ForecastRun {
                reference_time: run_a,
                steps: (0..=18)
                    .step_by(3)
                    .map(|s| (Step::hours(s), step_file()))
                    .collect(),
            },
        );
        catalog.runs.insert(
            run_b,
            ForecastRun {
                reference_time: run_b,
                steps: [(Step::ZERO, step_file())].into_iter().collect(),
            },
        );
        (catalog, run_a, run_b)
    }

    /// The #521 cross-run fallback contract of the map path: with no pinned
    /// run, `select_run_step` renders the newest run that COVERS the valid
    /// time, at its nearest step, so the fallback triggers for valid times
    /// BEFORE the newest run's reference time — animating past frames after
    /// a new run lands. `resolve_reference_time` returns this run via the
    /// same `select_run_step` authority, so the API cache keys track the run
    /// actually rendered.
    #[test]
    fn map_run_falls_back_across_runs_for_uncovered_times() {
        let (catalog, run_a, run_b) = two_runs();
        let t = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        // 09Z predates the newest run's reference → fall back to run A
        // (the past-frame-after-new-run-lands case).
        let run = covering_run(&catalog, None, t("2026-06-07T09:00:00Z"), &[]).unwrap();
        assert_eq!(run.reference_time, run_a, "past valid time must fall back");
        // 15Z is beyond the newest run's published extent; the older run
        // actually has this forecast step and must serve it.
        let (run, step, _) =
            select_run_step(&catalog, &[], None, t("2026-06-07T15:00:00Z")).unwrap();
        assert_eq!((run.reference_time, step), (run_a, Step::hours(15)));
        // A map TIME between steps snaps to the nearest one.
        let (run, step, _) =
            select_run_step(&catalog, &[], None, t("2026-06-07T10:00:00Z")).unwrap();
        assert_eq!((run.reference_time, step), (run_a, Step::hours(9)));
        assert!(select_run_step(&catalog, &[], Some(run_b), t("2026-06-07T15:00:00Z")).is_err());
        assert!(select_run_step(&catalog, &[], None, t("2026-06-07T19:00:00Z")).is_err());
        // Explicit pin stays exact even when another run also covers.
        let run = covering_run(&catalog, Some(run_a), t("2026-06-07T15:00:00Z"), &[]).unwrap();
        assert_eq!(run.reference_time, run_a);
        // No time: latest run wins.
        let run = covering_run(&catalog, None, None, &[]).unwrap();
        assert_eq!(run.reference_time, run_b);
    }

    /// EDR selection is by intersection (`/req/core/datetime-response` A and
    /// F): an instant needs a step valid at exactly that time, never the
    /// nearest, and a window selects a run with a step inside it, open ends
    /// included. No step inside is a 404, which a datetime list skips.
    #[test]
    fn edr_run_and_steps_intersect_the_datetime() {
        let (catalog, run_a, run_b) = two_runs();
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let (min, max) = (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
        let select = |reference_time, window: (DateTime<Utc>, DateTime<Utc>)| {
            resolve_run(&catalog, reference_time, Some(window), &[]).and_then(|run| {
                let steps = grid_steps(&catalog, run, Some(window), &[])?;
                Ok((
                    run.reference_time,
                    steps.into_iter().map(|(time, _)| time).collect::<Vec<_>>(),
                ))
            })
        };
        let no_step = |result: Result<_, DataServerError>| match result {
            Err(DataServerError::LocationNotFound(message)) => message,
            other => panic!("expected a 404, got {:?}", other.map(drop)),
        };

        // An instant: the step valid at it, from the newest run having one.
        let nine = t("2026-06-07T09:00:00Z");
        assert_eq!(select(None, (nine, nine)).unwrap(), (run_a, vec![nine]));
        let noon = t("2026-06-07T12:00:00Z");
        assert_eq!(select(None, (noon, noon)).unwrap(), (run_b, vec![noon]));
        // Between steps (the map path snaps 10Z to 09Z): no data.
        let ten = t("2026-06-07T10:00:00Z");
        let message = no_step(select(None, (ten, ten)));
        assert!(message.contains("2026-06-07T10:00:00Z"), "{message}");

        // A window: every step inside it, of the newest run covering its
        // start, else of the newest with any step inside.
        let steps = |hours: &[i64]| -> Vec<DateTime<Utc>> {
            hours
                .iter()
                .map(|&h| run_a + chrono::Duration::hours(h))
                .collect()
        };
        assert_eq!(
            select(None, (ten, t("2026-06-07T13:00:00Z"))).unwrap(),
            (run_a, steps(&[12]))
        );
        assert_eq!(
            select(None, (t("2026-06-07T11:00:00Z"), max)).unwrap(),
            (run_a, steps(&[12, 15, 18]))
        );
        // An open or early start covers no run: the newest intersecting.
        assert_eq!(
            select(None, (min, t("2026-06-07T11:00:00Z"))).unwrap(),
            (run_a, steps(&[0, 3, 6, 9]))
        );
        assert_eq!(select(None, (min, max)).unwrap(), (run_b, vec![noon]));
        assert_eq!(
            select(None, (t("2026-06-06T00:00:00Z"), t("2026-06-07T01:00:00Z"))).unwrap(),
            (run_a, steps(&[0]))
        );
        // A window between steps, or past every run: no data.
        no_step(select(
            None,
            (t("2026-06-07T04:00:00Z"), t("2026-06-07T05:00:00Z")),
        ));
        let message = no_step(select(None, (t("2026-06-07T19:00:00Z"), max)));
        assert!(message.contains("2026-06-07T19:00:00Z/.."), "{message}");
        // A pinned run never falls back: its own steps or no data.
        assert_eq!(
            select(Some(run_a), (noon, noon)).unwrap(),
            (run_a, vec![noon])
        );
        no_step(select(Some(run_b), (nine, nine)));
        assert!(matches!(
            select(Some(t("2026-06-06T00:00:00Z")), (nine, nine)),
            Err(DataServerError::ReferenceTimeNotFound(_))
        ));
        // No datetime: the latest run, and an area its last step.
        let run = resolve_run(&catalog, None, None, &[]).unwrap();
        assert_eq!(run.reference_time, run_b);
        let run = resolve_run(&catalog, Some(run_a), None, &[]).unwrap();
        assert_eq!(
            grid_steps(&catalog, run, None, &[]).unwrap()[0].0,
            steps(&[18])[0]
        );
    }

    #[test]
    fn settle_keeps_newest_unsettled() {
        // First scan lists three runs (newest-first); the two older ones settle,
        // the newest stays unsettled so its trickling steps keep being scanned.
        let mut settled = HashSet::new();
        let listed = [
            "runN".to_string(),
            "runN-1".to_string(),
            "runN-2".to_string(),
        ];
        settle_completed_runs(
            &mut settled,
            &listed,
            &win(&["runN", "runN-1", "runN-2"]),
            &[],
        );
        assert!(!settled.contains("runN"), "newest run must not be settled");
        assert!(settled.contains("runN-1"));
        assert!(settled.contains("runN-2"));
    }

    #[test]
    fn settle_evolves_when_new_run_appears() {
        // Scan 1: runs N-1..N-3 published; N-2/N-3 settle, N-1 newest.
        let mut settled = HashSet::new();
        let window = win(&["runN-1", "runN-2", "runN-3"]);
        settle_completed_runs(
            &mut settled,
            &[
                "runN-1".to_string(),
                "runN-2".to_string(),
                "runN-3".to_string(),
            ],
            &window,
            &[],
        );
        assert_eq!(
            settled,
            ["runN-2", "runN-3"].iter().map(|s| s.to_string()).collect()
        );

        // Scan 2: nothing new; only the unsettled newest (N-1) was listed.
        settle_completed_runs(&mut settled, &["runN-1".to_string()], &window, &[]);
        assert!(
            !settled.contains("runN-1"),
            "newest still re-listed, not settled"
        );

        // Scan 3: new run N appears; both N (new) and N-1 (was newest) were
        // listed → N-1 now settles, N becomes the newest unsettled run.
        let window3 = win(&["runN", "runN-1", "runN-2", "runN-3"]);
        settle_completed_runs(
            &mut settled,
            &["runN".to_string(), "runN-1".to_string()],
            &window3,
            &[],
        );
        assert!(
            !settled.contains("runN"),
            "new newest run must stay unsettled"
        );
        assert!(settled.contains("runN-1"), "previous newest now settled");
    }

    #[test]
    fn settle_prunes_out_of_window_prefixes() {
        // Aged-out prefixes drop from the settled set so it can't grow forever.
        let mut settled: HashSet<String> = ["old1", "old2", "runN-1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        settle_completed_runs(&mut settled, &[], &win(&["runN", "runN-1"]), &[]);
        assert_eq!(settled, ["runN-1"].iter().map(|s| s.to_string()).collect());
    }

    /// A run whose indexes a scan left unread, its source refusing reads
    /// (#1530), is not settled: the next poll lists it again and reads them.
    /// A run whose name only starts like its prefix is another run.
    #[test]
    fn settle_leaves_a_run_with_unread_indexes_to_the_next_poll() {
        use ds_storage::object_store::path::Path;
        let mut settled = HashSet::new();
        let listed = [
            "20261122/06z/".to_string(),
            "20261122/00z/".to_string(),
            "20261121/18z/".to_string(),
            "20261121/1/".to_string(),
        ];
        let window = win(&[
            "20261122/06z/",
            "20261122/00z/",
            "20261121/18z/",
            "20261121/1/",
        ]);
        let unread = [Path::from(
            "20261122/00z/ifs/0p25/oper/20261122000000-6h-oper-fc.index",
        )];
        settle_completed_runs(&mut settled, &listed, &window, &unread);
        assert_eq!(
            settled,
            ["20261121/18z/", "20261121/1/"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        );
        let unread = [Path::from("20261121/18z/a.index")];
        let mut settled = HashSet::new();
        settle_completed_runs(&mut settled, &listed, &window, &unread);
        assert!(settled.contains("20261121/1/"), "{settled:?}");
        assert!(!settled.contains("20261121/18z/"), "{settled:?}");
    }

    #[test]
    fn test_parse_coords_point() {
        let (lon, lat) = parse_coords("POINT(25.5 60.2)").unwrap();
        assert!((lon - 25.5).abs() < 1e-10);
        assert!((lat - 60.2).abs() < 1e-10);
    }

    #[test]
    fn test_parse_coords_csv() {
        let (lon, lat) = parse_coords("25.5,60.2").unwrap();
        assert!((lon - 25.5).abs() < 1e-10);
        assert!((lat - 60.2).abs() < 1e-10);
    }

    /// The prefixes each shipped layout scans: `collections.d/ecmwf-ifs.toml`,
    /// `ecmwf-aifs.toml` and `noaa-gfs.toml` (also `testdata/gfs/test-config.toml`),
    /// plus the README example without `{run}`. Each list is what the pre-#817
    /// `build_scan_prefixes` returned for the same `now` and run hours, in the
    /// same order, without its trailing `/`: the shared expansion trims it,
    /// and the object-store path a prefix is listed as drops it anyway.
    #[test]
    fn scan_prefixes_for_each_shipped_layout() {
        const IFS: &str = "%Y%m%d/{run}z/ifs/0p25/oper/";
        const AIFS: &str = "%Y%m%d/{run}z/aifs-single/0p25/oper/";
        const GFS: &str = "gfs.%Y%m%d/{run}/atmos/";
        const README: &str = "%Y%m%d/00z/ifs/0p25/oper/";
        const RUNS: &[u32] = &[0, 6, 12, 18];
        let cases: &[(&str, &str, &[u32], &[&str])] = &[
            // Today's 18z is still in the future.
            (
                IFS,
                "2026-04-06T15:00:00Z",
                RUNS,
                &[
                    "20260406/12z/ifs/0p25/oper",
                    "20260406/06z/ifs/0p25/oper",
                    "20260406/00z/ifs/0p25/oper",
                    "20260405/18z/ifs/0p25/oper",
                    "20260405/12z/ifs/0p25/oper",
                    "20260405/06z/ifs/0p25/oper",
                    "20260405/00z/ifs/0p25/oper",
                ],
            ),
            // Today's 00z is listed while it may still be publishing.
            (
                IFS,
                "2026-04-06T02:00:00Z",
                RUNS,
                &[
                    "20260406/00z/ifs/0p25/oper",
                    "20260405/18z/ifs/0p25/oper",
                    "20260405/12z/ifs/0p25/oper",
                    "20260405/06z/ifs/0p25/oper",
                    "20260405/00z/ifs/0p25/oper",
                ],
            ),
            // Run hours in any order.
            (
                IFS,
                "2026-04-06T11:00:00Z",
                &[12, 0],
                &[
                    "20260406/00z/ifs/0p25/oper",
                    "20260405/12z/ifs/0p25/oper",
                    "20260405/00z/ifs/0p25/oper",
                ],
            ),
            // Exactly midnight on the 1st: the new day's 00z, then February.
            (
                AIFS,
                "2026-03-01T00:00:00Z",
                RUNS,
                &[
                    "20260301/00z/aifs-single/0p25/oper",
                    "20260228/18z/aifs-single/0p25/oper",
                    "20260228/12z/aifs-single/0p25/oper",
                    "20260228/06z/aifs-single/0p25/oper",
                    "20260228/00z/aifs-single/0p25/oper",
                ],
            ),
            (
                GFS,
                "2027-01-01T05:59:59Z",
                RUNS,
                &[
                    "gfs.20270101/00/atmos",
                    "gfs.20261231/18/atmos",
                    "gfs.20261231/12/atmos",
                    "gfs.20261231/06/atmos",
                    "gfs.20261231/00/atmos",
                ],
            ),
            // One second before midnight on a leap day: all of today's runs.
            (
                GFS,
                "2028-02-29T23:59:59Z",
                RUNS,
                &[
                    "gfs.20280229/18/atmos",
                    "gfs.20280229/12/atmos",
                    "gfs.20280229/06/atmos",
                    "gfs.20280229/00/atmos",
                    "gfs.20280228/18/atmos",
                    "gfs.20280228/12/atmos",
                    "gfs.20280228/06/atmos",
                    "gfs.20280228/00/atmos",
                ],
            ),
            // No `{run}`: one prefix per day, and the run hours are unused.
            (
                README,
                "2026-04-06T15:00:00Z",
                RUNS,
                &["20260406/00z/ifs/0p25/oper", "20260405/00z/ifs/0p25/oper"],
            ),
            (
                README,
                "2026-03-01T00:00:00Z",
                RUNS,
                &["20260301/00z/ifs/0p25/oper", "20260228/00z/ifs/0p25/oper"],
            ),
        ];
        for &(pattern, now, run_hours, expected) in cases {
            let now: DateTime<Utc> = now.parse().unwrap();
            let runs = build_scan_prefixes(pattern, now, run_hours).unwrap();
            let prefixes: Vec<&str> = runs.iter().map(|run| run.prefix.as_str()).collect();
            assert_eq!(prefixes, expected, "{pattern} at {now}");
            // Each prefix is its run's reference time formatted with the
            // run hour in place of `{run}`: 00 UTC without it.
            let with_hour = pattern.replace("{run}", "%H");
            for run in &runs {
                assert!(run.reference_time <= now, "{run:?}");
                let formatted = run.reference_time.format(&with_hour).to_string();
                assert_eq!(formatted.trim_end_matches('/'), run.prefix);
                if !pattern.contains("{run}") {
                    assert_eq!(run.reference_time.format("%H:%M").to_string(), "00:00");
                }
            }
            for pair in runs.windows(2) {
                assert!(pair[0].reference_time > pair[1].reference_time);
            }
        }
        // The trimmed prefix lists the same object-store path.
        use ds_storage::object_store::path::Path;
        assert_eq!(
            Path::from("20260406/12z/ifs/0p25/oper/"),
            Path::from("20260406/12z/ifs/0p25/oper")
        );
    }
}
