use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_poll::{FirstTick, Shutdown};

use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{parse_area_coords, MAX_EXACT_AREA_CELLS};
use ds_core::footprint;
use ds_core::instances::{self, RunInfo};
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile};
use ds_core::model::{
    CoverageResponse, DomainDescription, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult, ValuePrecision,
};
use ds_core::moisture::MoistureRole;
use ds_core::temp_files;
use ds_core::trajectory::{GridSpacing, TrajectoryAxes, TrajectoryPath, TrajectoryPlan};
use ds_core::wind::{GridAxes, ParameterFacts, VectorFrame, WindFacts, WindRole, WindSource};

use crate::parse::{FileVersion, Packing, ParamInfo, QueryData, QueryDataError};
use crate::units;

/// The precision of every EDR range (#1341): QueryData stores each value as
/// a 4-byte `f32` ([`QueryData::value`]), and interpolation adds no digits.
const VALUE_PRECISION: ValuePrecision = ValuePrecision::F32;

/// One retained model run: a parsed `.sqd` file plus its source path (for
/// change detection on poll). Keyed in [`RunSet`] by the file's origin time.
struct RunEntry {
    data: Arc<QueryData>,
    path: PathBuf,
    /// The run's valid times, `data.times` shared, for a map naming the run
    /// (#337): a request clones the `Arc`.
    times: Arc<[DateTime<Utc>]>,
}

impl RunEntry {
    fn new(data: Arc<QueryData>, path: PathBuf) -> Self {
        let times = data.times.as_slice().into();
        Self { data, path, times }
    }
}

/// The compressed files whose content did not load, at the version tried. A
/// plain file that does not parse costs a poll its header; a compressed one
/// costs unpacking it, up to gigabytes every poll, so it is tried again only
/// once it changes (#39).
type Refused = HashMap<PathBuf, FileVersion>;

/// The retained model runs, keyed by origin (analysis / forecast reference)
/// time, ascending — so `values().next_back()` is the latest run. Swapped
/// atomically on poll. See [`ds_core::instances`].
struct RunSet {
    runs: BTreeMap<DateTime<Utc>, RunEntry>,
    /// The latest run's wind components (#897), built with the set.
    wind: Option<Arc<WindFacts>>,
    /// The map metadata of these runs (#1485), built with the set and
    /// swapped with it, so `raster_info_shared` is an `Arc` clone and a
    /// reader never sees new runs with old metadata.
    raster_info: Arc<RasterInfo>,
    /// The latest run's EDR descriptions, built with the set for the same
    /// reason: collection metadata reads them per request (#1500).
    descriptions: Arc<ParameterDescriptions>,
}

impl Default for RunSet {
    fn default() -> Self {
        Self::new(BTreeMap::new(), None)
    }
}

impl RunSet {
    /// The set of `runs`, with what it states built once: the latest run's
    /// wind facts and the map metadata, its default parameter the one
    /// `wms_parameter` names.
    fn new(runs: BTreeMap<DateTime<Utc>, RunEntry>, wms_parameter: Option<&str>) -> Self {
        let latest = runs.values().next_back().map(|latest| &latest.data);
        let wind = latest.map(|data| Arc::new(wind_facts(data)));
        let descriptions = Arc::new(
            latest
                .map(|data| {
                    data.params
                        .iter()
                        .map(|p| (p.name.clone(), description(p)))
                        .collect()
                })
                .unwrap_or_default(),
        );
        let raster_info = Arc::new(raster_info_of(&runs, wms_parameter));
        Self {
            runs,
            wind,
            raster_info,
            descriptions,
        }
    }

    /// The latest (most recent reference time) run, if any.
    fn latest(&self) -> Option<&RunEntry> {
        self.runs.values().next_back()
    }
}

/// QueryData engine serving multi-parameter NWP/observation gridded data.
///
/// Polls a directory for `.sqd` files and retains the most recent `max_runs`
/// as model runs (keyed by origin time), exposing each as an OGC EDR instance /
/// WMS `reference_time` (#337). The newest run is the default for un-pinned
/// queries. New/removed files are picked up on poll and the run set is swapped
/// atomically via `ArcSwap`; already-loaded files are reused (not re-parsed).
pub struct QueryDataEngine {
    /// Retained model runs. Swapped atomically on poll.
    runs: ArcSwap<RunSet>,
    /// Directory to poll for .sqd files.
    data_dir: PathBuf,
    /// Parameter name to render for MapEngine (matched by name on each load).
    wms_parameter: Option<String>,
    /// Collection ID for logging.
    collection_id: String,
    /// Poll interval.
    poll_interval: Duration,
    /// How many recent runs to retain (>= 1).
    max_runs: usize,
    /// The vertical level every run serves; `None` is each file's first (#41).
    level: Option<f64>,
    /// Compressed files that did not load, and must change to be tried
    /// again ([`Refused`]). Only the load and the poll loop lock it.
    refused: Mutex<Refused>,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481).
    shutdown: Shutdown,
    /// When the engine loaded or a poll last found a loadable run set
    /// ([`Self::poll_age`]). Not the data's age: a poll that finds the same
    /// files again stamps it too (#1007).
    polled_at: Mutex<Option<DateTime<Utc>>>,
}

impl QueryDataEngine {
    /// [`Self::with_level`] serving each file's first level.
    pub fn new(
        data_dir: &Path,
        collection_id: &str,
        wms_parameter: Option<&str>,
        poll_interval_secs: u64,
        max_runs: usize,
    ) -> Result<Self, DataServerError> {
        Self::with_level(
            data_dir,
            collection_id,
            wms_parameter,
            poll_interval_secs,
            max_runs,
            None,
        )
    }

    /// Create a new QueryDataEngine that polls a directory for .sqd files,
    /// serving the vertical level whose value is `level`, or each file's
    /// first level for `None` (#41).
    ///
    /// Loads the retained runs immediately. An error when none loads, saying
    /// why the newest file did not.
    pub fn with_level(
        data_dir: &Path,
        collection_id: &str,
        wms_parameter: Option<&str>,
        poll_interval_secs: u64,
        max_runs: usize,
        level: Option<f64>,
    ) -> Result<Self, DataServerError> {
        let max_runs = max_runs.max(1);
        let files = list_sqd_files(data_dir);
        let mut refused = Refused::new();
        let (runset, newest_error) = build_runset(
            &files,
            max_runs,
            &RunSet::default(),
            &mut refused,
            wms_parameter,
            level,
            collection_id,
        );
        if runset.runs.is_empty() {
            let reason = newest_error.map_or_else(String::new, |e| format!(": {e}"));
            return Err(DataServerError::Engine(format!(
                "[{collection_id}] No loadable .sqd files found in {}{reason}",
                data_dir.display()
            )));
        }

        Ok(Self {
            runs: ArcSwap::from_pointee(runset),
            data_dir: data_dir.to_path_buf(),
            wms_parameter: wms_parameter.map(String::from),
            collection_id: collection_id.to_string(),
            poll_interval: Duration::from_secs(poll_interval_secs.max(1)),
            max_runs,
            level,
            refused: Mutex::new(refused),
            shutdown: Shutdown::new(),
            polled_at: Mutex::new(Some(Utc::now())),
        })
    }

    /// Run the directory poll loop. Exits when `shutdown()` is called.
    pub async fn poll_loop(&self) {
        let mut ticker = self.shutdown.ticker(self.poll_interval, FirstTick::Skip);
        while ticker.tick().await {
            self.poll_once();
        }
        tracing::info!("[{}] Poll loop shutting down", self.collection_id);
    }

    /// Signal the polling loop to stop.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    fn poll_once(&self) {
        // List the directory once; reuse for the staleness guard and the rebuild.
        let files = list_sqd_files(&self.data_dir);
        if files.is_empty() {
            return; // no files (or unreadable dir) — keep current data
        }

        let prev = self.runs.load();
        let (new_set, _) = build_runset(
            &files,
            self.max_runs,
            &prev,
            &mut self.refused.lock().unwrap_or_else(|e| e.into_inner()),
            self.wms_parameter.as_deref(),
            self.level,
            &self.collection_id,
        );
        if new_set.runs.is_empty() {
            return; // nothing loadable (e.g. all files corrupt) — keep old data
                    // and do NOT stamp the poll; poll_age keeps growing.
        }

