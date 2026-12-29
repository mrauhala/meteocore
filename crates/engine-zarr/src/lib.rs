//! Zarr engine — reads cloud-native multidimensional arrays (Zarr V2/V3) with
//! CF-conventions metadata and serves them over the EDR API.
//!
//! **Scope** (issue #125, Phases 1-3): a local **or** remote (S3/HTTP) Zarr
//! store on a WGS84/geographic lat-lon grid, multi-variable EDR position/area
//! queries with bilinear interpolation, CF time-axis decoding, CF packing
//! (`scale_factor`/`add_offset`/`_FillValue`), values served in the display
//! unit of each array's CF `units` and `standard_name`
//! (`ds_core::units::cf_display_conversion`: °C, hPa, mm, mm/h; #1213;
//! % for a fraction in unit `1`), byte-range chunk reads with an
//! LRU cache, Map/Tiles/WMS rendering, and chunk-shape diagnostics. Projected
//! source grids / per-item-CRS sources (Phase 4) are not implemented yet.
//!
//! The Zarr format and codec pipeline (blosc/zstd/gzip/crc32c/sharding) are
//! handled by the `zarrs` crate; plain stores use shared `ds-storage` through
//! [`store::DsStore`], while Icechunk owns its storage. This engine adds CF semantics, the
//! OGC domain mapping, and the poll-and-swap lifecycle shared by the other
//! engines.

#[cfg(test)]
mod alloc_meter;
mod catalog;
mod cf;
mod codec_limits;
mod decoded;
mod encoded;
#[cfg(feature = "icechunk")]
mod icechunk;
pub mod read_budget;
mod retrieval;
#[cfg(feature = "icechunk")]
mod runtime;
mod source;
mod store;
mod trajectory;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_poll::{FirstTick, Shutdown};

use ds_core::config::ZarrConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{check_area_budget, parse_area_coords};
use ds_core::footprint;
use ds_core::geo::crs84_lon;
use ds_core::instances::{self, RunInfo};

/// Most variables one EDR area request may address. Each is a separate
/// subset retrieval (two across the antimeridian). Each subset can touch many
/// chunks, currently read with serial codec options.
const MAX_AREA_VARIABLES: usize = 8;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile};
use ds_core::model::{
    CoverageResponse, DomainDescription, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult,
};
use ds_core::resample::ProjectionGrid;

use catalog::Catalog;
use store::DsStore;

/// Engine for serving Zarr arrays over EDR and the Map/Tiles/WMS APIs.
pub struct ZarrEngine {
    collection_id: String,
    /// Refreshable source; each catalog retains its own read session.
    source: source::Source,
    decoded_cache: Arc<decoded::DecodedCache>,
    /// Parsed snapshot (data + map-capabilities), swapped atomically by the
    /// poll loop. `raster_info()` reads the catalog's cached `RasterInfo`, so it
    /// is O(1) from a snapshot and always consistent with the served data
    /// (CLAUDE.md #211).
    catalog: ArcSwap<Catalog>,
    /// Variable filter from config (`None` = expose all).
    param_filter: Option<Vec<String>>,
    poll_interval: Duration,
    /// What the collection needs of its decoded-chunk cache (#1309),
    /// published with each catalog.
    demand: ds_cache::plan::DemandSlot,
    /// The least elastic memory leaves the cache of its stored chunks
    /// (#1314): the default variable at the default time of the newest run.
    keep: ds_cache::plan::DemandSlot,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481).
    shutdown: Shutdown,
    /// How long a catalog build may spend loading manifests and shard
    /// indexes ahead (#1353).
    preload_bound: Duration,
    /// Catalog builds whose preload stopped at that bound.
    preloads_stopped: AtomicU64,
}

/// What an Icechunk collection fetched ahead of its reads (#1353),
/// cumulative since the engine opened its repository.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadAhead {
    /// Cold inner chunks a query planned to fetch ahead of its decodes,
    /// each counted once, in one of the next six. Fetched, staged and
    /// taken by a decode.
    pub used: u64,
    /// Fetched and staged, then dropped after 30 s with no decode asking.
    pub unused: u64,
    /// Nothing to fetch: cached or staged already, or inline or absent.
    pub skipped: u64,
    /// Left to their decode's own read: no staging room, or less than half
    /// the read budget free.
    pub serial: u64,
    /// The fetch failed; their decode read them.
    pub failed: u64,
    /// The request's deadline ended the fetch first.
    pub expired: u64,
    /// Catalog builds that published before their preload had finished.
    pub preloads_stopped: u64,
}

impl ZarrEngine {
    /// Open a Zarr store (local directory or remote S3/HTTP) and build the
    /// initial catalog.
    pub fn new(collection_id: &str, config: &ZarrConfig) -> Result<Self, DataServerError> {
        Self::with_source(
            collection_id,
            config,
            source::Source::open(collection_id, config)?,
        )
    }