        // We have a usable run set — stamp the poll (reflects loadable data, not
        // merely a readable directory).
        *self.polled_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Utc::now());

        // Swap only when the retained runs changed: a file added or removed,
        // or one reloaded because it changed under its name.
        let runs_of = |set: &RunSet| -> BTreeSet<(PathBuf, *const QueryData)> {
            set.runs
                .values()
                .map(|e| (e.path.clone(), Arc::as_ptr(&e.data)))
                .collect()
        };
        if runs_of(&prev) != runs_of(&new_set) {
            self.runs.store(Arc::new(new_set));
        }
    }

    /// The data for a requested model run: `None` ⇒ the latest run; `Some(rt)` ⇒
    /// the run with exactly that reference time (absent ⇒ error → 404). Shares
    /// the selection rule with every forecast engine via [`instances::select_run`].
    /// No run at all is [`DataServerError::no_data_yet`] (404, #1499).
    fn select_data(
        &self,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<Arc<QueryData>, DataServerError> {
        let set = self.runs.load();
        if set.runs.is_empty() {
            return Err(DataServerError::no_data_yet());
        }
        instances::select_run(&set.runs, reference_time)
            .map(|(_, e)| e.data.clone())
            .ok_or_else(|| match reference_time {
                Some(rt) => DataServerError::ReferenceTimeNotFound(format!(
                    "no model run for reference time {rt}"
                )),
                None => DataServerError::no_data_yet(),
            })
    }

    /// The run a request reads values from: [`Self::select_data`], once its
    /// file is still as long as its mapping ([`QueryData::check_length`]).
    /// A run whose file was shortened in place since it was loaded answers
    /// 503 until the poll reloads it, and warns once.
    fn select_readable(
        &self,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<Arc<QueryData>, DataServerError> {
        let data = self.select_data(reference_time)?;
        if let Err(e) = data.check_length() {
            if data.first_shortened() {
                tracing::warn!(
                    "[{}] run {}: {e}; its values are not read until the poll reloads it \
                     (replace .sqd files by rename, not in place)",
                    self.collection_id,
                    data.origin_time
                );
            }
            return Err(DataServerError::ResourceExhausted);
        }
        Ok(data)
    }

    /// A snapshot of the latest run's data (for run-agnostic metadata). The
    /// engine always retains at least one run after construction.
    fn latest_data(&self) -> Option<Arc<QueryData>> {
        self.runs.load().latest().map(|e| e.data.clone())
    }

    /// Resolve the map parameter index for the current data snapshot.
    fn resolve_map_param_idx(&self, data: &QueryData) -> usize {
        map_param_idx(data, self.wms_parameter.as_deref())
    }

    /// Check if this engine has data loaded.
    pub fn has_data(&self) -> bool {
        self.latest_data().is_some_and(|d| !d.times.is_empty())
    }

    /// The collection ID this engine serves.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// Age of the newest run, for `/health` `data_age_secs` and the
    /// `collection_data_age_seconds` gauge (#1007): now minus its origin
    /// time, the reference time in the file header that keys the run and is
    /// its EDR instance id. An analysis file's origin time is its analysis
    /// time, so analysis-only data needs no other rule; a forecast's newest
    /// valid time lies in the future and would say nothing about the feeder.
    /// It keeps growing while the feeder is stalled, even though every poll
    /// still finds the old files.
    pub fn data_age(&self) -> Option<chrono::Duration> {
        self.newest_time().map(|newest| Utc::now() - newest)
    }

    /// The newest run's origin time, which [`Self::data_age`] is measured
    /// from; the server times its arrival for the
    /// `collection_expected_delay_seconds` gauge (#1389).
    pub fn newest_time(&self) -> Option<DateTime<Utc>> {
        self.runs.load().runs.keys().next_back().copied()
    }

    /// The spacing of the newest runs' origin times, the timeline
    /// [`Self::data_age`] is measured on, for the
    /// `collection_expected_interval_seconds` gauge (#1375):
    /// [`ds_core::health::expected_interval`]. `None` below two runs
    /// (`max_runs = 1`).
    pub fn expected_interval(&self) -> Option<chrono::Duration> {
        ds_core::health::expected_interval(self.runs.load().runs.keys().rev().copied())
    }

    /// Time since the engine loaded or a poll last found a loadable run set,
    /// for `/health` `poll_age_secs`. It grows while the directory is
    /// unreadable, empty or holds only unloadable files (the old runs are
    /// kept), not while the files merely stop changing: that is
    /// [`Self::data_age`].
    pub fn poll_age(&self) -> Option<chrono::Duration> {
        let polled_at = self.polled_at.lock().unwrap_or_else(|e| e.into_inner());
        polled_at.map(|t| Utc::now() - t)
    }
}

impl ds_poll::PollLoop for QueryDataEngine {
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

impl EdrEngine for QueryDataEngine {
    /// Area and radius answers are fitted to the value budget (#1436).
    fn coarsens_areas(&self) -> bool {
        true
    }

    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }

    /// Each retained `.sqd` file is a model run / EDR instance (latest last),
    /// with its own valid times.
    fn get_instances(&self) -> Vec<RunInfo> {
        let set = self.runs.load();
        instances::build_instances(&set.runs, |_, e| e.data.times.clone())
    }

    fn has_instances(&self) -> bool {
        !self.runs.load().runs.is_empty()
    }

    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        self.runs.load().runs.keys().copied().collect()
    }

    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        self.runs.load().runs.keys().next_back().copied()
    }

    fn find_instance(&self, reference_time: DateTime<Utc>) -> Option<RunInfo> {
        let set = self.runs.load();
        set.runs.get(&reference_time).map(|e| RunInfo {
            reference_time,
            valid_times: e.data.times.clone(),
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
            "QueryData engine does not support location queries (use position query)".into(),
        ))
    }

    fn get_parameters(&self) -> Vec<String> {
        let Some(data) = self.latest_data() else {
            return Vec::new();
        };
        data.params.iter().map(|p| p.name.clone()).collect()
    }

    /// The latest run's, from the run set (#1500).
    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        Arc::clone(&self.runs.load().descriptions)
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let data = self.latest_data()?;
        let first = data.times.first()?;
        let last = data.times.last()?;
        Some((*first, *last))
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        let data = self.latest_data()?;
        Some(data.grid.lonlat_extent())
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec![
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
            "trajectory".to_string(),
        ]
    }

    /// Trajectory query (#926): values along a WKT `LINESTRING` / `Z` / `M`
    /// / `ZM` path, densified to about one sample per grid cell crossed and
    /// bilinearly interpolated like position. The run's grid is memory
    /// mapped, so sampling does no I/O; each sample is projected once and
    /// reused by every parameter and timestep. No vertical axis: a Z
    /// coordinate is ignored.
    fn query_trajectory(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let path = TrajectoryPath::parse(coords)?;
        let data = self.select_readable(reference_time)?;
        // A 2-D path takes the position query's steps; an M path snaps to
        // any step of the run.
        let time_indices = find_time_range(&data, datetime.filter(|_| !path.has_m));
        let times: Vec<DateTime<Utc>> = time_indices.iter().map(|(_, t)| *t).collect();
        let selected = select_parameters(&data, parameters)?;
        // The native cell size the area query samples at: exact for lat-lon
        // grids, a fair mean for projected ones.
        let extent = data.grid.lonlat_extent();
        let spacing =
            GridSpacing::from_extent(extent, [data.grid.nx as usize, data.grid.ny as usize])
                .ok_or_else(|| DataServerError::Engine("QueryData grid has no extent".into()))?;
        let plan = TrajectoryPlan::new(
            &path,
            spacing,
            TrajectoryAxes {
                times: &times,
                vertical: None,
                z: None,
            },
            selected.len(),
        )?;

        // Project each sample once (per vertex, never per output pixel).
        let source = data.grid.source();
        let pixels: Vec<(f64, f64)> = plan
            .points()
            .iter()
            .map(|&(lon, lat)| source.position(lon, lat))
            .collect();
        footprint::require_any(pixels.iter().map(|&px| source.covers(px)), "trajectory")?;
        let values: Vec<Vec<Vec<Option<f64>>>> = selected
            .iter()
            .map(|parameter| {
                plan.fields()
                    .iter()
                    .map(|field| {
                        let ti = time_indices[field.time].0;
                        field
                            .points
                            .iter()
                            .map(|&p| {
                                let (col_f, row_f) = pixels[p];
                                sample_grid_bilinear(&data, col_f, row_f, parameter.index, ti)
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let descriptions: Vec<(String, ParameterDescription)> = selected
            .iter()
            .map(|parameter| (parameter.key.to_string(), description(parameter.param)))
            .collect();
        plan.into_response(
            &descriptions,
            &vec![VALUE_PRECISION; descriptions.len()],
            &values,
        )
    }

    /// Area query: a CRS84 `Grid` over the polygon's bbox at the source's
    /// native resolution while it fits the value budget, evenly coarser
    /// past it (`QueryPolygon::fit_grid`, #1436), every cell bilinearly
    /// interpolated from the run's grid and cells outside the
    /// polygon masked to null (#671). The steps the datetime window selects
    /// (every step without one) are always a `t` axis, one included: `[t, y,
    /// x]` (#1412).
    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let polygon = parse_area_coords(coords)?;
        let data = self.select_readable(reference_time)?;

        let time_indices = find_time_range(&data, datetime);
        if time_indices.is_empty() {
            // No step in the window: no data (404), so a datetime list
            // skips the instant.
            return Err(DataServerError::LocationNotFound(
                "No data available for the requested time range".into(),
            ));
        }

        let selected = select_parameters(&data, parameters)?;

        let extent = data.grid.lonlat_extent();
        // Native resolution in degrees from the grid's corner coordinates —
        // exact for lat-lon grids, a fair mean cell size for projected ones.
        // An extent across the antimeridian is `west > east` (#1194).
        let (lon_span, lat_span) = ds_core::geo::crs84_bbox_spans(extent);
        let res_lon = lon_span / data.grid.nx.max(1) as f64;
        let res_lat = lat_span / data.grid.ny.max(1) as f64;
        // Native resolution while the answer fits the budget, evenly
        // coarser past it (#1436).
        let axes = polygon.fit_grid(res_lon, res_lat, time_indices.len(), selected.len())?;
        let (nx, ny) = axes.dims();

        // Each cell's fractional grid pixel ONCE; parameters and timesteps
        // then reuse it. `None` = masked. A lat/lon grid's position is
        // affine, so exact per cell, as is a projected grid's (LCC,
        // stereographic, rotated lat-lon) up to `MAX_EXACT_AREA_CELLS`; past
        // that its CRS forward transform per cell would dominate the answer
        // (Critical Rule 5), so a larger grid's comes from the coarse
        // output→source map the map path uses, as a map pixel's does
        // (#1190, #1436).
        let mask = polygon.cell_mask(&axes);
        let source = data.grid.source();
        let exact = matches!(data.grid.area.crs, ds_core::geo::Crs::Wgs84)
            || nx * ny <= MAX_EXACT_AREA_CELLS;
        let cell_px: Vec<Option<(f64, f64)>> = if exact {
            axes.y
                .iter()
                .enumerate()
                .flat_map(|(iy, &y)| {
                    let (axes, mask) = (&axes, &mask);
                    axes.x.iter().enumerate().map(move |(ix, &x)| {
                        mask[axes.index(ix, iy)].then(|| source.position(x, y))
                    })
                })
                .collect()
        } else {
            let b = &polygon.bbox;
            let map = source.output_map_quiet(
                [b.west, b.south, b.east, b.north],
                nx as u32,
                ny as u32,
                &OutputCrs::Wgs84,
            );
            if let Some(error_px) = map.capped_error() {
                tracing::warn!(
                    collection = %self.collection_id,
                    bbox = ?[b.west, b.south, b.east, b.north],
                    nx,
                    ny,
                    error_px,
                    "Area query's projection grid hit its cell cap over the interpolation \
                     budget; its cells may be slightly misregistered"
                );
            }
            (0..ny)
                .flat_map(|iy| {
                    let (map, axes, mask) = (&map, &axes, &mask);
                    (0..nx).map(move |ix| {
                        mask[axes.index(ix, iy)]
                            .then(|| map.position(ix as u32, iy as u32))
                            .flatten()
                    })
                })
                .collect()
        };

        // The run's area is its grid, half a cell past its outer nodes, not
        // the bbox of the nodes (#809).
        footprint::require_polygon(
            &polygon,
            Some(extent),
            cell_px.iter().flatten().map(|&px| source.covers(px)),
            |lon, lat| source.covers(source.position(lon, lat)),
        )?;

        let times: Vec<DateTime<Utc>> = time_indices.iter().map(|(_, t)| *t).collect();
        let mut params_map = HashMap::new();
        let mut ranges = HashMap::new();

        for parameter in &selected {
            let mut values: Vec<Option<f64>> = Vec::with_capacity(time_indices.len() * ny * nx);
            for (ti, _) in &time_indices {
                values.extend(cell_px.iter().map(|px| {
                    px.and_then(|(col_f, row_f)| {
                        sample_grid_bilinear(&data, col_f, row_f, parameter.index, *ti)
                    })
                }));
            }
            params_map.insert(parameter.key.to_string(), description(parameter.param));
            ranges.insert(
                parameter.key.to_string(),
                NdArray {
                    shape: vec![times.len(), ny, nx],
                    axis_names: vec!["t".to_string(), "y".to_string(), "x".to_string()],
                    values,
                    precision: VALUE_PRECISION,
                },
            );
        }

        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::Grid {
                x: axes.x,
                y: axes.y,
                t: Some(times),
                z: None,
                coarsened: axes.coarsened,
            },
            parameters: params_map,
            ranges,
        }))
    }

    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let (lat, lon) = parse_coords(coords)?;
        let data = self.select_readable(reference_time)?;

        let time_indices = find_time_range(&data, datetime);
        if time_indices.is_empty() {
            // A window without a run step has no data (404), as in
            // `query_area`; a datetime list skips such an instant.
            return Err(DataServerError::LocationNotFound(
                "No data available for the requested time range".into(),
            ));
        }

        let times: Vec<DateTime<Utc>> = time_indices.iter().map(|(_, t)| *t).collect();

        let selected = select_parameters(&data, parameters)?;

        // Off the run's grid: no data there (404, #809).
        let source = data.grid.source();
        let position = source.position(lon, lat);
        if !source.covers(position) {
            return Err(footprint::outside("position"));
        }

        let domain = DomainDescription::PointSeries {
            x: lon,
            y: lat,
            t: times,
            z: None,
        };

        let mut params_map = HashMap::new();
        let mut ranges = HashMap::new();

        for parameter in &selected {
            let values: Vec<Option<f64>> = time_indices
                .iter()
                .map(|(ti, _)| {
                    let (col_f, row_f) = position;
                    sample_grid_bilinear(&data, col_f, row_f, parameter.index, *ti)
                })
                .collect();

            params_map.insert(parameter.key.to_string(), description(parameter.param));

            ranges.insert(
                parameter.key.to_string(),
                NdArray {
                    shape: vec![values.len()],
                    axis_names: vec!["t".to_string()],
                    values,
                    precision: VALUE_PRECISION,
                },
            );
        }

        Ok(CoverageResponse::Single(QueryResult {
            domain,
            parameters: params_map,
            ranges,
        }))
    }
}

/// The latest run's wind components for `ds_core::wind::DerivedWind`
/// (#897): an `Arc` clone of the snapshot built with the run set.
impl WindSource for QueryDataEngine {
    fn wind_facts(&self) -> Arc<WindFacts> {
        self.runs
            .load()
            .wind
            .clone()
            .unwrap_or_else(WindFacts::none)
    }
}

impl MapEngine for QueryDataEngine {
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
        let _ = z; // QueryData collections expose no vertical dimension yet (#185)
        let data = self.select_readable(reference_time)?;
        let param_idx = if let Some(param_name) = parameter {
            data.param_index_by_name(param_name)
                .unwrap_or_else(|| self.resolve_map_param_idx(&data))
        } else {
            self.resolve_map_param_idx(&data)
        };

        // `None` only for a run without a timestep: nothing to draw yet.
        let time_idx = find_time_idx(&data, time).ok_or_else(DataServerError::no_data_yet)?;

        let mut values = Vec::with_capacity((width * height) as usize);

        // Each output pixel's WGS84 lon/lat comes from the shared
        // `OutputCrs::project_node` (linear lon/lat, Mercator-Y, or a projected
        // output CRS; #160), and the source grid — itself possibly projected
        // (LCC, stereographic, rotated lat-lon) — is sampled at its grid
        // position (`Crs::forward` + affine) by `sample_grid_bilinear`.
        // A lat/lon source (`Crs::Wgs84`, forward = identity) under lat/lon
        // or Web Mercator output needs no projection at all: sample per
        // pixel. Every other pairing runs a projection per node — the
        // output's inverse, the source's forward (LCC `powf`/`atan2` for
        // MEPS), or both — so it takes the shared sampler's coarse
        // output→source map (`SourceGrid::output_map_quiet`) rather than
        // projecting per output pixel (Critical Rule 5; #268, #807, #1190):
        // a lat/lon grid's is periodic in longitude, so the pole and the
        // EPSG:3035 cut stay registered (#323, #1188), and a projected
        // grid's is bounded by its footprint (#1114).
        let gt = data.grid.geo_transform();
        let per_pixel = matches!(output_crs, OutputCrs::Wgs84 | OutputCrs::WebMercator)
            && matches!(gt.crs, ds_core::geo::Crs::Wgs84);
        if per_pixel {
            // A viewport may reach past ±180° (OGC API Maps unwraps a bbox
            // crossing the antimeridian, #828), and such a pixel shows the
            // meridian a turn away: 185° is 175°W, whichever way the grid
            // names it (`SourceGrid::sample_cells`). A box given `west >
            // east` (170, 10, -170, 20) is unwrapped first, as the shared
            // map unwraps it.
            let [west, south, mut east, north] = bbox;
            if west > east {
                east += 360.0;
            }
            let bbox = [west, south, east, north];
            for row in 0..height {
                ds_core::deadline::check()?;
                let fy = (row as f64 + 0.5) / height as f64;
                for col in 0..width {
                    let fx = (col as f64 + 0.5) / width as f64;
                    let (lon, lat) = output_crs.project_node(bbox, fx, fy);
                    values.push(interpolate(&data, lon, lat, param_idx, time_idx));
                }
            }
        } else {
            let map = data
                .grid
                .source()
                .output_map_quiet(bbox, width, height, output_crs);
            if let Some(error_px) = map.capped_error() {
                tracing::warn!(
                    collection = %self.collection_id,
                    ?bbox,
                    width,
                    height,
                    ?output_crs,
                    grid = ?(data.grid.nx, data.grid.ny),
                    error_px,
                    "Projection grid hit its cell cap over the interpolation budget; \
                     this render may be slightly misregistered"
                );
            }
            for oy in 0..height {
                ds_core::deadline::check()?;
                for ox in 0..width {
                    values.push(map.position(ox, oy).and_then(|(col_f, row_f)| {
                        sample_grid_bilinear(&data, col_f, row_f, param_idx, time_idx)
                    }));
                }
            }
        }

        Ok(RasterTile {
            width,
            height,
            values: values.into(),
        })
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The cache-key authority (#507): the exact timestep
        // `get_raster_tile` will render — same run selection (`select_data`)
        // and nearest-neighbour time selection (`find_time_idx`) as the
        // render path. A missing run falls back to the requested time: the
        // render will error and cache nothing, so the key value is moot.
        let Ok(data) = self.select_data(reference_time) else {
            return time;
        };
        find_time_idx(&data, time).map(|i| data.times[i]).or(time)
    }

    /// A run's own valid times (#337): `RasterInfo::times` is the latest
    /// run's. From the run set snapshot.
    fn run_times(
        &self,
        _parameter: Option<&str>,
        run: DateTime<Utc>,
    ) -> Option<Arc<[DateTime<Utc>]>> {
        self.runs
            .load()
            .runs
            .get(&run)
            .map(|entry| entry.times.clone())
    }

    fn resolve_reference_time(
        &self,
        _time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The run-axis cache-key authority (#521): the exact run
        // `get_raster_tile` will render — the SAME `instances::select_run`
        // rule `select_data` applies (`None` ⇒ latest, `Some` ⇒ exact). A
        // pinned run that's no longer retained echoes back: the render will
        // error and cache nothing.
        let set = self.runs.load();
        ds_core::instances::select_run(&set.runs, reference_time)
            .map(|(rt, _)| Some(*rt))
            .unwrap_or(reference_time)
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    /// The metadata built with the run set (#1485): an `Arc` clone from
    /// the lock-free snapshot, never a build per request.
    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.runs.load().raster_info.clone()
    }
}

// ============================================================================
// Free functions (operate on QueryData snapshots, not &self)
// ============================================================================

/// List `.sqd` files and compressed `.sqd.gz` and `.sqd.bz2` ones in a
/// directory, of the forms of one run only the best: the plain file (`gzip`
/// and `bzip2` keep both until they are done), then gzip; sorted ascending by filename (lexicographic
/// ≈ chronological for the usual `…YYYYMMDDHHMM.sqd` naming, so the last entry is
/// the latest run). Returns empty on a directory read error.
///
/// A temporary name ([`temp_files::is_temporary`]) is never listed: a publisher
/// writes a run as a hidden `.name.sqd` and renames it once complete, and a
/// poll in between would parse a truncated file of up to a GB, logging a
/// spurious ERROR (#1009). The finished file is listed on the next poll.
fn list_sqd_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        // A read failure (e.g. a permissions regression) is indistinguishable
        // from "empty" to callers — log it so a silent stale-data situation has
        // a breadcrumb. Poll then keeps the current data.
        tracing::warn!(dir = %dir.display(), "cannot read .sqd directory; keeping current data");
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let plain = plain_path(p);
            plain
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sqd"))
                && p.file_name()
                    .is_some_and(|name| !temp_files::is_temporary(&name.to_string_lossy()))
        })
        .collect();
    entries.sort();
    // `None`, a plain file, orders before any packing.
    let mut best: HashMap<PathBuf, Option<Packing>> = HashMap::new();
    for path in &entries {
        let packing = Packing::of(path);
        best.entry(plain_path(path).into_owned())
            .and_modify(|b| *b = packing.min(*b))
            .or_insert(packing);
    }
    entries.retain(|p| best[plain_path(p).as_ref()] == Packing::of(p));
    entries
}

/// `path` without the `.gz` or `.bz2` of a compressed run.
fn plain_path(path: &Path) -> Cow<'_, Path> {
    if Packing::of(path).is_some() {
        Cow::Owned(path.with_extension(""))
    } else {
        Cow::Borrowed(path)
    }
}

/// The map parameter index `wms_parameter` names in `data`, else the first.
fn map_param_idx(data: &QueryData, wms_parameter: Option<&str>) -> usize {
    wms_parameter
        .and_then(|name| data.param_index_by_name(name))
        .unwrap_or(0)
}

/// The map metadata of `runs` (#1485): every run a reference time, the
/// latest run's grid, times and parameters, its default the one
/// `wms_parameter` names. Built with the [`RunSet`] it describes; nothing in
/// it depends on the clock.
fn raster_info_of(
    runs: &BTreeMap<DateTime<Utc>, RunEntry>,
    wms_parameter: Option<&str>,
) -> RasterInfo {
    // Every retained run is a selectable reference time (WMS dimension /
    // EDR instance); ascending, latest last.
    let reference_times: Vec<DateTime<Utc>> = runs.keys().copied().collect();
    let data = match runs.values().next_back() {
        Some(e) => &e.data,
        None => {
            // No runs retained (only an empty set: the engine refuses to
            // start without one, and a poll keeps its last set).
            return RasterInfo {
                native_crs: "CRS:84".to_string(),
                spatial_extent: None,
                times: Vec::new(),
                parameter: String::new(),
                unit: String::new(),
                parameters: Vec::new(),
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                reference_times,
                native_grid: None,
            };
        }
    };
    let param_idx = map_param_idx(data, wms_parameter);

    // The default is named as its map layer, the short name (#1215), so
    // the root layer draws `{collection}/{parameter}`'s style (#1161).
    let (param_name, param_unit) = data
        .params
        .get(param_idx)
        .map(|p| (map_name(&p.name).to_string(), units::unit(p.id).to_string()))
        .unwrap_or_default();

    let gt = data.grid.geo_transform();
    let bbox = data.grid.bbox();

    // The value surfaced as OGC `storageCrs`, where it names a stable code.
    let native_crs = data.grid.area.crs.label().to_string();

    // Each unit is its FMI parameter number's (`units`), never one
    // inferred from a name: the style defaults key on it (#1211).
    let parameters: Vec<ds_core::map_engine::ParameterInfo> = data
        .params
        .iter()
        .map(|p| {
            // Extract short name from parentheses, e.g., "2 Metre Temperature (2t)" → "2t"
            let short = map_name(&p.name).to_string();
            ds_core::map_engine::ParameterInfo {
                name: short,
                title: p.name.clone(),
                unit: units::unit(p.id).to_string(),
            }
        })
        .collect();

    RasterInfo {
        native_crs,
        spatial_extent: Some(bbox),
        times: data.times.clone(),
        parameter: param_name,
        unit: param_unit,
        parameters,
        vertical: None,
        grid_size: Some([gt.width, gt.height]),
        layer_subtitle: None,
        reference_times,
        native_grid: data.grid.native_grid().cloned(),
    }
}