    fn with_source(
        collection_id: &str,
        config: &ZarrConfig,
        source: source::Source,
    ) -> Result<Self, DataServerError> {
        let store = source.snapshot(None)?.expect("initial snapshot");

        let param_filter = config.parameters.clone();
        let decoded_cache = Arc::new(decoded::DecodedCache::new(
            config
                .icechunk
                .as_ref()
                .map_or(0, |ic| ic.effective_decoded_cache_mb())
                .saturating_mul(ds_cache::MIB),
        ));
        let catalog = catalog::build(
            store.clone(),
            collection_id,
            param_filter.as_deref(),
            decoded_cache.clone(),
        )?;
        let preload_stopped = catalog.preload(collection_id, catalog::PRELOAD_BOUND);
        source.publish(&store);

        log_loaded(collection_id, &catalog);

        let keep_cache = source.chunk_cache_id();
        let engine = Self {
            collection_id: collection_id.to_string(),
            source,
            decoded_cache,
            catalog: ArcSwap::from_pointee(catalog),
            param_filter,
            poll_interval: Duration::from_secs(config.poll_interval_secs.max(1)),
            demand: ds_cache::plan::DemandSlot::new(
                "zarr_decoded_cache",
                ds_cache::plan::Scope::Collection {
                    engine: "zarr",
                    id: collection_id.to_string(),
                },
                collection_id,
            ),
            keep: ds_cache::plan::DemandSlot::keep(
                keep_cache,
                ds_cache::plan::Scope::Collection {
                    engine: "zarr",
                    id: collection_id.to_string(),
                },
                collection_id,
            ),
            shutdown: Shutdown::new(),
            preload_bound: catalog::PRELOAD_BOUND,
            preloads_stopped: AtomicU64::new(u64::from(preload_stopped)),
        };
        engine.publish_demand();
        Ok(engine)
    }

    /// Publish the catalog's demand on the decoded-chunk cache (#1309),
    /// and log the plan's WARN when the cache has just fallen below it.
    fn publish_demand(&self) {
        let catalog = self.catalog.load();
        if let Some(short) = self.demand.publish(catalog.decoded_demand()) {
            tracing::warn!("{short}");
        }
        match catalog.chunk_keep() {
            Some((bytes, chunks)) => {
                self.keep.publish(
                    ds_cache::plan::CacheDemand::keep(bytes, CHUNK_KEEP_RULE)
                        .when_quiet(0)
                        .input("chunks", chunks),
                );
            }
            None => self.keep.clear(),
        }
    }

    /// What the collection last published as the keep floor of the cache
    /// of its stored chunks (#1314).
    pub fn chunk_cache_keep(&self) -> Option<ds_cache::plan::CacheDemand> {
        self.keep.get()
    }

    /// What the collection last published as its decoded-chunk cache's
    /// demand (#1309).
    pub fn decoded_cache_demand(&self) -> Option<ds_cache::plan::CacheDemand> {
        self.demand.get()
    }

    /// Run the poll loop: periodically rebuild the catalog so appended time
    /// steps surface. Exits when [`shutdown`](Self::shutdown) is called.
    ///
    /// Must run on the dedicated background poll runtime — the rebuild does
    /// blocking store I/O (see the engine concurrency rules in CLAUDE.md).
    pub async fn poll_loop(&self) {
        let mut ticker = self.shutdown.ticker(self.poll_interval, FirstTick::Skip);
        while ticker.tick().await {
            self.poll_once();
        }
        tracing::info!("[{}] Zarr poll loop shutting down", self.collection_id);
    }

    /// Signal the poll loop to stop.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// The collection ID this engine serves.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// Native decoded chunk retention shared by the collection's snapshots.
    pub fn decoded_cache_metrics(&self) -> ds_cache::CacheMetrics {
        self.decoded_cache.metrics()
    }

    /// A plain store's object cache (`[zarr] cache_mb`), shared by its
    /// catalog generations; `None` for an Icechunk repository.
    pub fn object_cache_metrics(&self) -> Option<ds_cache::CacheMetrics> {
        self.source.object_cache_metrics()
    }

    /// An Icechunk repository's payload cache (`[zarr] cache_mb`): the
    /// compressed byte ranges read from its chunk objects (#1353). `None`
    /// for a plain store, whose cache is [`Self::object_cache_metrics`].
    pub fn icechunk_payload_cache_metrics(&self) -> Option<ds_cache::CacheMetrics> {
        self.source.payload_cache_metrics()
    }

    /// Resize the decoded-chunk cache to `bytes` for the memory plan
    /// (#1312), keeping the chunks that fit. Returns the capacity applied
    /// ([`ds_cache::ByteBoundedCache::set_capacity`]).
    pub fn resize_decoded_cache(&self, bytes: u64) -> u64 {
        self.decoded_cache.resize(bytes)
    }

    /// Resize a plain store's object cache to `bytes` for the memory plan
    /// (#1312); `None` for an Icechunk repository.
    pub fn resize_object_cache(&self, bytes: u64) -> Option<u64> {
        self.source.resize_object_cache(bytes)
    }

    /// Resize an Icechunk repository's payload cache to `bytes` for the
    /// memory plan (#1312); `None` for a plain store.
    pub fn resize_icechunk_payload_cache(&self, bytes: u64) -> Option<u64> {
        self.source.resize_payload_cache(bytes)
    }

    /// The least size each `resize_*` takes its cache to now (#1312): where
    /// its shards still hold 32 entries each. `None` for a cache the
    /// collection does not have.
    pub fn least_decoded_cache(&self) -> u64 {
        self.decoded_cache.least_capacity()
    }

    pub fn least_object_cache(&self) -> Option<u64> {
        self.source.least_object_cache()
    }

    pub fn least_icechunk_payload_cache(&self) -> Option<u64> {
        self.source.least_payload_cache()
    }

    /// Drop every entry of a cache, keeping its capacity (#1312).
    pub fn clear_decoded_cache(&self) {
        self.decoded_cache.clear();
    }

    pub fn clear_object_cache(&self) {
        self.source.clear_object_cache();
    }

    pub fn clear_icechunk_payload_cache(&self) {
        self.source.clear_payload_cache();
    }

    /// An Icechunk repository's storage requests and the bytes their bodies
    /// yielded, cumulative since the engine opened it (#1353); `None` for a
    /// plain store.
    pub fn icechunk_storage_counts(&self) -> Option<(u64, u64)> {
        self.source.storage_counts()
    }

    /// What an Icechunk repository fetched ahead of its reads (#1353);
    /// `None` for a plain store.
    pub fn icechunk_read_ahead(&self) -> Option<ReadAhead> {
        let [used, unused, skipped, serial, failed, expired] = self.source.prefetched()?;
        Some(ReadAhead {
            used,
            unused,
            skipped,
            serial,
            failed,
            expired,
            preloads_stopped: self.preloads_stopped.load(Ordering::Relaxed),
        })
    }

    /// Bytes an Icechunk repository fetched ahead that no decode has taken
    /// yet, held outside its payload cache (#1353); `None` for a plain
    /// store.
    pub fn icechunk_staged_bytes(&self) -> Option<u64> {
        self.source.staged_bytes()
    }

    fn poll_once(&self) {
        let published = self.catalog.load().revision.clone();
        let rebuilt = self
            .source
            .snapshot(published.as_deref())
            .and_then(|store| {
                store
                    .map(|store| {
                        catalog::build(
                            store.clone(),
                            &self.collection_id,
                            self.param_filter.as_deref(),
                            self.decoded_cache.clone(),
                        )
                        .map(|catalog| {
                            // Bounded: the previous catalog serves meanwhile.
                            if catalog.preload(&self.collection_id, self.preload_bound) {
                                self.preloads_stopped.fetch_add(1, Ordering::Relaxed);
                            }
                            (catalog, store)
                        })
                    })
                    .transpose()
            });
        match rebuilt {
            Ok(Some((new_catalog, store))) => {
                let current = self.catalog.load();
                if new_catalog.times != current.times
                    || new_catalog.runs.len() != current.runs.len()
                    || new_catalog.vars.len() != current.vars.len()
                {
                    log_loaded(&self.collection_id, &new_catalog);
                }
                // One atomic swap updates data + capabilities together.
                self.catalog.store(Arc::new(new_catalog));
                // Make the replacement visible before retiring the old
                // generation, so new requests never load a retired catalog.
                self.source.publish(&store);
                self.publish_demand();
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    "[{}] Zarr poll rebuild failed (keeping previous catalog): {e}",
                    self.collection_id
                );
            }
        }
    }
}

impl ds_poll::PollLoop for ZarrEngine {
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

/// The variables an EDR query addresses: every one when `parameters` is
/// absent, else exactly the named ones (case-insensitive; an unknown name
/// is a 400, `select_parameters`), in request order. Shared by position
/// and area so the two cannot drift.
fn select_vars<'a>(
    cat: &'a Catalog,
    parameters: Option<&[String]>,
) -> Result<Vec<&'a catalog::Variable>, DataServerError> {
    let names: Vec<&str> = cat.vars.iter().map(|v| v.name.as_str()).collect();
    let selected = ds_core::edr_engine::select_parameters(parameters, &names)?;
    if selected.is_empty() {
        return Err(DataServerError::InvalidParameter(
            "No parameters available".into(),
        ));
    }
    Ok(selected
        .into_iter()
        .filter_map(|name| cat.vars.iter().find(|v| v.name == name))
        .collect())
}

/// How the keep floor on a store's chunk cache is computed (#1314).
const CHUNK_KEEP_RULE: &str = "the first variable's chunks at the default time of the newest \
                               run, decoded size: at least their stored one; none after a day \
                               without a lookup";