/// Build a [`RunSet`] from the directory: load the most recent `max_runs` files
/// as model runs (keyed by origin time), reusing already-parsed entries from
/// `prev` whose file is unchanged (so poll never re-parses a stable run).
/// A file whose size, mtime or inode changed is loaded again: a run is
/// mapped, and a file rewritten in place shows other bytes, or none, under
/// it ([`QueryData::check_length`]). Unloadable files are logged and skipped.
///
/// `files` is the directory listing (ascending; see [`list_sqd_files`]) — the
/// caller lists once and passes it in so poll never reads the directory twice.
///
/// The "most recent" window is taken by **filename sort**, which assumes the
/// standard `…YYYYMMDDHHMM.sqd` naming where lexical order matches origin-time
/// order. This keeps poll cheap — only the window's files are parsed (others are
/// reused from `prev` by path) rather than parsing every file in the directory
/// to read its origin time. A reissued run whose filename sorts out of origin
/// order could thus be windowed wrong; that's an accepted limitation of the
/// naming-convention assumption (the BTreeMap still keys by origin time, and a
/// same-origin collision is logged below).
///
/// Every run serves the level of value `level` ([`QueryData::at_level`]).
/// Also returns why the newest unloadable file did not load.
///
/// A compressed file whose content does not load is kept in `refused` and
/// skipped until it changes.
fn build_runset(
    files: &[PathBuf],
    max_runs: usize,
    prev: &RunSet,
    refused: &mut Refused,
    wms_parameter: Option<&str>,
    level: Option<f64>,
    collection_id: &str,
) -> (RunSet, Option<QueryDataError>) {
    // Keep only the most recent `max_runs` files (the listing is ascending).
    let window = &files[files.len().saturating_sub(max_runs)..];

    let by_path: HashMap<&Path, &RunEntry> =
        prev.runs.values().map(|e| (e.path.as_path(), e)).collect();

    let mut runs: BTreeMap<DateTime<Utc>, RunEntry> = BTreeMap::new();
    let mut newest_error = None;
    refused.retain(|path, _| window.contains(path));
    for path in window {
        let reused = by_path
            .get(path.as_path())
            .filter(|existing| unchanged(existing, path));
        let entry = if let Some(existing) = reused {
            RunEntry {
                data: existing.data.clone(),
                path: path.clone(),
                times: existing.times.clone(),
            }
        } else {
            // Read before the file, so a file changed meanwhile is tried again.
            let version = std::fs::metadata(path).ok().as_ref().map(FileVersion::of);
            if version.is_some() && refused.get(path) == version.as_ref() {
                continue;
            }
            refused.remove(path);
            match QueryData::open(path).and_then(|data| data.at_level(level)) {
                Ok(data) => {
                    let data = Arc::new(data);
                    log_loaded(collection_id, path, &data);
                    RunEntry::new(data, path.clone())
                }
                Err(e) => {
                    tracing::error!("[{collection_id}] Failed to load {}: {e}", path.display());
                    if let Some(version) =
                        version.filter(|_| Packing::of(path).is_some() && e.is_in_the_file())
                    {
                        refused.insert(path.clone(), version);
                    }
                    newest_error = Some(e);
                    continue;
                }
            }
        };
        // Two files decoding to the same origin time (e.g. a reissued run) would
        // collide on the key; the later-sorted file wins. Surface the drop so it
        // isn't silent.
        if let Some(prev) = runs.insert(entry.data.origin_time, entry) {
            tracing::warn!(
                "[{collection_id}] two .sqd files share origin time {}; keeping the later one, dropping {}",
                prev.data.origin_time,
                prev.path.display()
            );
        }
    }
    (RunSet::new(runs, wms_parameter), newest_error)
}

/// Whether `path` still names the file `existing` was mapped from: the same
/// size, mtime and inode. A path that cannot be read now keeps its run,
/// whose mapping a deleted file leaves whole; the next listing drops it.
fn unchanged(existing: &RunEntry, path: &Path) -> bool {
    std::fs::metadata(path).map_or(true, |meta| existing.data.is_version(&meta))
}

/// What a run states about its wind components (#897) and humidity
/// ingredients (#898): each parameter's FMI number, the unit that number
/// fixes (#1211), its map and EDR names, and the frame of its u/v.
///
/// The format has no u/v frame flag (neither the header, a parameter
/// descriptor nor an area class carries one), so the frame is FMI newbase's
/// convention: u and v are relative to the data's own grid. newbase's
/// `NFmiFastQueryInfo::DoWindComponentFix` (smartmet-library-newbase,
/// `newbase/NFmiFastQueryInfo.cpp`) relies on it when it reprojects
/// `kFmiWindUMS`/`kFmiWindVMS` onto another grid: it turns them by the
/// difference of the two areas' `NFmiArea::TrueNorthAzimuth`, which would be
/// wrong for components already along east and north. So the components are
/// grid-relative: on a lat/lon area that is east and north, giving speed and
/// direction; on a rotated lat/lon, stereographic or LCC area the grid's
/// convergence (`GridAxes::of`, `ds_core::geo::Convergence`) turns them to
/// true north for the direction, as `DoWindComponentFix` turns them by the
/// areas' true-north azimuths.
fn wind_facts(data: &QueryData) -> WindFacts {
    WindFacts {
        grid: GridAxes::of(&data.grid.area.crs),
        parameters: data
            .params
            .iter()
            .map(|p| {
                let name = map_name(&p.name);
                ParameterFacts {
                    edr_name: (name != p.name).then(|| p.name.clone()),
                    // Only a wind or humidity number asserts a role (FMI
                    // 4 temperature, 10 dew point, 13 relative humidity,
                    // #898). Any other id says nothing, so the name may
                    // still pair it by the source vocabulary (`10u`/`10v`
                    // from a converter that kept GRIB short names but not
                    // FMI's numbers).
                    fmi_param: (WindRole::from_fmi_param(p.id).is_some()
                        || MoistureRole::from_fmi_param(p.id).is_some())
                    .then_some(p.id),
                    // newbase's convention, see above.
                    frame: VectorFrame::Grid,
                    unit: units::unit(p.id).to_string(),
                    ..ParameterFacts::new(name)
                }
            })
            .collect(),
    }
}

/// A parameter's map name: the short name in parentheses at the end of its
/// descriptor (`"2 Metre Temperature (2t)"` → `"2t"`), else the descriptor.
/// The map APIs list and default by it; EDR advertises the full descriptor
/// and takes the short name as its alias ([`select_parameters`], #1215).
fn map_name(name: &str) -> &str {
    name.rfind('(')
        .and_then(|start| name[start + 1..].strip_suffix(')'))
        .unwrap_or(name)
}

/// A parameter's EDR description: its full descriptor, and the unit its
/// FMI parameter number fixes (`units`, #1211), empty when unsourced.
fn description(param: &ParamInfo) -> ParameterDescription {
    ParameterDescription {
        label: param.name.clone(),
        unit: units::unit(param.id).to_string(),
        observed_property: param.name.clone(),
        standard_name: None,
    }
}

fn log_loaded(collection_id: &str, path: &Path, data: &QueryData) {
    tracing::info!(
        "[{}] Loaded {}: {} params, {}x{} grid, {} levels, serving level {}, {} times",
        collection_id,
        path.file_name().unwrap_or_default().to_string_lossy(),
        data.params.len(),
        data.grid.nx,
        data.grid.ny,
        data.levels.len(),
        data.levels.get(data.level).copied().unwrap_or_default(),
        data.times.len(),
    );
}

/// Bilinear interpolation at (lon, lat) for a given parameter and time.
///
/// Used by the `Wgs84`/`WebMercator` map path. The projected map path
/// instead drives [`sample_grid_bilinear`] through the shared coarse map (`OutputMap::position`) to avoid per-pixel projection
/// (#268, #1190).
fn interpolate(
    data: &QueryData,
    lon: f64,
    lat: f64,
    param_idx: usize,
    time_idx: usize,
) -> Option<f64> {
    // An out-of-domain projected output pixel arrives as NaN; reject before the
    // forward transform (see `sample_grid_bilinear` for why NaN is dangerous).
    if !lon.is_finite() || !lat.is_finite() {
        return None;
    }
    let (col_f, row_f) = data.grid.source().position(lon, lat);
    sample_grid_bilinear(data, col_f, row_f, param_idx, time_idx)
}

/// A parameter an EDR query addresses.
struct Selected<'a> {
    /// Its index in the run.
    index: usize,
    param: &'a ParamInfo,
    /// The name its coverage is keyed by: the name the request used, in its
    /// canonical spelling, or the full descriptor when none was named.
    key: &'a str,
}

/// The parameters an EDR query addresses, shared by every query type so
/// they cannot drift (position, area and radius, trajectory). Absent
/// `parameters` is every parameter, keyed by its full descriptor, which EDR
/// advertises. Otherwise exactly the named ones, in request order: a name
/// is a parameter's full descriptor (`2 Metre Temperature (2t)`) or the
/// short name in its parentheses (`2t`, its map name, [`map_name`]),
/// case-insensitively, a descriptor first (#1215). The coverage is keyed by
/// that name, so WMS GetFeatureInfo, which asks for the map layer's name,
/// finds its value under it, and `DerivedWind` finds the descriptors it
/// asks for. Repeats of one name collapse; the two names of one parameter
/// are two ranges. What fails is the shared rule's (#666): an empty list,
/// or a name that is neither, is a 400 listing the advertised descriptors.
fn select_parameters<'a>(
    data: &'a QueryData,
    parameters: Option<&[String]>,
) -> Result<Vec<Selected<'a>>, DataServerError> {
    let selected: Vec<Selected<'a>> = match parameters {
        None => data
            .params
            .iter()
            .enumerate()
            .map(|(index, param)| Selected {
                index,
                param,
                key: &param.name,
            })
            .collect(),
        Some(requested) => {
            let resolved: Vec<Option<Selected<'a>>> = requested
                .iter()
                .map(|name| select_parameter(data, name))
                .collect();
            let descriptors: Vec<String> = requested
                .iter()
                .zip(&resolved)
                .map(|(name, found)| found.as_ref().map_or(name, |s| &s.param.name).clone())
                .collect();
            // The shared rule decides what fails, with its message: each
            // name found stands as its descriptor, an unknown one as sent.
            let names: Vec<&str> = data.params.iter().map(|p| p.name.as_str()).collect();
            ds_core::edr_engine::select_parameters(Some(&descriptors), &names)?;
            let mut selected: Vec<Selected<'a>> = Vec::with_capacity(resolved.len());
            for found in resolved.into_iter().flatten() {
                if !selected.iter().any(|s| s.key == found.key) {
                    selected.push(found);
                }
            }
            selected
        }
    };
    if selected.is_empty() {
        return Err(DataServerError::InvalidParameter(
            "No parameters available".into(),
        ));
    }
    Ok(selected)
}

/// The parameter `name` selects: the one whose full descriptor it is, else
/// the one whose short name it is, case-insensitively, keyed by that name.
fn select_parameter<'a>(data: &'a QueryData, name: &str) -> Option<Selected<'a>> {
    let by = |name_of: fn(&ParamInfo) -> &str| {
        data.params.iter().enumerate().find_map(|(index, param)| {
            let key = name_of(param);
            key.eq_ignore_ascii_case(name)
                .then_some(Selected { index, param, key })
        })
    };
    by(|p| p.name.as_str()).or_else(|| by(|p| map_name(&p.name)))
}

/// The position the tests check [`interpolate`]'s and the maps' against:
/// the source `Crs::forward` plus the grid's affine, with the half-pixel
/// centre offset, the longitude taken as given.
#[cfg(test)]
fn world_to_grid_px(gt: &ds_core::geo::GeoTransform, lon: f64, lat: f64) -> (f64, f64) {
    let (x, y) = gt.crs.forward(lon, lat);
    (
        (x - gt.origin_x) / gt.pixel_width - 0.5,
        (gt.origin_y - y) / gt.pixel_height - 0.5,
    )
}

/// Bilinearly sample the grid at fractional source pixel `(col_f, row_f)`,
/// falling back to nearest when a bilinear neighbour is nodata: the shared
/// sampler (`ds_core::resample::SourceGrid::sample_cells`) over the memory
/// map instead of a decoded field. It reads the one level the collection
/// serves ([`QueryData::level`], #41), so no query or map can read another.
///
/// `None` (transparent) for non-finite inputs, such as an out-of-domain
/// projected pixel, or points off the grid. A lat/lon grid's columns repeat
/// every turn, so a column a turn away is the same one, on a grid across the
/// antimeridian too (#882), and a global grid's last column interpolates
/// with its first (#1188).
fn sample_grid_bilinear(
    data: &QueryData,
    col_f: f64,
    row_f: f64,
    param_idx: usize,
    time_idx: usize,
) -> Option<f64> {
    let (nx, ny) = (data.grid.nx as usize, data.grid.ny as usize);
    data.grid.source().sample_cells(col_f, row_f, |col, row| {
        // The file's rows run from the south.
        let qd_row = ny - 1 - row;
        data.value(param_idx, qd_row * nx + col, data.level, time_idx)
    })
}

/// Find the time index closest to the requested time.
fn find_time_idx(data: &QueryData, time: Option<DateTime<Utc>>) -> Option<usize> {
    if data.times.is_empty() {
        return None;
    }
    match time {
        None => Some(data.times.len() - 1),
        Some(t) => {
            let mut best_idx = 0;
            let mut best_diff = i64::MAX;
            for (i, dt) in data.times.iter().enumerate() {
                let diff = dt.signed_duration_since(t).num_seconds().abs();
                if diff < best_diff {
                    best_diff = diff;
                    best_idx = i;
                }
            }
            Some(best_idx)
        }
    }
}