/// The time-axis indices an EDR query addresses: every step when
/// `datetime` is absent, else the closed interval; none has no data → 404,
/// so a datetime list skips that instant. Shared by position, area and
/// trajectory so the window semantics cannot drift.
/// Returns `(indices, valid times of the run)`.
fn select_time_idx(
    cat: &Catalog,
    run: Option<usize>,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Result<(Vec<usize>, &[DateTime<Utc>]), DataServerError> {
    let times = cat.valid_times(run);
    let time_idx: Vec<usize> = match datetime {
        None => (0..times.len()).collect(),
        Some((start, end)) => times
            .iter()
            .enumerate()
            .filter(|(_, t)| **t >= start && **t <= end)
            .map(|(i, _)| i)
            .collect(),
    };
    if time_idx.is_empty() {
        return Err(DataServerError::LocationNotFound(
            "No data available for the requested time range".into(),
        ));
    }
    Ok((time_idx, times))
}

impl EdrEngine for ZarrEngine {
    /// Area and radius answers are fitted to the value budget (#1436).
    fn coarsens_areas(&self) -> bool {
        true
    }

    /// Forecast model runs as EDR instances (#337): one per reference-axis
    /// entry, each with its own valid times (run + leads). Empty for a
    /// non-forecast store.
    fn get_instances(&self) -> Vec<RunInfo> {
        let cat = self.catalog.load();
        instances::build_instances(&cat.runs, |_, &idx| cat.valid_times(Some(idx)).to_vec())
    }

    fn has_instances(&self) -> bool {
        !self.catalog.load().runs.is_empty()
    }

    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        self.catalog.load().runs.keys().copied().collect()
    }

    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        self.catalog.load().runs.keys().next_back().copied()
    }

    fn find_instance(&self, reference_time: DateTime<Utc>) -> Option<RunInfo> {
        let cat = self.catalog.load();
        cat.runs.get(&reference_time).map(|&idx| RunInfo {
            reference_time,
            valid_times: cat.valid_times(Some(idx)).to_vec(),
        })
    }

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
            "Zarr engine does not support location queries (use a position query)".into(),
        ))
    }

    fn get_parameters(&self) -> Vec<String> {
        self.catalog
            .load()
            .vars
            .iter()
            .map(|v| v.name.clone())
            .collect()
    }

    /// The catalog's snapshot, built with it (#1500).
    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        Arc::clone(&self.catalog.load().descriptions)
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let cat = self.catalog.load();
        Some((*cat.times.first()?, *cat.times.last()?))
    }

    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        let times = self.catalog.load().times.clone();
        if times.is_empty() {
            None
        } else {
            Some(times)
        }
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        Some(self.catalog.load().extent)
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec![
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
            "trajectory".to_string(),
        ]
    }

    /// Values along a WKT `LINESTRING` / `Z` / `M` / `ZM` path (#926),
    /// bilinear like position, read as bounded windows per path segment
    /// (see `trajectory.rs`). No vertical axis: a Z coordinate is ignored.
    fn query_trajectory(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        trajectory::query(
            &self.catalog.load(),
            coords,
            datetime,
            parameters,
            reference_time,
        )
    }

    /// Area query: a CRS84 `Grid` over the polygon's bbox at the store's
    /// native resolution while it fits the value budget, evenly coarser
    /// past it (`QueryPolygon::fit_grid`, #1436), every cell
    /// bilinearly sampled from one windowed read per variable and timestep,
    /// cells outside the polygon masked to null (#671). The steps the
    /// datetime window selects (every step without one) are always a `t`
    /// axis, one included: `[t, y, x]` (#1412).
    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let polygon = parse_area_coords(coords)?;
        let cat = self.catalog.load();
        if cat.times.is_empty() {
            return Err(DataServerError::no_data_yet());
        }

        let run = cat.resolve_run(reference_time)?;
        let (time_idx, run_times) = select_time_idx(&cat, run, datetime)?;

        let selected = select_vars(&cat, parameters)?;

        // A polygon entirely outside the store's coverage is a 404, not an
        // all-null 200 (GRIB and QueryData answer the same way).
        footprint::require_polygon(
            &polygon,
            Some(cat.extent),
            std::iter::empty(),
            |lon, lat| cat.covers(lon, lat),
        )?;

        // Native cell size in degrees from the (half-cell-expanded) extent and
        // the grid dimensions; a store with no grid size gets one cell.
        let [w, s, e, n] = cat.extent;
        let (res_lon, res_lat) = match cat.raster_info.grid_size {
            Some([nx, ny]) => ((e - w) / nx.max(1) as f64, (n - s) / ny.max(1) as f64),
            None => (0.0, 0.0),
        };
        // Every variable is one subset retrieval on this thread
        // (zarrs retrieval uses serial codec options — see the
        // crate notes — so the reads cannot fan out), and an unfiltered
        // request addresses every variable in the store. Cap the count and
        // point at `parameter-name` rather than stall the worker N times.
        if selected.len() > MAX_AREA_VARIABLES {
            return Err(DataServerError::QueryTooLarge(format!(
                "Area query addresses {} variables; at most {MAX_AREA_VARIABLES} per request — \
                 select them with parameter-name",
                selected.len()
            )));
        }

        // Native resolution while the answer fits the budget, evenly
        // coarser past it (#1436).
        let axes = polygon.fit_grid(res_lon, res_lat, time_idx.len(), selected.len())?;
        let (nx, ny) = axes.dims();
        let mask = polygon.cell_mask(&axes);

        // An antimeridian-crossing bbox (west > east) is read as two
        // windows, one per side of the seam — `axis_window` needs min ≤ max.
        // Known gap: the windows do not bracket each other across ±180°, so
        // on a periodic global store an output cell within half a native
        // cell of the seam interpolates from one side only (nearest fallback)
        // or is null. Periodic wrap-around sampling is #667's follow-up.
        let b = &polygon.bbox;
        let bboxes: Vec<[f64; 4]> = if b.crosses_antimeridian() {
            vec![
                [b.west, b.south, 180.0, b.north],
                [-180.0, b.south, b.east, b.north],
            ]
        } else {
            vec![[b.west, b.south, b.east, b.north]]
        };
        // One hyperslab per (variable, seam side) spanning the first..last
        // matched index; steps are then addressed by offset, so the read is
        // correct even if the axis were not strictly ascending (gaps just
        // read a few unused steps).
        let (t0, t1) = (
            *time_idx.iter().min().expect("non-empty"),
            *time_idx.iter().max().expect("non-empty"),
        );
        // The output grid may be coarsened to fit the budget, but the store
        // read covers the bbox at NATIVE resolution × the whole span: budget
        // that too, or a global bbox on a fine store would pull the entire
        // array through the blocking bridge before the output budget ever
        // applied. A finer output grid reads nothing more.
        let (read_cols, read_rows) = bboxes
            .iter()
            .filter_map(|bb| cat.window_dims(*bb))
            .fold((0, 0), |(c, r), (nc, nr)| (c + nc, r.max(nr)));
        check_area_budget(t1 - t0 + 1, read_rows, read_cols, selected.len()).map_err(|e| {
            match e {
                // Extend the inner message; re-wrapping the Display form would
                // double the "Query too large:" prefix.
                DataServerError::QueryTooLarge(m) => DataServerError::QueryTooLarge(format!(
                    "{m} (native-resolution store read; the polygon covers {read_cols} × \
                     {read_rows} source cells per timestep)"
                )),
                other => other,
            }
        })?;
        let out_times: Vec<DateTime<Utc>> = time_idx.iter().map(|&i| run_times[i]).collect();
        // The windows' cold inner chunks, of every variable, together first
        // (#1353).
        let mut reads = Vec::new();
        for &v in &selected {
            for bb in &bboxes {
                if let Some(read) = cat.window_read(v, run, t0..t1 + 1, *bb)? {
                    reads.push((v, read.subset));
                }
            }
        }
        cat.prefetch(&reads);
        let mut params_map = HashMap::new();
        let mut ranges = HashMap::new();
        for v in selected {
            // One subset retrieval per (variable, seam side) for the whole
            // span — `windows[side][step]`; a side
            // entirely off the grid contributes nothing.
            let windows: Vec<Vec<catalog::Window>> = bboxes
                .iter()
                .map(|bb| cat.read_window_span(v, run, t0..t1 + 1, *bb))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .collect();
            // The 1-D lon/lat axes make the window position separable: each
            // output column's and row's fractional window pixel once per
            // seam side (every step of a side shares its axes), not two
            // axis searches per cell and step. A side's window holds
            // longitudes within ±180°, where the answer's axis runs on past
            // 180° (#1679).
            let positions: Vec<(Vec<f64>, Vec<f64>)> = windows
                .iter()
                .map(|side| match side.first() {
                    Some(window) => (
                        axes.x
                            .iter()
                            .map(|&x| window.frac_px(crs84_lon(x), 0.0).0)
                            .collect(),
                        axes.y.iter().map(|&y| window.frac_px(0.0, y).1).collect(),
                    ),
                    None => (Vec::new(), Vec::new()),
                })
                .collect();
            let mut values: Vec<Option<f64>> = Vec::with_capacity(time_idx.len() * ny * nx);
            for &ti in &time_idx {
                ds_core::deadline::check()?;
                let step = ti - t0;
                for iy in 0..ny {
                    ds_core::deadline::check()?;
                    for ix in 0..nx {
                        values.push(if mask[axes.index(ix, iy)] {
                            windows
                                .iter()
                                .zip(&positions)
                                .find_map(|(side, (cols, rows))| {
                                    side[step].bilinear_at(cols[ix], rows[iy])
                                })
                        } else {
                            None
                        });
                    }
                }
            }
            params_map.insert(
                v.name.clone(),
                ParameterDescription {
                    label: v.label.clone(),
                    unit: v.units.clone(),
                    observed_property: v.name.clone(),
                    standard_name: v.standard_name.clone(),
                },
            );
            ranges.insert(
                v.name.clone(),
                NdArray {
                    shape: vec![out_times.len(), ny, nx],
                    axis_names: vec!["t".to_string(), "y".to_string(), "x".to_string()],
                    values,
                    precision: v.precision(),
                },
            );
        }

        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::Grid {
                x: axes.x,
                y: axes.y,
                t: Some(out_times),
                z: None,
                coarsened: axes.coarsened,
            },
            parameters: params_map,
            ranges,
        }))
    }

    /// A point series per variable, bilinear over the 2×2 neighbourhood.
    /// The variables' cold inner chunks are fetched together first (#1353).
    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let mut response = None;
        self.query_positions(
            &[coords.to_owned()],
            datetime,
            parameters,
            z,
            reference_time,
            &mut |coverage| {
                response = Some(coverage);
                Ok(())
            },
        )?;
        response.ok_or_else(|| DataServerError::Engine("position query returned nothing".into()))
    }

    /// MULTIPOINT: every point's cold inner chunks, of every variable, are
    /// fetched together before the points are sampled in order (#1353).
    fn query_positions(
        &self,
        points: &[String],
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
        emit: &mut dyn FnMut(CoverageResponse) -> Result<(), DataServerError>,
    ) -> Result<(), DataServerError> {
        ds_core::deadline::check()?;
        let points: Vec<(f64, f64)> = points
            .iter()
            .map(|point| parse_coords(point))
            .collect::<Result<_, _>>()?;
        let cat = self.catalog.load();
        if cat.times.is_empty() {
            return Err(DataServerError::no_data_yet());
        }

        let run = cat.resolve_run(reference_time)?;
        let (time_idx, run_times) = select_time_idx(&cat, run, datetime)?;
        let out_times: Vec<DateTime<Utc>> = time_idx.iter().map(|&i| run_times[i]).collect();

        let selected = select_vars(&cat, parameters)?;

        // A response the API will refuse for its size reads nothing: every
        // point carries a value per variable and step (#1500).
        ds_core::feature::check_position_budget(points.len(), selected.len(), time_idx.len())?;
        footprint::require_any(
            points.iter().map(|&(lon, lat)| cat.covers(lon, lat)),
            "position",
        )?;
        let mut reads = Vec::new();
        for &(lon, lat) in &points {
            for &v in &selected {
                if let Some(read) = cat.position_read(v, run, lon, lat, &time_idx)? {
                    reads.push((v, read.subset));
                }
            }
        }
        cat.prefetch(&reads);

        for (lon, lat) in points {
            ds_core::deadline::check()?;
            let mut params_map = HashMap::new();
            let mut ranges = HashMap::new();
            for &v in &selected {
                let values = cat.sample_series(v, run, lon, lat, &time_idx)?;
                params_map.insert(
                    v.name.clone(),
                    ParameterDescription {
                        label: v.label.clone(),
                        unit: v.units.clone(),
                        observed_property: v.name.clone(),
                        standard_name: v.standard_name.clone(),
                    },
                );
                ranges.insert(
                    v.name.clone(),
                    NdArray {
                        shape: vec![out_times.len()],
                        axis_names: vec!["t".to_string()],
                        values,
                        precision: v.precision(),
                    },
                );
            }
            emit(CoverageResponse::Single(QueryResult {
                domain: DomainDescription::PointSeries {
                    x: lon,
                    y: lat,
                    t: out_times.clone(),
                    z: None,
                },
                parameters: params_map,
                ranges,
            }))?;
        }
        Ok(())
    }
}

/// Build the `ds-storage`-backed store for a Zarr collection.
///
/// - Remote: `endpoint` + `bucket` (+ required `path`) → an S3 store rooted at
///   `path` within the bucket.
/// - Local: `data_path` (a directory, or an `s3://` / `http(s)://` URL),
///   optionally suffixed by `path`. `ds_storage::build_store` picks the backend.
fn build_store(collection_id: &str, config: &ZarrConfig) -> Result<DsStore, DataServerError> {
    if let (Some(endpoint), Some(bucket)) = (config.endpoint.as_deref(), config.bucket.as_deref()) {
        // `path` is required for a remote source — enforced in
        // `ServerConfig::validate` ("remote zarr (endpoint+bucket) requires
        // 'path'"), so by here it is always present.
        let path = config.path.as_deref().unwrap_or_default();
        let ds = ds_storage::build_s3_store_from_parts(endpoint, bucket).map_err(|e| {
            DataServerError::Config(format!(
                "Collection '{collection_id}': failed to open S3 Zarr store \
                 (endpoint={}, bucket={bucket}): {e}",
                ds_core::redact::url(endpoint)
            ))
        })?;
        return Ok(DsStore::new(
            ds.for_collection(collection_id),
            path,
            config.effective_cache_mb(),
        ));
    }

    let data_path = config.data_path.as_deref().ok_or_else(|| {
        DataServerError::Config(format!(
            "Collection '{collection_id}': zarr engine requires 'data_path' or 'endpoint'+'bucket'"
        ))
    })?;
    // Optional `path` is a relative sub-path under `data_path` (config-validated
    // to contain no leading slash or `..`).
    let location = match &config.path {
        Some(p) => format!(
            "{}/{}",
            data_path.trim_end_matches('/'),
            p.trim_matches('/')
        ),
        None => data_path.to_string(),
    };
    let (ds, prefix) = ds_storage::build_store(&location).map_err(|e| {
        DataServerError::Config(format!(
            "Collection '{collection_id}': failed to open Zarr store '{}': {e}",
            ds_core::redact::url(&location)
        ))
    })?;
    Ok(DsStore::new(
        ds.for_collection(collection_id),
        prefix.as_ref().to_string(),
        config.effective_cache_mb(),
    ))
}