/// Find time indices within a datetime range.
fn find_time_range(
    data: &QueryData,
    datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<(usize, DateTime<Utc>)> {
    match datetime {
        None => data
            .times
            .iter()
            .enumerate()
            .map(|(i, t)| (i, *t))
            .collect(),
        Some((start, end)) => data
            .times
            .iter()
            .enumerate()
            .filter(|(_, t)| **t >= start && **t <= end)
            .map(|(i, t)| (i, *t))
            .collect(),
    }
}

/// Parse EDR position query coordinates as `(lat, lon)`: the shared ds-core
/// parser, so a direct engine call gets the same finite and range checks
/// as the HTTP boundary (#534).
fn parse_coords(coords: &str) -> Result<(f64, f64), DataServerError> {
    ds_core::feature::parse_point_coords(coords)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/ecmwf-kenya")
    }

    fn test_file_exists() -> bool {
        test_dir().exists() && !list_sqd_files(&test_dir()).is_empty()
    }

    #[test]
    fn engine_from_directory() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        assert!(engine.has_data());
        let params = engine.get_parameters();
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn engine_spatial_extent() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        // [west, south, east, north] — normalized, so south < north even though
        // this fixture's stored bottom_left lat (4.75) is north of top_right
        // (-5.25). Guards the get_spatial_extent min/max normalization.
        let bbox = engine.get_spatial_extent().unwrap();
        assert!((bbox[0] - 34.0).abs() < 0.01, "west {}", bbox[0]);
        assert!((bbox[1] - (-5.25)).abs() < 0.01, "south {}", bbox[1]);
        assert!((bbox[2] - 41.5).abs() < 0.01, "east {}", bbox[2]);
        assert!((bbox[3] - 4.75).abs() < 0.01, "north {}", bbox[3]);
    }

    /// A direct `query_position` gets the HTTP boundary's coordinate checks
    /// (#534): non-finite and out-of-range points are a 400, never sampled.
    #[test]
    fn position_rejects_non_finite_and_out_of_range_coordinates() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        for bad in [
            "POINT(NaN -1.3)",
            "POINT(36.8 inf)",
            "POINT(200 -1.3)",
            "36.8,-95",
        ] {
            assert!(
                matches!(
                    engine.query_position(bad, None, None, None, None),
                    Err(DataServerError::InvalidParameter(_))
                ),
                "{bad}"
            );
        }
    }

    fn meps_engine() -> QueryDataEngine {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/meps");
        assert!(
            dir.exists() && !list_sqd_files(&dir).is_empty(),
            "meps fixture missing"
        );
        QueryDataEngine::new(&dir, "test", None, 30, 4).unwrap()
    }

    #[test]
    fn engine_spatial_extent_lcc() {
        // The projected (LCC) rectangle's edges, not its stored corners'
        // lon/lat box: the northern edge bows out to 65.1°N and the north-east
        // corner reaches 19.95°E, past the stored corners' 64.96°N / 19.13°E.
        // Reference: the half-cell-padded rectangle's edges inverse-projected
        // with `cs2cs +proj=lcc +lat_1=63.3 +lat_2=63.3 +lat_0=63.3 +lon_0=15
        // +R=6371220 +to +proj=longlat +R=6371220` (PROJ 9.x) — the area's
        // own sphere.
        let bbox = meps_engine().get_spatial_extent().unwrap();
        for (got, want, edge) in [
            (bbox[0], 8.985862, "west"),
            (bbox[1], 59.963104, "south"),
            (bbox[2], 19.951358, "east"),
            (bbox[3], 65.097357, "north"),
        ] {
            assert!((got - want).abs() < 1e-3, "{edge} {got}, PROJ {want}");
        }
    }

    /// #1237: the MEPS run reports its grid in its own Lambert conformal
    /// conic CRS: QueryData's sphere, no EPSG code (QueryData states
    /// none), the corner points' cells; the description's
    /// `meteocore:nativeGrid` member carries its WKT2.
    #[test]
    fn meps_reports_its_native_lambert_grid() {
        let info = meps_engine().raster_info();
        let grid = info.native_grid.as_ref().expect("a native grid");
        assert_eq!(Some(grid.size()), info.grid_size);
        let ds_core::geo::Crs::LambertConformalConic {
            lat1, lon0, radius, ..
        } = *grid.crs()
        else {
            panic!("{:?}", grid.crs());
        };
        assert!((lat1.to_degrees() - 63.3).abs() < 1e-9 && (lon0.to_degrees() - 15.0).abs() < 1e-9);
        assert_eq!(radius, Some(6_371_220.0));
        assert_eq!(grid.epsg(), None);
        // The fixture's 103 × 112 cells of 5 km, from the corner points
        // forward-projected on the sphere: within a metre of nominal.
        assert_eq!(grid.size(), [103, 112]);
        let [dx, dy] = grid.spacing();
        assert!(
            (dx - 5000.0).abs() < 1.0 && (dy - 5000.0).abs() < 1.0,
            "{dx} {dy}"
        );
        assert!(grid.crs_ref().contains(r#"ELLIPSOID["Sphere",6371220,0,"#));
        let spatial = ds_core::ogc_extent::build_extent(
            info.spatial_extent,
            info.grid_size,
            &info.native_crs,
            info.native_grid.as_ref(),
            &info.times,
            None,
        )
        .unwrap()
        .spatial
        .unwrap();
        assert!(spatial.storage_crs_bbox.is_none() && spatial.grid.is_none());
        let member = spatial.native_grid.unwrap();
        assert_eq!(member.crs, grid.crs_ref());
        assert_eq!(member.resolution, [dx, dy]);
    }

    /// The exact per-pixel render of `bbox` — the path lat/lon and Web
    /// Mercator output of a projected source took before #807.
    fn per_pixel_reference(
        engine: &QueryDataEngine,
        bbox: [f64; 4],
        (width, height): (u32, u32),
        crs: &OutputCrs,
    ) -> Vec<Option<f64>> {
        let data = engine.latest_data().unwrap();
        let param = engine.resolve_map_param_idx(&data);
        let time = find_time_idx(&data, None).unwrap();
        let mut values = Vec::with_capacity((width * height) as usize);
        for row in 0..height {
            for col in 0..width {
                let (fx, fy) = (
                    (col as f64 + 0.5) / width as f64,
                    (row as f64 + 0.5) / height as f64,
                );
                let (lon, lat) = crs.project_node(bbox, fx, fy);
                values.push(interpolate(&data, lon, lat, param, time));
            }
        }
        values
    }

    /// A projected (MEPS LCC) source under lat/lon or Web Mercator output
    /// renders through the coarse `ProjectionGrid`, not a source forward
    /// projection per output pixel (#807), and agrees with the exact
    /// per-pixel mapping within the grid's error budget.
    #[test]
    fn meps_grid_render_matches_the_per_pixel_mapping() {
        let engine = meps_engine();
        let bbox = [10.0, 60.5, 19.0, 64.5];
        let size = (256, 256);
        for crs in [OutputCrs::Wgs84, OutputCrs::WebMercator] {
            let tile = engine
                .get_raster_tile(bbox, size.0, size.1, None, &crs, None, None, None)
                .unwrap();
            let reference = per_pixel_reference(&engine, bbox, size, &crs);
            let (mut both, mut presence, mut max_diff) = (0, 0, 0.0_f64);
            for (i, exact) in reference.iter().enumerate() {
                match (tile.values.value_at(i), exact) {
                    (Some(got), Some(want)) => {
                        both += 1;
                        max_diff = max_diff.max((got - want).abs());
                    }
                    (None, None) => {}
                    _ => presence += 1,
                }
            }
            // Coverage differs only along the grid's edge; values within a
            // fraction of a source cell's gradient.
            assert!(both > 50_000, "{crs:?}: {both} pixels with data");
            assert!(
                presence <= 2 * (size.0 + size.1) as usize,
                "{crs:?}: {presence}"
            );
            assert!(max_diff < 0.25, "{crs:?}: max difference {max_diff}");
        }
    }

    /// Timing of a 256² MEPS tile, grid path against the per-pixel
    /// reference: `cargo test --release -p engine-querydata
    /// meps_render_timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn meps_render_timing() {
        let engine = meps_engine();
        let bbox = [10.0, 60.5, 19.0, 64.5];
        for crs in [OutputCrs::Wgs84, OutputCrs::WebMercator] {
            let runs = 50;
            let started = std::time::Instant::now();
            for _ in 0..runs {
                std::hint::black_box(per_pixel_reference(&engine, bbox, (256, 256), &crs));
            }
            let per_pixel = started.elapsed() / runs;
            let started = std::time::Instant::now();
            for _ in 0..runs {
                std::hint::black_box(
                    engine
                        .get_raster_tile(bbox, 256, 256, None, &crs, None, None, None)
                        .unwrap(),
                );
            }
            let grid = started.elapsed() / runs;
            println!("{crs:?}: per-pixel {per_pixel:?}, grid {grid:?}");
        }
    }

    #[test]
    fn meps_rows_run_south_to_north() {
        // The fixture stores its north-west corner first, but its data starts
        // in the south: read that way, the evening's mild Bothnian Sea lies
        // east of the Swedish coast and the colder Västerbotten interior
        // north of it. Read north-first, the two swap.
        let engine = meps_engine();
        let data = engine.latest_data().unwrap();
        let at = |lon, lat| interpolate(&data, lon, lat, 0, 0).unwrap();
        let (sea, inland) = (at(18.8, 61.3), at(18.3, 64.3));
        assert!(sea - inland > 2.0, "Bothnian Sea {sea} vs inland {inland}");
    }

    #[test]
    fn engine_temporal_extent() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let (first, last) = engine.get_temporal_extent().unwrap();
        assert_eq!(
            first.format("%Y-%m-%dT%H:%M").to_string(),
            "2026-04-04T06:00"
        );
        assert!(last > first);
    }

    #[test]
    fn engine_position_query() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();

        let response = engine
            .query_position("POINT(36.8 -1.3)", None, None, None, None)
            .unwrap();
        let result = match response {
            CoverageResponse::Single(qr) => qr,
            CoverageResponse::Collection(_) => panic!("expected Single"),
        };

        assert_eq!(result.parameters.len(), 3);
        assert_eq!(result.ranges.len(), 3);

        let temp = result.ranges.get("2 Metre Temperature (2t)").unwrap();
        let has_values = temp.values.iter().any(|v| v.is_some());
        assert!(has_values, "Temperature should have some values");
    }

    /// A `Trajectory` node `(t, lon, lat)` and one parameter's value there.
    type TrajectorySample = ((DateTime<Utc>, f64, f64), Option<f64>);

    /// The `(node, value)` pairs of one parameter of a `Trajectory` coverage.
    fn trajectory_samples(qr: &QueryResult, param: &str) -> Vec<TrajectorySample> {
        let DomainDescription::Trajectory { nodes, .. } = &qr.domain else {
            panic!("expected a Trajectory domain")
        };
        let range = &qr.ranges[param];
        assert_eq!(range.axis_names, ["composite"]);
        assert_eq!(range.shape, [nodes.len()]);
        nodes
            .iter()
            .copied()
            .zip(range.values.iter().copied())
            .collect()
    }

    /// Every trajectory sample equals a position query at its node and
    /// timestep: the same projection and bilinear interpolation (#926).
    fn assert_matches_position(engine: &QueryDataEngine, qr: &QueryResult, param: &str) {
        for ((t, lon, lat), value) in trajectory_samples(qr, param) {
            let CoverageResponse::Single(position) = engine
                .query_position(
                    &format!("POINT({lon} {lat})"),
                    Some((t, t)),
                    Some(&[param.to_string()]),
                    None,
                    None,
                )
                .unwrap()
            else {
                panic!("expected Single")
            };
            assert_eq!(
                value, position.ranges[param].values[0],
                "{param} at {lon},{lat} {t}"
            );
        }
    }

    #[test]
    fn trajectory_samples_the_run_along_the_path() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        assert!(engine
            .supported_query_types()
            .contains(&"trajectory".to_string()));
        let param = "2 Metre Temperature (2t)";
        let (first, last) = engine.get_temporal_extent().unwrap();

        // A 2-D path at one step: a single coverage densified on the
        // fixture's grid, every sample a real value inside the extent.
        let CoverageResponse::Single(qr) = engine
            .query_trajectory(
                "LINESTRING(35 -2, 37 0, 39 1)",
                Some((first, first)),
                None,
                None,
                None,
            )
            .unwrap()
        else {
            panic!("one step → one coverage")
        };
        assert_eq!(qr.parameters.len(), 3);
        let samples = trajectory_samples(&qr, param);
        assert!(samples.len() > 3, "densified: {}", samples.len());
        assert!(samples.iter().all(|(n, v)| n.0 == first && v.is_some()));
        assert_matches_position(&engine, &qr, param);

        // An M path over the whole run: samples snap to the run's steps.
        let coords = format!(
            "LINESTRING M(35 -2 {}, 39 1 {})",
            first.timestamp(),
            last.timestamp()
        );
        let CoverageResponse::Single(qr) = engine
            .query_trajectory(&coords, None, Some(&[param.to_string()]), None, None)
            .unwrap()
        else {
            panic!("an M path is one coverage")
        };
        let samples = trajectory_samples(&qr, param);
        assert_eq!(samples.first().unwrap().0 .0, first);
        assert_eq!(samples.last().unwrap().0 .0, last);
        assert!(samples.windows(2).all(|w| w[0].0 .0 <= w[1].0 .0));
        assert_matches_position(&engine, &qr, param);

        // Outside the run's time range → 400; outside the grid → 404.
        let late = format!(
            "LINESTRING M(35 -2 {}, 39 1 {})",
            first.timestamp(),
            last.timestamp() + 86_400
        );
        assert!(matches!(
            engine.query_trajectory(&late, None, None, None, None),
            Err(DataServerError::InvalidParameter(_))
        ));
        assert!(matches!(
            engine.query_trajectory("LINESTRING(10 50, 11 51)", None, None, None, None),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    /// The projected (LCC) MEPS crop (9–20°E, 60–65°N): samples along a
    /// path across Sweden at its few-km cell size, projected per sample
    /// like position.
    #[test]
    fn trajectory_on_a_projected_grid_matches_position() {
        let engine = meps_engine();
        let (first, _) = engine.get_temporal_extent().unwrap();
        let param = engine.get_parameters()[0].clone();
        let CoverageResponse::Single(qr) = engine
            .query_trajectory(
                "LINESTRING(12 61, 17 63.5)",
                Some((first, first)),
                Some(std::slice::from_ref(&param)),
                None,
                None,
            )
            .unwrap()
        else {
            panic!("one step → one coverage")
        };
        let samples = trajectory_samples(&qr, &param);
        // ~380 km at a few-km mean cell size: densified well past the two
        // vertices, and inside the domain.
        assert!(samples.len() > 20, "{}", samples.len());
        assert!(samples.iter().any(|(_, v)| v.is_some()));
        assert_matches_position(&engine, &qr, &param);
    }

    /// #1436: an area over the projected (LCC) MEPS crop samples each cell
    /// centre exactly as a position query samples the point while the grid
    /// has at most `MAX_EXACT_AREA_CELLS`, as every area did under the old
    /// 256-cell cap. A larger grid, here a bbox far wider than the crop at
    /// its native cell size, is placed through the map's coarse
    /// output→source map instead: every cell within its 0.2-pixel budget.
    #[test]
    fn projected_area_cells_sample_as_positions_do() {
        let engine = meps_engine();
        let (first, _) = engine.get_temporal_extent().unwrap();
        let param = engine.get_parameters()[0].clone();
        let worst = |coords: &str| {
            let CoverageResponse::Single(q) = engine
                .query_area(
                    coords,
                    Some((first, first)),
                    Some(std::slice::from_ref(&param)),
                    None,
                    None,
                )
                .unwrap()
            else {
                panic!("one grid");
            };
            let DomainDescription::Grid {
                x, y, coarsened, ..
            } = &q.domain
            else {
                panic!("a Grid");
            };
            assert_eq!(*coarsened, None, "{coords}: native");
            let values = &q.ranges[&param].values;
            // About 40 × 40 of the cells over the crop.
            let over_crop = |&(_, &lon): &(usize, &f64)| (10.0..=20.0).contains(&lon);
            let step = (x.iter().enumerate().filter(over_crop).count() / 40).max(1);
            let (mut compared, mut differ, mut worst) = (0, 0, 0.0_f64);
            for (iy, &lat) in y.iter().enumerate().step_by(step) {
                if !(60.0..=65.0).contains(&lat) {
                    continue;
                }
                for (ix, &lon) in x.iter().enumerate().filter(over_crop).step_by(step) {
                    let exact = match engine.query_position(
                        &format!("POINT({lon} {lat})"),
                        Some((first, first)),
                        Some(std::slice::from_ref(&param)),
                        None,
                        None,
                    ) {
                        Ok(CoverageResponse::Single(p)) => p.ranges[&param].values[0],
                        // Off the grid (#809).
                        Err(DataServerError::LocationNotFound(_)) => None,
                        other => panic!("one series: {other:?}"),
                    };
                    match (values[iy * x.len() + ix], exact) {
                        (Some(v), Some(e)) => {
                            worst = worst.max((v - e).abs());
                            compared += 1;
                        }
                        (None, None) => {}
                        // A cell and the point disagree on having data.
                        _ => differ += 1,
                    }
                }
            }
            (x.len() * y.len(), compared, differ, worst)
        };
        let (cells, compared, differ, exact) = worst("10,60,20,65");
        assert!(
            cells <= MAX_EXACT_AREA_CELLS && compared > 100,
            "{cells} {compared}"
        );
        assert_eq!((differ, exact), (0, 0.0), "placed exactly");
        let (cells, compared, differ, coarse) = worst("-20,40,60,80");
        assert!(
            cells > MAX_EXACT_AREA_CELLS && compared > 100,
            "{cells} {compared}"
        );
        // Only a cell at the grid's very edge may fall either side of it.
        assert!(differ * 20 < compared, "{differ} of {compared}");
        assert!(coarse < 0.5, "within the coarse map's budget: {coarse}");
    }

    #[test]
    fn engine_area_query_masks_outside_the_polygon() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let [w, s, e, n] = engine.get_spatial_extent().unwrap();
        // A triangle inside the extent: its bbox's north-east corner cell is
        // outside the shape, its centroid inside.
        let (x0, x1) = (w + 0.3 * (e - w), w + 0.6 * (e - w));
        let (y0, y1) = (s + 0.3 * (n - s), s + 0.6 * (n - s));
        let coords = format!("POLYGON(({x0} {y0}, {x1} {y0}, {x0} {y1}, {x0} {y0}))");
        let (start, _) = engine.get_temporal_extent().unwrap();
        // Pin the parameter: `ranges` is a HashMap, and the precipitation
        // field is legitimately nodata over part of the fixture, so picking
        // an arbitrary range made this test order-dependent (flaked on CI).
        let param = vec!["2 Metre Temperature (2t)".to_string()];
        let resp = engine
            .query_area(&coords, Some((start, start)), Some(&param), None, None)
            .unwrap();
        let CoverageResponse::Single(res) = resp else {
            panic!("expected a single Grid coverage");
        };
        let DomainDescription::Grid { x, y, t, .. } = &res.domain else {
            panic!("expected a Grid domain");
        };
        assert_eq!(
            t.as_deref(),
            Some(&[start][..]),
            "one timestep, on a t axis"
        );
        assert!(x.len() > 2 && y.len() > 2, "grid {}×{}", x.len(), y.len());
        assert!(x.windows(2).all(|p| p[0] < p[1]) && y.windows(2).all(|p| p[0] > p[1]));
        let arr = &res.ranges[&param[0]];
        assert_eq!(arr.shape, vec![1, y.len(), x.len()]);
        assert_eq!(arr.axis_names, vec!["t", "y", "x"]);
        assert_eq!(arr.values.len(), y.len() * x.len());
        // North-east corner (row 0, last col) is outside the triangle.
        assert!(arr.values[x.len() - 1].is_none());
        // South-west corner cell (last row, col 0) is inside and has data.
        assert!(arr.values[(y.len() - 1) * x.len()].is_some());
        let inside = arr.values.iter().filter(|v| v.is_some()).count();
        let total = arr.values.len();
        assert!(
            inside * 3 > total && inside * 3 < total * 2,
            "a right triangle fills about half its bbox: {inside}/{total}"
        );
    }

    /// #1412: an instant, or an interval holding one step, answers that
    /// step on a `t` axis with `[1, ny, nx]` ranges, by area and by radius.
    /// Without `datetime` every step is served (see
    /// `engine_area_query_with_time_axis_and_budget`).
    #[test]
    fn engine_area_query_reports_a_single_step_on_a_t_axis() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let times = engine.latest_data().unwrap().times.clone();
        assert!(times.len() > 1, "{times:?}");
        let (step, next) = (times[0], times[1]);
        let param = vec!["2 Metre Temperature (2t)".to_string()];
        let windows = [
            ("instant", (step, step)),
            ("interval", (step - (next - step), step + (next - step) / 2)),
        ];
        for (what, window) in windows {
            for (query, response) in [
                (
                    "area",
                    engine.query_area(
                        "POLYGON((36 -2, 38 -2, 38 0, 36 0, 36 -2))",
                        Some(window),
                        Some(&param),
                        None,
                        None,
                    ),
                ),
                (
                    "radius",
                    engine.query_radius(
                        "POINT(36.8 -1.3)",
                        80_000.0,
                        Some(window),
                        Some(&param),
                        None,
                        None,
                    ),
                ),
            ] {
                let CoverageResponse::Single(res) = response.unwrap() else {
                    panic!("{what} {query}: expected a single Grid coverage");
                };
                let DomainDescription::Grid { x, y, t, .. } = &res.domain else {
                    panic!("{what} {query}: expected a Grid domain");
                };
                assert_eq!(t.as_deref(), Some(&[step][..]), "{what} {query}");
                let arr = &res.ranges[&param[0]];
                assert_eq!(arr.shape, vec![1, y.len(), x.len()], "{what} {query}");
                assert_eq!(arr.axis_names, vec!["t", "y", "x"], "{what} {query}");
            }
        }
    }

    #[test]
    fn engine_area_query_outside_extent_is_not_found() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let err = engine
            .query_area(
                "POLYGON((100 10, 101 10, 101 11, 100 11, 100 10))",
                None,
                None,
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, DataServerError::LocationNotFound(_)), "{err}");
        // And a datetime window without a run step has no data (404) on
        // every path, so a datetime list skips that instant instead of
        // failing (EDR 1.2 /req/core/datetime-response A).
        let far: DateTime<Utc> = "2000-01-01T00:00:00Z".parse().unwrap();
        for r in [
            engine.query_area("36,-2,38,0", Some((far, far)), None, None, None),
            engine.query_position("POINT(36.8 -1.3)", Some((far, far)), None, None, None),
            engine.query_trajectory(
                "LINESTRING(36 -2, 38 0)",
                Some((far, far)),
                None,
                None,
                None,
            ),
        ] {
            assert!(
                matches!(r, Err(DataServerError::LocationNotFound(_))),
                "{r:?}"
            );
        }
    }

    #[test]
    fn engine_area_query_with_time_axis_and_budget() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let [w, s, e, n] = engine.get_spatial_extent().unwrap();
        let coords = format!(
            "POLYGON(({w} {s}, {e} {s}, {e} {n}, {w} {n}, {w} {s}))",
            w = w + 0.4 * (e - w),
            e = w + 0.5 * (e - w),
            s = s + 0.4 * (n - s),
            n = s + 0.5 * (n - s)
        );
        let params = vec![engine.get_parameters()[0].clone()];
        let resp = engine
            .query_area(&coords, None, Some(&params), None, None)
            .unwrap();
        let CoverageResponse::Single(res) = resp else {
            panic!("expected a single Grid coverage");
        };
        let DomainDescription::Grid { x, y, t, .. } = &res.domain else {
            panic!("expected a Grid domain");
        };
        let t = t.as_ref().expect("all timesteps → t axis");
        let arr = &res.ranges[&params[0]];
        assert_eq!(arr.shape, vec![t.len(), y.len(), x.len()]);
        assert_eq!(arr.axis_names, vec!["t", "y", "x"]);
        // Whole extent × every timestep × every parameter blows the budget.
        let whole = format!("POLYGON(({w} {s}, {e} {s}, {e} {n}, {w} {n}, {w} {s}))");
        let big = engine.query_area(&whole, None, None, None, None);
        match big {
            Err(DataServerError::QueryTooLarge(_)) => {}
            Ok(r) => {
                // Small fixtures may fit; then the response must still be sane.
                let CoverageResponse::Single(r) = r else {
                    panic!()
                };
                assert!(r
                    .ranges
                    .values()
                    .all(|a| a.values.len() == a.shape.iter().product::<usize>()));
            }
            Err(e) => panic!("unexpected error {e}"),
        }
    }

    #[test]
    fn engine_position_query_filtered_params() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();

        let params = vec!["2 Metre Temperature (2t)".to_string()];
        let response = engine
            .query_position("POINT(36.8 -1.3)", None, Some(&params), None, None)
            .unwrap();
        let result = match response {
            CoverageResponse::Single(qr) => qr,
            CoverageResponse::Collection(_) => panic!("expected Single"),
        };

        assert_eq!(result.parameters.len(), 1);
        assert!(result.parameters.contains_key("2 Metre Temperature (2t)"));
    }

    /// #828: a map viewport reaching past ±180°, as OGC API Maps sends a bbox
    /// crossing the antimeridian, samples a lat/lon grid at the meridian
    /// each pixel shows: the Kenya grid a turn east or west renders the
    /// same pixels as in place.
    #[test]
    fn map_viewport_a_turn_away_renders_the_same_lat_lon_grid() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine =
            QueryDataEngine::new(&test_dir(), "test", Some("2 Metre Temperature (2t)"), 30, 4)
                .unwrap();
        let render = |west: f64, east: f64| {
            let tile = engine
                .get_raster_tile(
                    [west, -5.0, east, 5.0],
                    16,
                    16,
                    None,
                    &OutputCrs::Wgs84,
                    None,
                    None,
                    None,
                )
                .unwrap();
            tile.values.iter_values().collect::<Vec<_>>()
        };
        let in_place = render(33.0, 42.0);
        let filled = in_place.iter().filter(|v| v.is_some()).count();
        assert!(
            filled > in_place.len() / 2,
            "{filled} of {}",
            in_place.len()
        );
        for (west, east) in [(393.0, 402.0), (-327.0, -318.0)] {
            let shifted = render(west, east);
            assert_eq!(shifted.len(), in_place.len());
            for (i, (a, b)) in in_place.iter().zip(&shifted).enumerate() {
                match (a, b) {
                    (Some(a), Some(b)) => {
                        assert!((a - b).abs() < 1e-9, "{west}..{east} #{i}: {a} vs {b}")
                    }
                    (None, None) => {}
                    _ => panic!("{west}..{east} #{i}: {a:?} vs {b:?}"),
                }
            }
        }
    }

    #[test]
    fn map_engine_raster_tile() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine =
            QueryDataEngine::new(&test_dir(), "test", Some("2 Metre Temperature (2t)"), 30, 4)
                .unwrap();

        let tile = engine
            .get_raster_tile(
                [33.0, -5.0, 42.0, 5.0],
                16,
                16,
                None,
                &OutputCrs::Wgs84,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(tile.width, 16);
        assert_eq!(tile.height, 16);
        assert_eq!(tile.values.len(), 256);
        let non_none = tile.values.iter_values().filter(|v| v.is_some()).count();
        assert!(non_none > 0, "Tile should have some data values");
    }

    #[test]
    fn map_engine_raster_tile_projected_via_build_2d() {
        // Exercises the OutputCrs::Projected coarse-grid path (#268). TM math is
        // globally valid, so projecting the fixture's own region into EPSG:3067
        // metres and back must still place data and never leak NaN — even though
        // the fixture is nowhere near the TM35FIN zone.
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine =
            QueryDataEngine::new(&test_dir(), "test", Some("2 Metre Temperature (2t)"), 30, 4)
                .unwrap();
        let crs = ds_core::geo::projected_output_crs("EPSG:3067").unwrap();
        let proj = ds_core::geo::projected_envelope(&crs, [33.0, -5.0, 42.0, 5.0]);
        let read = ds_core::geo::wgs84_envelope(&crs, proj).expect("in-domain envelope");
        let tile = engine
            .get_raster_tile(
                read,
                16,
                16,
                None,
                &OutputCrs::Projected { crs, bbox: proj },
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(tile.values.len(), 256);
        assert!(
            tile.values.iter_values().filter(|v| v.is_some()).count() > 0,
            "projected build_2d tile should have data"
        );
        assert!(
            tile.values.iter_values().flatten().all(|v| v.is_finite()),
            "no NaN may leak through the build_2d path"
        );
    }

    #[test]
    fn map_engine_raster_info() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine =
            QueryDataEngine::new(&test_dir(), "test", Some("2 Metre Temperature (2t)"), 30, 4)
                .unwrap();
        let info = engine.raster_info();

        // The default's map name, the layer it draws (#1215).
        assert_eq!(info.parameter, "2t");
        // Lon-first geographic grid -> CRS:84 (not lat-first EPSG:4326).
        assert_eq!(info.native_crs, "CRS:84");
        assert_eq!(info.times.len(), 4);
        assert!(info.spatial_extent.is_some());
    }

    #[test]
    fn list_sqd_files_in_dir() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let files = list_sqd_files(&test_dir());
        assert!(!files.is_empty());
        let latest = files.last().unwrap();
        assert!(latest.to_string_lossy().ends_with(".sqd"));
    }

    const FIXTURE: &str = "202604042019_202604040600_ecmwf_kenya_surface.sqd";

    /// A publisher's in-progress run, `.name.sqd` holding the first bytes of
    /// the file, next to a finished one: only the finished run is listed
    /// (#1009). Temp-suffixed copies are skipped too.
    #[test]
    fn list_sqd_files_skips_in_progress_names() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let bytes = std::fs::read(test_dir().join(FIXTURE)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let finished = dir.path().join(FIXTURE);
        std::fs::write(&finished, &bytes).unwrap();
        let hidden = format!(".2026-10-09T00:00:00Z_{FIXTURE}");
        std::fs::write(dir.path().join(&hidden), &bytes[..bytes.len() / 10]).unwrap();
        std::fs::write(dir.path().join(format!("{FIXTURE}.tmp")), &bytes).unwrap();
        std::fs::write(dir.path().join(format!("{FIXTURE}.part")), &bytes).unwrap();

        assert_eq!(list_sqd_files(dir.path()), [finished]);
    }

    /// A hidden run is never parsed, even when all its bytes are there: the
    /// engine finds nothing to load in a directory holding only `.name.sqd`.
    #[test]
    fn engine_never_loads_a_hidden_run() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let dir = tempfile::tempdir().unwrap();
        std::fs::copy(
            test_dir().join(FIXTURE),
            dir.path().join(format!(".{FIXTURE}")),
        )
        .unwrap();
        let Err(err) = QueryDataEngine::new(dir.path(), "test", None, 30, 4) else {
            panic!("a hidden .sqd must not be loaded as a run");
        };
        assert!(err.to_string().contains("No loadable .sqd files"), "{err}");
    }

    /// A run whose file now reads shorter than its mapping, as a file cut
    /// in place would, is not read: every map and EDR query of it answers
    /// 503 before touching the mapping, while its time axis still
    /// resolves. The length here is read from a second, shorter file: no
    /// test changes a mapped file.
    #[test]
    fn a_run_whose_file_is_now_shorter_is_not_read() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let position = |engine: &QueryDataEngine| {
            engine.query_position("POINT(37 -1)", None, None, None, None)
        };
        assert!(position(&engine).is_ok(), "the whole file reads");

        let short = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(short.path(), b"cut short").unwrap();
        let path = test_dir().join(FIXTURE);
        let data = QueryData::open(&path)
            .unwrap()
            .reading_length_from(std::fs::File::open(short.path()).unwrap());
        let origin = data.origin_time;
        engine.runs.store(Arc::new(RunSet::new(
            BTreeMap::from([(origin, RunEntry::new(Arc::new(data), path))]),
            None,
        )));

        let busy = |answer: Result<(), DataServerError>| {
            matches!(answer, Err(DataServerError::ResourceExhausted))
        };
        assert!(busy(position(&engine).map(drop)));
        assert!(busy(
            engine
                .query_area("36,-2,38,0", None, None, None, None)
                .map(drop)
        ));
        assert!(busy(
            engine
                .query_trajectory("LINESTRING(36 -1, 38 -2)", None, None, None, None)
                .map(drop)
        ));
        assert!(busy(
            engine
                .get_raster_tile(
                    [34.0, -5.0, 41.0, 4.0],
                    64,
                    64,
                    None,
                    &OutputCrs::Wgs84,
                    None,
                    None,
                    None
                )
                .map(drop)
        ));
        assert!(engine.resolve_time(None, None).is_some());
        assert_eq!(engine.instance_reference_times(), [origin]);
    }

    /// The poll reuses a run while its file is the one it mapped, and loads
    /// it again once its path names other bytes: replaced under its name
    /// (a new inode) or rewritten in place (a new mtime). Reusing a mapping
    /// of a file rewritten in place would read the new bytes through the
    /// old header, or past the file's end.
    #[test]
    fn the_poll_reloads_a_run_whose_file_changed() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FIXTURE);
        std::fs::copy(test_dir().join(FIXTURE), &path).unwrap();
        let engine = QueryDataEngine::new(dir.path(), "test", None, 30, 4).unwrap();
        let mapped = |engine: &QueryDataEngine| Arc::as_ptr(&engine.latest_data().unwrap());

        let first = mapped(&engine);
        engine.poll_once();
        assert_eq!(mapped(&engine), first, "an unchanged file keeps its run");

        // Replaced by rename: the mapping stays whole, the path names a new
        // file.
        let staged = dir.path().join(format!(".{FIXTURE}"));
        std::fs::copy(test_dir().join(FIXTURE), &staged).unwrap();
        std::fs::rename(&staged, &path).unwrap();
        engine.poll_once();
        let renamed = mapped(&engine);
        assert_ne!(renamed, first, "a file replaced by rename is loaded again");
        assert!(engine
            .query_position("POINT(37 -1)", None, None, None, None)
            .is_ok());

        // A new mtime, as a rewrite in place leaves; the length is kept so
        // the mapping stays whole in this test.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        engine.poll_once();
        assert_ne!(
            mapped(&engine),
            renamed,
            "a file with a new mtime is loaded again"
        );
        assert_eq!(engine.instance_reference_times().len(), 1);
    }

    /// #1049: on Windows a loaded run's file has a mapped view, and Windows
    /// is expected to refuse deleting such a file, or renaming another over
    /// it, where Unix unlinks the name and keeps the mapping whole. Nobody
    /// has watched it happen, so the runner's answer to each is printed for
    /// the CI log (`--nocapture`), not asserted. Either way the run keeps
    /// reading the values it was loaded with and answers queries; the path
    /// keeps its file when an attempt is refused and changes when it is
    /// not; and once the engine has dropped the run, both succeed.
    /// `std::fs::rename` and `remove_file` retry a refusal with POSIX
    /// semantics, so a refusal here is one any publisher meets.
    #[cfg(windows)]
    #[test]
    fn on_windows_a_mapped_run_keeps_its_values_through_a_rename_over_and_a_delete() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let fixture = test_dir().join(FIXTURE);
        let bytes = std::fs::read(&fixture).unwrap();
        let values = |data: &QueryData| -> Vec<Option<f64>> {
            (0..data.params.len())
                .flat_map(|p| (0..data.times.len()).map(move |t| (p, t)))
                .flat_map(|(p, t)| data.grid_values(p, 0, t))
                .collect()
        };
        let expected = values(&QueryData::open(&fixture).unwrap());

        // One collection per attempt, each mapping its own copy.
        let load = |dir: &Path| {
            std::fs::write(dir.join(FIXTURE), &bytes).unwrap();
            QueryDataEngine::new(dir, "test", None, 30, 4).unwrap()
        };
        let rename_dir = tempfile::tempdir().unwrap();
        let delete_dir = tempfile::tempdir().unwrap();
        let rename_engine = load(rename_dir.path());
        let delete_engine = load(delete_dir.path());
        let renamed = rename_dir.path().join(FIXTURE);
        let deleted = delete_dir.path().join(FIXTURE);

        let staged = rename_dir.path().join(format!(".{FIXTURE}"));
        let next_run = b"the next run".as_slice();
        std::fs::write(&staged, next_run).unwrap();
        let rename = std::fs::rename(&staged, &renamed);
        let delete = std::fs::remove_file(&deleted);
        eprintln!("Rename over a mapped QueryData file: {rename:?}");
        eprintln!("Delete of a mapped QueryData file: {delete:?}");

        if rename.is_ok() {
            assert_eq!(std::fs::read(&renamed).unwrap(), next_run);
            assert!(!staged.exists());
        } else {
            assert_eq!(std::fs::read(&renamed).unwrap(), bytes);
            assert!(staged.exists());
        }
        if delete.is_ok() {
            assert!(!deleted.exists());
        } else {
            assert_eq!(std::fs::read(&deleted).unwrap(), bytes);
        }
        for engine in [&rename_engine, &delete_engine] {
            assert_eq!(values(&engine.latest_data().unwrap()), expected);
            assert!(engine
                .query_position("POINT(37 -1)", None, None, None, None)
                .is_ok());
        }

        // Unmapped, each is a file like any other.
        drop(rename_engine);
        drop(delete_engine);
        if rename.is_err() {
            std::fs::rename(&staged, &renamed).unwrap();
        }
        if delete.is_err() {
            std::fs::remove_file(&deleted).unwrap();
        }
        assert_eq!(std::fs::read(&renamed).unwrap(), next_run);
        assert!(!deleted.exists());
    }

    /// #1007: `data_age` is now minus the newest run's origin time, not the
    /// time since the last poll. A stalled feeder leaves its files in place,
    /// so every poll still finds them: that resets `poll_age` but not
    /// `data_age`.
    #[test]
    fn data_age_is_the_newest_runs_origin_time_not_the_last_poll() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let origin = chrono::DateTime::parse_from_rfc3339("2026-04-04T06:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            engine.get_instances().last().unwrap().reference_time,
            origin
        );

        // `data_age` is now minus the origin time, bracketed by clock reads.
        let assert_data_age = || {
            let before = Utc::now();
            let age = engine.data_age().expect("a loaded run");
            let after = Utc::now();
            assert!(
                before - origin <= age && age <= after - origin,
                "data age {age} is not now minus {origin}"
            );
        };
        assert_data_age();

        // The feeder stalls: a poll finds the same file. It resets the poll
        // age, set an hour back here, and leaves the data age growing.
        *engine.polled_at.lock().unwrap() = Some(Utc::now() - chrono::Duration::hours(1));
        engine.poll_once();
        let poll_age = engine.poll_age().unwrap();
        assert!(
            poll_age < chrono::Duration::minutes(1),
            "poll age {poll_age}"
        );
        assert_data_age();
    }

    /// #1375: the expected interval is the spacing of the newest runs'
    /// origin times, the timeline `data_age` is measured on; a single run
    /// (`max_runs = 1`) has none.
    #[test]
    fn expected_interval_is_the_spacing_of_the_newest_runs() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        assert_eq!(engine.expected_interval(), None, "one run");

        // Four 6-hourly runs, the 12Z one missing: the same file under each
        // origin time.
        let set = engine.runs.load();
        let (&origin, run) = set.runs.iter().next_back().unwrap();
        let runs = [0, 6, 18, 24]
            .map(|hours| {
                let entry = RunEntry::new(run.data.clone(), run.path.clone());
                (origin + chrono::Duration::hours(hours), entry)
            })
            .into_iter()
            .collect();
        engine.runs.store(Arc::new(RunSet::new(runs, None)));
        assert_eq!(engine.expected_interval(), Some(chrono::Duration::hours(6)));
        // Each run's own valid times for a map naming it (#337); a run not
        // retained has none.
        let data = run.data.clone();
        let older = origin + chrono::Duration::hours(6);
        assert_eq!(
            engine.run_times(None, older).as_deref(),
            Some(data.times.as_slice())
        );
        assert_eq!(
            engine.run_times(None, origin + chrono::Duration::hours(12)),
            None
        );
    }

    #[test]
    fn instances_expose_runs_latest_default() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let engine = QueryDataEngine::new(&test_dir(), "test", None, 30, 4).unwrap();
        let instances = engine.get_instances();
        // The fixture dir has at least one .sqd → at least one run/instance.
        assert!(!instances.is_empty());
        // raster_info advertises the same runs as reference times, and so
        // does the run axis read without the valid times (#1006).
        assert_eq!(engine.raster_info().reference_times.len(), instances.len());
        let runs: Vec<_> = instances.iter().map(|r| r.reference_time).collect();
        assert_eq!(engine.instance_reference_times(), runs);
        // The newest run, O(1) from the same set (#1500).
        assert_eq!(engine.latest_reference_time(), runs.last().copied());
        // An un-pinned position query (reference_time = None) serves the latest
        // run; pinning the latest run's reference time returns the same series.
        let latest_rt = instances.last().unwrap().reference_time;
        let default = engine
            .query_position("POINT(36.8 -1.3)", None, None, None, None)
            .unwrap();
        let pinned = engine
            .query_position("POINT(36.8 -1.3)", None, None, None, Some(latest_rt))
            .unwrap();
        let (a, b) = match (default, pinned) {
            (CoverageResponse::Single(a), CoverageResponse::Single(b)) => (a, b),
            _ => panic!("expected Single coverages"),
        };
        assert_eq!(a.ranges.len(), b.ranges.len());
        // A bogus reference time is rejected (→ 404 at the API layer).
        let bogus = chrono::DateTime::parse_from_rfc3339("1990-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(engine
            .query_position("POINT(36.8 -1.3)", None, None, None, Some(bogus))
            .is_err());
        // A trajectory too (an EDR instance trajectory, #924): the latest run
        // pinned answers as the default, an absent run is a 404, never the
        // latest run's samples.
        let path = "LINESTRING(35 -2, 37 0, 39 1)";
        // Each coverage's domain and its ranges by name, in a stable order.
        let samples = |run| -> Vec<String> {
            let coverages = match engine
                .query_trajectory(path, None, None, None, run)
                .unwrap()
            {
                CoverageResponse::Collection(coverages) => coverages,
                CoverageResponse::Single(coverage) => vec![coverage],
            };
            coverages
                .into_iter()
                .map(|c| {
                    let ranges: BTreeMap<String, Vec<Option<f64>>> =
                        c.ranges.into_iter().map(|(k, v)| (k, v.values)).collect();
                    format!("{:?} {ranges:?}", c.domain)
                })
                .collect()
        };
        let default = samples(None);
        assert!(!default.is_empty());
        assert_eq!(default, samples(Some(latest_rt)));
        let err = engine
            .query_trajectory(path, None, None, None, Some(bogus))
            .unwrap_err();
        assert!(
            matches!(err, DataServerError::ReferenceTimeNotFound(_)),
            "{err}"
        );
    }

    /// #1485: `raster_info_shared` is the run set's snapshot, built with
    /// it: one `Arc` until a poll swaps the set, then a new one built from
    /// the new set, as `raster_info` built it per call before.
    #[test]
    fn raster_info_is_the_run_sets_snapshot() {
        assert!(test_file_exists(), "ecmwf-kenya fixture missing");
        let dir = tempfile::tempdir().unwrap();
        std::fs::copy(test_dir().join(FIXTURE), dir.path().join(FIXTURE)).unwrap();
        let engine = QueryDataEngine::new(dir.path(), "qd-snapshot", Some("msl"), 30, 4).unwrap();

        let first = engine.raster_info_shared();
        assert!(Arc::ptr_eq(&first, &engine.raster_info_shared()));
        {
            let set = engine.runs.load();
            let (&origin, run) = set.runs.iter().next_back().unwrap();
            let data = &run.data;
            let gt = data.grid.geo_transform();
            assert_eq!(first.reference_times, [origin]);
            assert_eq!(first.times, data.times);
            assert_eq!(first.parameter, "msl", "the configured default");
            assert_eq!(first.unit, "hPa");
            assert_eq!(first.spatial_extent, Some(data.grid.bbox()));
            assert_eq!(first.grid_size, Some([gt.width, gt.height]));
            assert_eq!(first.native_crs, "CRS:84");
            assert_eq!(first.native_grid.as_ref(), data.grid.native_grid());
            let names: Vec<&str> = first.parameters.iter().map(|p| p.name.as_str()).collect();
            let want: Vec<&str> = data.params.iter().map(|p| map_name(&p.name)).collect();
            assert_eq!(names, want);
        }
        assert_eq!(engine.raster_info().times, first.times, "a clone of it");

        engine.poll_once();
        assert!(
            Arc::ptr_eq(&first, &engine.raster_info_shared()),
            "a poll that finds the same file keeps the set"
        );

        // The same run under a later name: the set is swapped.
        std::fs::copy(
            test_dir().join(FIXTURE),
            dir.path().join(format!("z{FIXTURE}")),
        )
        .unwrap();
        engine.poll_once();
        let next = engine.raster_info_shared();
        assert!(!Arc::ptr_eq(&first, &next));
        assert!(Arc::ptr_eq(&next, &engine.raster_info_shared()));
        assert_eq!(format!("{first:?}"), format!("{next:?}"), "the same run");

        // Four runs: each a reference time of the new snapshot.
        let run = engine
            .runs
            .load()
            .runs
            .values()
            .next_back()
            .unwrap()
            .data
            .clone();
        let runs = [0, 6, 12, 18]
            .map(|hours| {
                let origin = run.origin_time + chrono::Duration::hours(hours);
                (origin, RunEntry::new(run.clone(), PathBuf::new()))
            })
            .into_iter()
            .collect();
        engine.runs.store(Arc::new(RunSet::new(runs, Some("msl"))));
        let four = engine.raster_info_shared();
        assert_eq!(four.reference_times.len(), 4);
        assert_eq!(four.parameter, "msl");
        assert_eq!(next.reference_times.len(), 1, "a snapshot never changes");
    }
}

#[cfg(test)]
mod antimeridian_tests;
#[cfg(test)]
mod empty_tests;
#[cfg(test)]
mod footprint_tests;
#[cfg(test)]
mod global_tests;
#[cfg(test)]
mod gzip_tests;
#[cfg(test)]
mod level_tests;
#[cfg(test)]
mod moisture_tests;
#[cfg(test)]
mod names_tests;
#[cfg(test)]
mod sampler_tests;
#[cfg(test)]
mod units_tests;
#[cfg(test)]
mod wind_tests;