/// The catalog's wind components for `ds_core::wind::DerivedWind` (#897):
/// an `Arc` clone of the snapshot built with the catalog.
impl ds_core::wind::WindSource for ZarrEngine {
    fn wind_facts(&self) -> Arc<ds_core::wind::WindFacts> {
        self.catalog.load().wind.clone()
    }
}

impl MapEngine for ZarrEngine {
    #[allow(clippy::too_many_arguments)]
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        parameter: Option<&str>,
        _z: Option<f64>, // Zarr collections expose no vertical dimension yet
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        ds_core::deadline::check()?;
        let cat = self.catalog.load();
        let run = cat.resolve_run(reference_time)?;
        let var = match parameter {
            Some(p) => cat.vars.iter().find(|v| v.name.eq_ignore_ascii_case(p)),
            None => cat.vars.first(),
        }
        .ok_or_else(|| {
            DataServerError::InvalidParameter(
                parameter
                    .map(|p| format!("Unknown parameter '{p}'"))
                    .unwrap_or_else(|| "No parameters available".into()),
            )
        })?;

        let time_idx = nearest_time_idx(cat.valid_times(run), time)
            .ok_or_else(DataServerError::no_data_yet)?;

        let n = (width as usize) * (height as usize);
        let Some(window) = cat.read_window(var, run, time_idx, bbox)? else {
            // bbox entirely outside the grid → fully transparent tile.
            return Ok(RasterTile {
                width,
                height,
                values: vec![None; n].into(),
            });
        };

        let mut values = Vec::with_capacity(n);
        match output_crs {
            OutputCrs::Projected { .. } => {
                // Projected output runs `Crs::inverse` per node — expensive — so
                // compose the output→source pixel map on a coarse
                // `ProjectionGrid` and interpolate it, rather than projecting per
                // output pixel (CLAUDE.md "never project per output pixel").
                let grid = ProjectionGrid::build_2d(
                    width,
                    height,
                    window.ncols() as u32,
                    window.nrows() as u32,
                    |fx, fy| output_crs.project_node(bbox, fx, fy),
                    |lon, lat| window.frac_px(lon, lat),
                );
                // Domain guard (#449): bound the output to the source footprint
                // so the coarse grid can't map a far-away output pixel onto valid
                // source data. For today's geographic Zarr grids the `frac_px`
                // map is affine/monotonic and can't alias far points back onto the
                // grid (out-of-range → nodata already), so this is belt-and-
                // suspenders; it becomes load-bearing for projected source grids
                // (Phase 4 STAC per-item-CRS, e.g. HRRR/Lambert), whose forward
                // aliases like the TM/stereographic raster engines do.
                //
                // `footprint_pixel_window` REQUIRES `spatial_extent` to be a WGS84
                // [w,s,e,n] envelope (it feeds it to `world_to_fraction` as
                // lon/lat). That holds today — the catalog builds `extent` from the
                // lon/lat CF coordinate arrays. Phase 4 projected sources must keep
                // this invariant (reproject the native extent to WGS84 before
                // storing it) or this guard would compute a nonsense window.
                let (px_lo, px_hi, py_lo, py_hi) = cat
                    .raster_info
                    .spatial_extent
                    .map(|env| output_crs.footprint_pixel_window(bbox, env, width, height))
                    .unwrap_or((0, width.saturating_sub(1), 0, height.saturating_sub(1)));
                for oy in 0..height {
                    ds_core::deadline::check()?;
                    let in_y = oy >= py_lo && oy <= py_hi;
                    for ox in 0..width {
                        if !in_y || ox < px_lo || ox > px_hi {
                            values.push(None);
                            continue;
                        }
                        let (col_f, row_f) = grid.sample(ox, oy);
                        values.push(window.bilinear_at(col_f, row_f));
                    }
                }
            }
            OutputCrs::Wgs84 | OutputCrs::WebMercator => {
                // `project_node` is cheap here (no inverse projection), so sample
                // per pixel directly for full accuracy.
                for row in 0..height {
                    ds_core::deadline::check()?;
                    let fy = (row as f64 + 0.5) / height as f64;
                    for col in 0..width {
                        let fx = (col as f64 + 0.5) / width as f64;
                        let (lon, lat) = output_crs.project_node(bbox, fx, fy);
                        values.push(window.sample(lon, lat));
                    }
                }
            }
        }

        Ok(RasterTile {
            width,
            height,
            values: values.into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.catalog.load().raster_info).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.catalog.load().raster_info.clone()
    }

    fn content_version(&self) -> u64 {
        self.catalog.load().content_version
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The cache-key authority (#507): the exact timestep
        // `get_raster_tile` will render, via the SAME run selection and
        // `nearest_time_idx` the render path uses. An empty time axis (or an
        // unknown run) falls back to the requested time — the render errors
        // and caches nothing.
        let cat = self.catalog.load();
        let Ok(run) = cat.resolve_run(reference_time) else {
            return time;
        };
        let times = cat.valid_times(run);
        nearest_time_idx(times, time).map(|i| times[i]).or(time)
    }

    /// A run's own valid times (#337): `RasterInfo::times` is the latest
    /// run's. From the catalog snapshot.
    fn run_times(
        &self,
        _parameter: Option<&str>,
        run: DateTime<Utc>,
    ) -> Option<Arc<[DateTime<Utc>]>> {
        self.catalog.load().run_times(run)
    }

    fn resolve_reference_time(
        &self,
        _time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The run-axis cache key (#521): the concrete run `get_raster_tile`
        // reads — `None` ⇒ the latest run's reference time. An unknown run
        // echoes the request (the render 404s and caches nothing); a
        // non-forecast store has no run.
        let cat = self.catalog.load();
        match cat.resolve_run(reference_time) {
            Ok(run) => cat.run_time(run),
            Err(_) => reference_time,
        }
    }
}

/// Index of the time step nearest `time` (latest when `time` is `None`).
fn nearest_time_idx(times: &[DateTime<Utc>], time: Option<DateTime<Utc>>) -> Option<usize> {
    if times.is_empty() {
        return None;
    }
    match time {
        None => Some(times.len() - 1),
        Some(t) => times
            .iter()
            .enumerate()
            .min_by_key(|(_, dt)| (dt.signed_duration_since(t)).num_seconds().abs())
            .map(|(i, _)| i),
    }
}

fn log_loaded(collection_id: &str, cat: &Catalog) {
    tracing::info!(
        "[{}] Loaded Zarr store: {} variable(s) [{}], {} time step(s), {} run(s)",
        collection_id,
        cat.vars.len(),
        cat.vars
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        cat.times.len(),
        cat.runs.len(),
    );
}

/// Parse EDR position coordinates: `POINT(lon lat)` or `lon,lat`. Returns
/// `(lon, lat)`.
fn parse_coords(coords: &str) -> Result<(f64, f64), DataServerError> {
    let trimmed = coords.trim();
    if let Some(inner) = trimmed
        .strip_prefix("POINT(")
        .or_else(|| trimmed.strip_prefix("POINT ("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split_whitespace().collect();
        if parts.len() == 2 {
            let lon = parts[0].parse().map_err(|_| {
                DataServerError::InvalidParameter(format!("Invalid longitude: {}", parts[0]))
            })?;
            let lat = parts[1].parse().map_err(|_| {
                DataServerError::InvalidParameter(format!("Invalid latitude: {}", parts[1]))
            })?;
            return Ok((lon, lat));
        }
    }
    let parts: Vec<&str> = trimmed.split(',').collect();
    if parts.len() == 2 {
        let lon = parts[0].trim().parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid longitude: {}", parts[0]))
        })?;
        let lat = parts[1].trim().parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid latitude: {}", parts[1]))
        })?;
        return Ok((lon, lat));
    }
    Err(DataServerError::InvalidParameter(
        "Expected POINT(lon lat) or lon,lat format".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store that does not open is named without its URL's secrets (#1609).
    #[test]
    fn a_store_that_does_not_open_shows_no_url_secret() {
        let config = ZarrConfig::auto_local("https://u:s3cret@h.example:port/a?sig=s3cret".into());
        let error = build_store("signed", &config).err().unwrap().to_string();
        assert!(error.contains("https://<redacted>"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[test]
    fn parse_point_and_csv() {
        assert_eq!(parse_coords("POINT(24.9 60.2)").unwrap(), (24.9, 60.2));
        assert_eq!(parse_coords("24.9,60.2").unwrap(), (24.9, 60.2));
        assert!(parse_coords("garbage").is_err());
    }
}

#[cfg(test)]
mod empty_tests;
#[cfg(test)]
mod keep_tests;
#[cfg(test)]
mod moisture_tests;
#[cfg(test)]
mod refresh_tests;
#[cfg(test)]
mod wind_tests;
