//! The nowcast derived-collection engine (#522, epic #519).
//!
//! Wraps another collection's `MapEngine` (its "source"): a poll loop on the
//! background runtime watches the source's timesteps, and each new source
//! frame triggers a *generation* — fetch the last few frames on a regular
//! WGS84 grid, estimate a motion field ([`crate::motion`]), and extrapolate
//! the latest frame `horizon`-far into the future ([`crate::advect`]). The
//! stored frames then serve through the normal `MapEngine` raster path, so
//! WMS/Maps/Tiles animation and TIME dimensions work unchanged — with TIME
//! values in the future.
//!
//! Contracts honoured here:
//! - **#507**: `resolve_time` and `get_raster_tile` share the same
//!   generation + timestep selection helpers, so the API-layer cache keys
//!   can't drift from what is actually rendered.
//! - **#521**: every generation is a model run (`reference_time` = the source
//!   frame the extrapolation anchors on); `RasterInfo.reference_times` is
//!   populated so the API layers key their no-TTL caches on the concrete
//!   generation.
//! - **Critical Rule 5**: output→source mapping goes through
//!   `OutputCrs::project_node` / `ProjectionGrid` — the internal grid is a
//!   regular WGS84 grid, so the source-pixel map is affine.
//! - **Critical Rule 6/7**: `poll_loop` runs on the dedicated background
//!   runtime; source fetches (which may do blocking storage I/O internally)
//!   happen only there, never on a request worker.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use arc_swap::ArcSwap;
use chrono::{DateTime, Duration, Utc};
use ds_poll::{FirstTick, Shutdown};

use ds_core::cell_facts::{CellFactSheet, LightningFacts, ScoredCell, Trend, DEFAULT_CELL_WEIGHTS};
use ds_core::config::NowcastConfig;
use ds_core::datetime::parse_iso8601_duration;
use ds_core::edr_engine::{EdrEngine, ItemRadius};
use ds_core::error::DataServerError;
use ds_core::feature::{
    DatetimeInterval, Feature, FeaturePage, FeatureQuery, Geometry, PropertyValue, Sortable,
    SortableType,
};
use ds_core::feature_engine::FeatureEngine;
use ds_core::instances::{build_instances, format_instance_id, RunInfo};
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};
use ds_core::model::{
    CoverageResponse, DomainDescription, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult, ValuePrecision,
};
use ds_core::native_grid::NativeGrid;
use ds_core::resample::ProjectionGrid;
use ds_core::significance::WeightedScorer;

use crate::advect::TrajectoryIntegrator;
use crate::cells2d::{
    advance_tracks_coasting, apply_lightning, CellTrack, CELL_MIN_AREA_KM2, CELL_THRESHOLD_DBZ,
    MAX_TRACKED_CELLS,
};
use crate::impact::ImpactIndex;
use crate::lead_skill::{
    GenerationFrames, LeadSkills, Outcome, SkillFrame, SkillRing, SKILL_THRESHOLDS,
};
use crate::motion::MotionField;
use crate::motion_grid::{
    self, param_spec, GridSpec, PARAM_QUALITY, PARAM_SPECS, PARAM_U, PARAM_V,
};
use crate::motion_pipeline::{estimate_production_motion, working_grid_size, MAX_HISTORY_FRAMES};
use crate::objects::{segment_cells_physical_capped, CellBlob, PixelScale};
use crate::tendency::EFOLD_INTERVALS;
use crate::Grid;

/// Trajectory integration substeps per frame interval.
const SUBSTEPS: usize = 4;
/// Most integration steps one lead may cost per pixel. An explicit `step`
/// over a source interval `n` times shorter costs `n × SUBSTEPS`, so
/// [`motion_history`] leaves out frames too close together for it (#1616).
const MAX_STEPS_PER_LEAD: usize = 64;
/// Generations that must fail in a row before `/health` says so: a single
/// failed source read is retried at the next poll.
const DEGRADED_AFTER_FAILURES: u32 = 3;
/// Hard cap on extrapolated frames per generation.
const MAX_LEADS: usize = 96;
/// Row cap on the per-generation lightning fetch (#549) — a safety valve
/// mirroring engine-postgis's own window cap; an extreme Nordic storm day
/// peaks around 10⁴ strikes per 5-minute window, well under it. Hitting
/// the cap logs possible truncation instead of failing the generation.
const MAX_JOIN_STRIKES: usize = 200_000;

/// Cell properties every nowcast instance can sort on (#605).
/// Served precision of `significance`, and the precision it is RANKED at
/// (#644): the two must be one number or ranks and page order disagree.
const SIGNIFICANCE_DECIMALS: i32 = 4;

const SORTABLES_BASE: &[Sortable] = &[
    Sortable::new("significance", "Significance, 0 to 1", SortableType::Number),
    Sortable::new(
        "significance_rank",
        "Rank by significance, 1 first",
        SortableType::Integer,
    ),
    Sortable::new(
        "max_dbz",
        "Maximum reflectivity (dBZ)",
        SortableType::Number,
    ),
    Sortable::new("area_km2", "Area (km²)", SortableType::Number),
    Sortable::new("track_age", "Frames tracked", SortableType::Integer),
    Sortable::new("speed_ms", "Speed (m/s)", SortableType::Number),
    Sortable::new(
        "bearing_deg",
        "Direction of motion (degrees)",
        SortableType::Number,
    ),
    Sortable::new(
        "intensity_trend_dbz_min",
        "Reflectivity trend (dBZ/min)",
        SortableType::Number,
    ),
    Sortable::new(
        "net_displacement_km",
        "Net displacement (km)",
        SortableType::Number,
    ),
    Sortable::new(
        "path_straightness",
        "Path straightness, 0 to 1",
        SortableType::Number,
    ),
    // #630: served, therefore sortable. A field a client can see but cannot
    // order by is a capability announced and withheld.
    Sortable::new("likely_clutter", "Likely clutter", SortableType::Boolean),
];
/// Extras that exist only with `lightning_source` wired.
///
/// `first_flash` is sortable because it is emitted as fixed-width RFC 3339
/// with a `Z` suffix, which makes the string order chronological. A property
/// serialized with mixed offsets would NOT belong here.
const SORTABLES_LIGHTNING_EXTRAS: &[Sortable] = &[
    Sortable::new("flash_count", "Lightning flashes", SortableType::Integer),
    Sortable::new(
        "flash_rate_per_min",
        "Lightning flash rate (1/min)",
        SortableType::Number,
    ),
    Sortable::new(
        "flash_density_per_km2",
        "Lightning flash density (1/km²)",
        SortableType::Number,
    ),
    Sortable::new(
        "jump_sigma",
        "Lightning jump (standard deviations)",
        SortableType::Number,
    ),
    Sortable::new(
        "first_flash",
        "First lightning flash",
        SortableType::DateTime,
    ),
    Sortable::new("cg_count", "Cloud-to-ground flashes", SortableType::Integer),
    Sortable::new("ic_count", "Intracloud flashes", SortableType::Integer),
    Sortable::new(
        "cg_polarity_known",
        "Cloud-to-ground flashes of known polarity",
        SortableType::Integer,
    ),
    Sortable::new(
        "positive_cg_fraction",
        "Positive share of cloud-to-ground flashes, 0 to 1",
        SortableType::Number,
    ),
];
/// Extras that exist only with `impact_source` wired.
const SORTABLES_IMPACT_EXTRAS: &[Sortable] = &[
    Sortable::new(
        "impact_boundary_eta_minutes",
        "Time to the edge of the next area (min)",
        SortableType::Number,
    ),
    // The same value under its first name (#622).
    Sortable::new(
        "impact_eta_minutes",
        "Time to the edge of the next area (min), older name",
        SortableType::Number,
    ),
];

/// Why [`NowcastEngine::generate`] returned no generation.
enum NoGeneration {
    /// The engine was shut down meanwhile: no failure, nothing to report.
    Shutdown,
    Failed(DataServerError),
}

impl From<DataServerError> for NoGeneration {
    fn from(e: DataServerError) -> Self {
        Self::Failed(e)
    }
}

/// Counts a poll that panics as a failed generation. The panic itself is
/// [`ds_poll::supervise`]'s: it logs it, degrades `/health` and starts the
/// loop again.
struct CountPanic<'a>(&'a NowcastEngine);

impl Drop for CountPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.count_failure();
        }
    }
}

/// Parsed, validated engine configuration.
struct EngineCfg {
    horizon: Duration,
    /// `None` ⇒ use the source cadence.
    step: Option<Duration>,
    history_frames: usize,
    poll_interval: std::time::Duration,
    max_generations: usize,
    max_pixels: usize,
    min_echo: f32,
    growth_decay: bool,
}

/// The regular WGS84 grid every stored frame lives on.
#[derive(Debug, Clone, Copy, PartialEq)]
struct GridGeom {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
    width: u32,
    height: u32,
}

impl GridGeom {
    /// The working grid over a source's extent and native cell counts (the
    /// counts halved until `max_pixels` fits). An extent without a width or
    /// a height, or no cells, is an error: the pixel scale over it would be
    /// zero, and every distance and motion measured with it meaningless.
    fn working(
        extent: [f64; 4],
        grid_size: [u32; 2],
        max_pixels: usize,
    ) -> Result<Self, DataServerError> {
        let [west, south, east, north] = extent;
        if !extent.iter().all(|v| v.is_finite()) || west == east || north <= south {
            return Err(DataServerError::Engine(format!(
                "nowcast source extent {extent:?} covers no area"
            )));
        }
        if west > east {
            return Err(DataServerError::Engine(format!(
                "nowcast source extent {extent:?} crosses the antimeridian, which the nowcast \
                 grid does not support"
            )));
        }
        if grid_size.contains(&0) {
            return Err(DataServerError::Engine(format!(
                "nowcast source reports an empty {}x{} grid",
                grid_size[0], grid_size[1]
            )));
        }
        let [width, height] = working_grid_size(grid_size, max_pixels);
        Ok(Self {
            west,
            south,
            east,
            north,
            width,
            height,
        })
    }

    /// Unclamped fractional source pixel for a WGS84 position — may fall
    /// outside `[0,w)×[0,h)` or be non-finite; callers bounds-check at sample
    /// time (the `ProjectionGrid` contract). Affine — the grid is linear in
    /// lon/lat by construction.
    #[inline]
    fn frac_px_unclamped(&self, lon: f64, lat: f64) -> (f64, f64) {
        (
            (lon - self.west) / (self.east - self.west) * self.width as f64,
            (self.north - lat) / (self.north - self.south) * self.height as f64,
        )
    }

    /// Bounds-checked source pixel for a WGS84 position; `None` outside.
    #[inline]
    fn frac_px(&self, lon: f64, lat: f64) -> Option<(f64, f64)> {
        if !lon.is_finite() || !lat.is_finite() {
            return None;
        }
        let (fx, fy) = self.frac_px_unclamped(lon, lat);
        if fx < 0.0 || fy < 0.0 || fx >= self.width as f64 || fy >= self.height as f64 {
            return None;
        }
        Some((fx, fy))
    }
}

/// One stored frame: either raw bytes with decode parameters (preferred — 1
/// byte/px end to end) or decoded f32 (sources that return boxed `F64`).
/// Cloned only into the fixed-lead skill ring (#648).
#[derive(Clone)]
enum FrameData {
    U8 {
        data: Vec<u8>,
        nodata: u8,
        gain: f64,
        offset: f64,
    },
    F32(Vec<f32>),
}

impl FrameData {
    /// The bytes its buffer holds: 1 per pixel raw, 4 decoded.
    fn bytes(&self) -> u64 {
        match self {
            FrameData::U8 { data, .. } => data.capacity() as u64,
            FrameData::F32(field) => (field.capacity() * std::mem::size_of::<f32>()) as u64,
        }
    }
}

/// The skill ring holds frames in their stored form and decodes them only
/// to score.
impl SkillFrame for FrameData {
    fn to_grid(&self, width: usize, height: usize) -> Grid {
        frame_to_grid(self, width, height)
    }

    fn heap_bytes(&self) -> u64 {
        self.bytes()
    }
}

/// One generation: the analysis frame plus extrapolated leads, anchored on a
/// source frame (`reference_time`).
type TrackReplay = (Vec<CellTrack>, Vec<CellTrack>, DateTime<Utc>, DateTime<Utc>);

struct Generation {
    lightning_epoch: u64,
    reference_time: DateTime<Utc>,
    /// Valid times, ascending: `reference_time`, then the leads. Shared, so
    /// a map naming the generation reads them without a copy (#337).
    times: Arc<[DateTime<Utc>]>,
    frames: Vec<FrameData>,
    geom: GridGeom,
    /// The (blended) motion field this generation advected along — the
    /// EMA history for the NEXT generation (#524).
    field: MotionField,
    /// The source interval the field's vectors are expressed over (pixels
    /// per THIS many seconds) — what turns them into m/s for the EDR
    /// motion product (#661).
    interval_secs: f64,
    /// Tracked cells of this generation's analysis frame (#544/#546).
    cells: Arc<Vec<CellTrack>>,
    coasting: Vec<CellTrack>,
    coast_at: DateTime<Utc>,
}

/// One retained cell snapshot: the tracked cells of a past analysis frame,
/// with the geometry needed to serve them (#548 history — the client
/// animates source frames and asks for the exact cell situation per frame).
#[derive(Clone)]
struct CellSnapshot {
    anchor: DateTime<Utc>,
    /// Fact sheets with their significance scores, built ONCE per generation
    /// rather than per request. Replaces a raw `Vec<CellTrack>` deliberately:
    /// one vector, no parallel arrays to drift, and the served properties,
    /// the ranking and any future narrative all read the same facts.
    cells: Arc<Vec<ScoredCell>>,
}

/// The impact source plus the property names to read from it.
#[derive(Clone)]
struct ImpactCfg {
    source: Arc<dyn FeatureEngine>,
    name_property: String,
    weight_property: Option<String>,
}

/// Auxiliary inputs are replaced as one unit. A generation loads exactly one
/// snapshot, so a reload cannot mix old lightning with new impact/radar data.
#[derive(Clone, Default)]
struct AuxiliarySources {
    lightning: Option<Arc<dyn ds_core::events::EventSource>>,
    impact: Option<ImpactCfg>,
    radar: Option<Arc<dyn ds_core::radar_sites::RadarSiteSource>>,
    lightning_epoch: u64,
}

/// A validated reload update, staged without mutating the live engine. The
/// server applies it only after accepting the complete reload. Dropping it
/// leaves the live dependencies and history untouched.
pub struct DependencyUpdate {
    engine: Arc<NowcastEngine>,
    sources: AuxiliarySources,
}

impl DependencyUpdate {
    /// Commit on the server's serialized reload path. Already-running
    /// generations finish with their original snapshot; the next generation
    /// observes the complete replacement. Retained products remain immutable.
    pub fn apply(mut self) {
        let old = self.engine.auxiliary.load();
        let same_lightning = match (&old.lightning, &self.sources.lightning) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        self.sources.lightning_epoch = old.lightning_epoch + u64::from(!same_lightning);
        self.engine.auxiliary.store(Arc::new(self.sources));
    }
}

/// Times/runs evolve normally; geometry and the default sampled product must
/// not be blended with historical motion/tracks or served under new units.
fn compatible_source(a: &RasterInfo, b: &RasterInfo) -> bool {
    a.native_crs == b.native_crs
        && a.spatial_extent == b.spatial_extent
        && a.grid_size == b.grid_size
        && a.native_grid == b.native_grid
        && a.parameter == b.parameter
        && a.unit == b.unit
        && a.parameters == b.parameters
        && a.vertical == b.vertical
}

/// Cell-history retention: 48 snapshots = 4 h at the 5-min cadence. Cells
/// are a few hundred tracks × ~100 B per snapshot — retention is ~free.
const CELL_HISTORY_SNAPSHOTS: usize = 48;

/// Atomically swapped engine state.
struct NowcastState {
    source_info: RasterInfo,
    source_contract_changed: bool,
    /// Retained generations keyed by reference time (the instances contract).
    generations: BTreeMap<DateTime<Utc>, Arc<Generation>>,
    /// Pre-built snapshot for the O(1) `raster_info()` contract, shared by
    /// `raster_info_shared`.
    info: Arc<RasterInfo>,
    /// Tracked-cell snapshots, oldest → newest (#544/#548). The last entry
    /// is the latest analysis frame's cells; earlier entries serve
    /// `?datetime=` history for animating clients.
    cell_history: Vec<CellSnapshot>,
}

pub struct NowcastEngine {
    collection_id: String,
    source_id: String,
    source: Arc<dyn MapEngine>,
    reload_config: NowcastConfig,
    cfg: EngineCfg,
    state: ArcSwap<NowcastState>,
    /// Edge-triggered stop signal for `poll_loop` (shared lifecycle, #481).
    shutdown: Shutdown,
    // Metrics (read by the server's /metrics handler).
    generations_total: AtomicU64,
    generation_failures_total: AtomicU64,
    /// Generations failed since the last good one
    /// ([`Self::degraded_reason`]).
    failures_in_a_row: AtomicU32,
    /// One-shot latch for the warning that source frames too close together
    /// for the configured `step` were left out of the motion estimate.
    short_interval_warned: AtomicBool,
    last_generation_ms: AtomicU64,
    /// Seconds between the source anchor frame and the wall clock at the end
    /// of the last generation (how far the nowcast lags reality).
    source_lag_secs: AtomicU64,
    /// Bytes of the frames the retained generations and the skill ring
    /// hold, set whenever the state swaps in a generation
    /// ([`Self::frame_bytes`]).
    frame_bytes: AtomicU64,
    /// One-shot latch for the lead-cap warning (source-cadence default step
    /// only; an explicit step is validated at construction).
    lead_cap_warned: std::sync::atomic::AtomicBool,
    /// Most cells one frame contributes to tracking: [`MAX_TRACKED_CELLS`],
    /// lowered only by [`Self::with_max_tracked_cells`].
    max_tracked_cells: usize,
    /// One-shot latch for the warning that a frame held more cells than
    /// `max_tracked_cells`; later frames log it at debug level.
    cell_cap_warned: AtomicBool,
    /// Latest realized lead-1 skill (#542): CSI ×1000 of the previous
    /// generation's prediction for the newest analysis, and the persistence
    /// baseline. `u64::MAX` = not yet measured.
    lead_csi_permille: AtomicU64,
    lead_persistence_csi_permille: AtomicU64,
    /// Forecasts held until their valid time to score skill at fixed leads
    /// (#648). Locked only by the poll loop; `/metrics` reads
    /// [`Self::lead_skill`] instead.
    skill_ring: std::sync::Mutex<SkillRing<FrameData, GridGeom>>,
    /// The ring's counts and latest scores, published after every
    /// generation for an O(1) read.
    lead_skill: ArcSwap<LeadSkills>,
    /// Monotonic id source for cell tracks (#544).
    next_track_id: AtomicU64,
    /// Cumulative tracker bookkeeping (#643): births, deaths, pass-2
    /// matches, velocity clamps. Scraped by /metrics with the same
    /// reload-rebaseline delta scheme as `generations_total`.
    track_births_total: AtomicU64,
    track_deaths_total: AtomicU64,
    track_pass1_matches_total: AtomicU64,
    track_pass2_matches_total: AtomicU64,
    track_velocity_clamps_total: AtomicU64,
    /// Whether the "radar source advertised no sites" warning has fired
    /// since the source last had sites. Logged on the transition, not every
    /// 30 s generation while a volume engine bootstraps (#642 review).
    radar_empty_warned: AtomicBool,
    auxiliary: ArcSwap<AuxiliarySources>,
    // Configuration capabilities stay fixed for this engine's lifetime.
    lightning_configured: bool,
    impact_configured: bool,
    radar_configured: bool,
    /// Sortable properties for THIS instance, resolved once whenever a
    /// source is wired. Stored rather than recomputed so the per-request
    /// accessor is a borrow — same effect as the four-constant version it
    /// replaces, with one source of truth instead of four to keep in step.
    sortables: Vec<Sortable>,
    filterables: ds_core::feature::FilterableProperties,
    /// Significance ranking for tracked cells: the default weight table with
    /// any per-collection overrides applied. Validated at construction, so a
    /// typo in a weight name fails the collection at load rather than
    /// silently ranking by defaults nobody chose.
    scorer: WeightedScorer,
}

impl NowcastEngine {
    /// Build the engine around an already-constructed source engine. The
    /// server wires this in a second pass after all base engines exist.
    pub fn new(
        collection_id: &str,
        source_id: &str,
        source: Arc<dyn MapEngine>,
        config: &NowcastConfig,
    ) -> Result<Self, DataServerError> {
        let horizon = parse_iso8601_duration(&config.horizon)?;
        if horizon <= Duration::zero() {
            return Err(DataServerError::Config(
                "nowcast horizon must be positive".into(),
            ));
        }
        let step = match &config.step {
            Some(s) => {
                let d = parse_iso8601_duration(s)?;
                if d <= Duration::zero() {
                    return Err(DataServerError::Config(
                        "nowcast step must be positive".into(),
                    ));
                }
                // Fail fast on a horizon/step pair the per-generation lead
                // cap would silently truncate (root rule: no silent caps).
                // With `step = None` the cadence is unknown until data
                // arrives; that case warns at generation time instead.
                let step_secs = d.num_seconds().max(1);
                let leads = (horizon.num_seconds() + step_secs - 1) / step_secs;
                if leads > MAX_LEADS as i64 {
                    return Err(DataServerError::Config(format!(
                        "nowcast horizon/step = {leads} lead frames exceeds the cap of \
                         {MAX_LEADS}; increase step or shorten horizon"
                    )));
                }
                Some(d)
            }
            None => None,
        };
        if config.history_frames < 2 {
            return Err(DataServerError::Config(
                "nowcast history_frames must be at least 2 (motion needs a frame pair)".into(),
            ));
        }
        // Each history frame is one sequential blocking source fetch per
        // generation (Critical Rule 9: never loop unbounded blocking I/O on
        // one thread) — and motion averaging saturates after a few pairs
        // anyway. Fail fast rather than silently clamp.
        if config.history_frames > MAX_HISTORY_FRAMES {
            return Err(DataServerError::Config(format!(
                "nowcast history_frames = {} exceeds the cap of {MAX_HISTORY_FRAMES} \
                 (each frame is one blocking source fetch per generation)",
                config.history_frames
            )));
        }

        let scorer = WeightedScorer::new(DEFAULT_CELL_WEIGHTS)
            .with_overrides(&config.significance)
            .map_err(|e| {
                DataServerError::Config(format!("[nowcast.significance] for {collection_id}: {e}"))
            })?;
        // Bonuses are relative to the graded mean (#645), and the three graded
        // terms every cell emits are severity, max_dbz and area. Zeroing all
        // three would score every cell 0 with no reasons and rank by id —
        // silently. Refuse it at load instead.
        if ["severity", "max_dbz", "area"]
            .iter()
            .all(|t| scorer.weight(t).unwrap_or(0.0) == 0.0)
        {
            return Err(DataServerError::Config(format!(
                "[nowcast.significance] for {collection_id}: severity, max_dbz and area cannot \
                 all be 0 — nothing graded would be left for the bonus terms to scale"
            )));
        }

        let source_info = source.raster_info();
        Ok(Self {
            collection_id: collection_id.to_string(),
            source_id: source_id.to_string(),
            source,
            reload_config: config.clone(),
            cfg: EngineCfg {
                horizon,
                step,
                history_frames: config.history_frames,
                poll_interval: std::time::Duration::from_secs(config.poll_interval_secs.max(5)),
                max_generations: config.max_generations.max(1),
                max_pixels: config.max_pixels.clamp(65_536, 16_000_000),
                min_echo: config.min_echo as f32,
                growth_decay: config.growth_decay,
            },
            state: ArcSwap::from_pointee(NowcastState {
                source_info: source_info.clone(),
                source_contract_changed: false,
                generations: BTreeMap::new(),
                info: Arc::new(empty_info(&source_info)),
                cell_history: Vec::new(),
            }),
            shutdown: Shutdown::new(),
            generations_total: AtomicU64::new(0),
            generation_failures_total: AtomicU64::new(0),
            failures_in_a_row: AtomicU32::new(0),
            short_interval_warned: AtomicBool::new(false),
            last_generation_ms: AtomicU64::new(0),
            source_lag_secs: AtomicU64::new(0),
            frame_bytes: AtomicU64::new(0),
            lead_cap_warned: std::sync::atomic::AtomicBool::new(false),
            max_tracked_cells: MAX_TRACKED_CELLS,
            cell_cap_warned: AtomicBool::new(false),
            lead_csi_permille: AtomicU64::new(u64::MAX),
            lead_persistence_csi_permille: AtomicU64::new(u64::MAX),
            skill_ring: std::sync::Mutex::new(SkillRing::new()),
            lead_skill: ArcSwap::from_pointee(SkillRing::<FrameData, GridGeom>::new().stats()),
            next_track_id: AtomicU64::new(Utc::now().timestamp_millis().max(0) as u64 * 1_000_000),
            track_births_total: AtomicU64::new(0),
            track_deaths_total: AtomicU64::new(0),
            track_pass1_matches_total: AtomicU64::new(0),
            track_pass2_matches_total: AtomicU64::new(0),
            track_velocity_clamps_total: AtomicU64::new(0),
            radar_empty_warned: AtomicBool::new(false),
            auxiliary: ArcSwap::from_pointee(AuxiliarySources::default()),
            lightning_configured: false,
            impact_configured: false,
            radar_configured: false,
            sortables: SORTABLES_BASE.to_vec(),
            filterables: cell_filterables(false, false, false),
            scorer,
        })
    }

    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    /// True once at least one generation has been produced (health gate).
    pub fn has_data(&self) -> bool {
        !self.state.load().generations.is_empty()
    }

    /// Age of the latest generation's anchor frame (health `data_age_secs`).
    pub fn catalog_age(&self) -> Option<chrono::Duration> {
        self.newest_time().map(|latest| Utc::now() - latest)
    }

    /// The latest generation's anchor frame, which [`Self::catalog_age`]
    /// is measured from; the server times its arrival for the
    /// `collection_expected_delay_seconds` gauge (#1389).
    pub fn newest_time(&self) -> Option<DateTime<Utc>> {
        self.state.load().generations.keys().next_back().copied()
    }

    /// The spacing of the newest generations' anchor frames, the timeline
    /// [`Self::catalog_age`] is measured on, for the
    /// `collection_expected_interval_seconds` gauge (#1375):
    /// [`ds_core::health::expected_interval`]. `None` below two.
    pub fn expected_interval(&self) -> Option<chrono::Duration> {
        let state = self.state.load();
        ds_core::health::expected_interval(state.generations.keys().rev().copied())
    }

    /// (generations_total, failures_total, last_generation_ms, source_lag_secs,
    /// retained_generations, frames_in_latest) — one snapshot for /metrics.
    pub fn metrics(&self) -> (u64, u64, u64, u64, usize, usize) {
        let state = self.state.load();
        let frames = state
            .generations
            .iter()
            .next_back()
            .map(|(_, g)| g.frames.len())
            .unwrap_or(0);
        (
            self.generations_total.load(Ordering::Relaxed),
            self.generation_failures_total.load(Ordering::Relaxed),
            self.last_generation_ms.load(Ordering::Relaxed),
            self.source_lag_secs.load(Ordering::Relaxed),
            state.generations.len(),
            frames,
        )
    }

    /// Bytes of the frames the engine holds (#1307): each retained
    /// generation's analysis frame and leads, plus the skill ring's
    /// forecasts in flight (#648, at most two frames per scored lead), 1
    /// byte per pixel from a raw `U8` source, 4 on the f32 fallback. Exact,
    /// from the buffers' capacities, set when a generation is swapped in.
    pub fn frame_bytes(&self) -> u64 {
        self.frame_bytes.load(Ordering::Relaxed)
    }

    /// Cumulative tracker counters (#643): `(births, deaths, pass1_matches,
    /// pass2_matches, velocity_clamps)` since this engine was built. Both
    /// passes are exported so the pass-2 SHARE of matches is derivable.
    pub fn track_metrics(&self) -> (u64, u64, u64, u64, u64) {
        (
            self.track_births_total.load(Ordering::Relaxed),
            self.track_deaths_total.load(Ordering::Relaxed),
            self.track_pass1_matches_total.load(Ordering::Relaxed),
            self.track_pass2_matches_total.load(Ordering::Relaxed),
            self.track_velocity_clamps_total.load(Ordering::Relaxed),
        )
    }

    /// Latest realized lead-1 skill (#542): `(nowcast_csi, persistence_csi)`
    /// as CSI ×1000, `None` before the second generation has been scored.
    pub fn skill_permille(&self) -> Option<(u64, u64)> {
        let f = self.lead_csi_permille.load(Ordering::Relaxed);
        let p = self.lead_persistence_csi_permille.load(Ordering::Relaxed);
        (f != u64::MAX && p != u64::MAX).then_some((f, p))
    }

    /// Skill at the fixed leads (#648): per lead, the scored and skipped
    /// pair counts since this engine was built and the latest scored pair
    /// per threshold. A snapshot published by the poll loop — O(1).
    pub fn lead_skill(&self) -> Arc<LeadSkills> {
        self.lead_skill.load_full()
    }

    /// Why `/health` lists the collection `degraded` although it may serve
    /// earlier generations: the last [`DEGRADED_AFTER_FAILURES`] or more all
    /// failed. The endpoint is public, so the error itself stays in the log.
    pub fn degraded_reason(&self) -> Option<String> {
        let failures = self.failures_in_a_row.load(Ordering::Relaxed);
        (failures >= DEGRADED_AFTER_FAILURES).then(|| {
            format!(
                "the last {failures} nowcast generations failed; serving earlier ones, if any \
                 (the server log has the reason)"
            )
        })
    }

    fn count_failure(&self) {
        self.generation_failures_total
            .fetch_add(1, Ordering::Relaxed);
        self.failures_in_a_row.fetch_add(1, Ordering::Relaxed);
    }

    /// `Err` once the engine is shut down. [`Self::generate`] asks between
    /// its expensive stages, so that a replaced engine frees its poll worker
    /// within one of them.
    fn check_running(&self) -> Result<(), NoGeneration> {
        if self.shutdown.is_shutdown() {
            return Err(NoGeneration::Shutdown);
        }
        Ok(())
    }

    /// Signal the poll loop to exit (server reload/shutdown).
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    /// Track at most `max` cells per frame instead of [`MAX_TRACKED_CELLS`],
    /// so a test can cross the cap with a few cells; not part of the
    /// engine's API.
    #[doc(hidden)]
    pub fn with_max_tracked_cells(mut self, max: usize) -> Self {
        self.max_tracked_cells = max;
        self
    }

    /// Segment one frame's tracked cells, at most `max_tracked_cells` of
    /// them: the cap that bounds association's cost per generation. The
    /// generation and the startup replay both segment here.
    fn segment_tracked_cells(&self, grid: &Grid, scale: PixelScale) -> (Vec<CellBlob>, Vec<u32>) {
        let (cells, labels, dropped) = segment_cells_physical_capped(
            grid,
            CELL_THRESHOLD_DBZ,
            CELL_MIN_AREA_KM2,
            scale,
            self.max_tracked_cells,
        );
        if dropped > 0 {
            let kept = cells.len();
            if self.cell_cap_warned.swap(true, Ordering::Relaxed) {
                tracing::debug!(collection = %self.collection_id, kept, dropped,
                    "frame holds more cells than the tracking cap");
            } else {
                tracing::warn!(collection = %self.collection_id, kept, dropped,
                    "frame holds more cells than the tracking cap of {}: tracking the \
                     largest by exceedance volume, dropping the rest; logged once, \
                     later frames at debug level", self.max_tracked_cells);
            }
        }
        (cells, labels)
    }

    /// Attach a point-event source whose strikes are joined onto tracked
    /// cells each generation (#549). Called by the server's second-pass
    /// wiring before the engine is shared; the Feature layer only emits
    /// the flash properties when a source is attached.
    pub fn with_lightning_source(mut self, source: Arc<dyn ds_core::events::EventSource>) -> Self {
        let mut sources = self.auxiliary.load().as_ref().clone();
        sources.lightning = Some(source);
        self.auxiliary.store(Arc::new(sources));
        self.recompute_sortables();
        self
    }

    /// Attach the polygon source naming affected areas (second pass, like
    /// `with_lightning_source` — the impact collection's own engine must
    /// exist first).
    pub fn with_impact_source(
        mut self,
        source: Arc<dyn FeatureEngine>,
        name_property: &str,
        weight_property: Option<&str>,
    ) -> Self {
        let mut sources = self.auxiliary.load().as_ref().clone();
        sources.impact = Some(ImpactCfg {
            source,
            name_property: name_property.to_string(),
            weight_property: weight_property.map(str::to_string),
        });
        self.auxiliary.store(Arc::new(sources));
        self.recompute_sortables();
        self
    }

    /// Attach the radar-site source for per-cell beam geometry (#642),
    /// second pass like the other two.
    pub fn with_radar_source(
        mut self,
        source: Arc<dyn ds_core::radar_sites::RadarSiteSource>,
    ) -> Self {
        let mut sources = self.auxiliary.load().as_ref().clone();
        sources.radar = Some(source);
        self.auxiliary.store(Arc::new(sources));
        self.recompute_sortables();
        self
    }

    /// Rebuild the sortable set from whichever sources are wired.
    ///
    /// A property absent from every feature sorts to a no-op: `sort_features`
    /// finds the key missing on every cell and falls through to the id
    /// tie-break, so the request answers 200 in id order — the
    /// silently-ignored-parameter failure this surface exists to remove.
    /// Advertise only what this instance can actually order by.
    fn recompute_sortables(&mut self) {
        let sources = self.auxiliary.load();
        self.lightning_configured = sources.lightning.is_some();
        self.impact_configured = sources.impact.is_some();
        self.radar_configured = sources.radar.is_some();
        let mut v = SORTABLES_BASE.to_vec();
        if sources.lightning.is_some() {
            v.extend(SORTABLES_LIGHTNING_EXTRAS);
        }
        if sources.impact.is_some() {
            v.extend(SORTABLES_IMPACT_EXTRAS);
        }
        if sources.radar.is_some() {
            v.extend(crate::radar::SORTABLES_RADAR_EXTRAS);
        }
        self.sortables = v;
        self.filterables = cell_filterables(
            sources.lightning.is_some(),
            sources.impact.is_some(),
            sources.radar.is_some(),
        );
    }

    /// Stage a compatible auxiliary rebind from a fully validated candidate.
    /// A different raster engine is deliberately incompatible even if its
    /// metadata matches: equal geometry does not establish source provenance.
    /// The server also requires the full collection config to be unchanged.
    pub fn prepare_dependency_update(
        self: &Arc<Self>,
        candidate: &Self,
    ) -> Option<DependencyUpdate> {
        let incoming = candidate.auxiliary.load();
        let current = self.auxiliary.load();
        let state = self.state.load();
        let same_impact_contract = match (&current.impact, &incoming.impact) {
            (Some(a), Some(b)) => {
                a.name_property == b.name_property && a.weight_property == b.weight_property
            }
            (None, None) => true,
            _ => false,
        };
        if self.collection_id != candidate.collection_id
            || self.source_id != candidate.source_id
            || self.reload_config != candidate.reload_config
            || !Arc::ptr_eq(&self.source, &candidate.source)
            || self.lightning_configured != candidate.lightning_configured
            || self.radar_configured != candidate.radar_configured
            || !same_impact_contract
            || state.source_contract_changed
            || !compatible_source(&state.source_info, &candidate.source.raster_info())
        {
            return None;
        }
        Some(DependencyUpdate {
            engine: self.clone(),
            sources: incoming.as_ref().clone(),
        })
    }

    /// Poll the source for a new frame; spawn on the BACKGROUND runtime only.
    /// The first tick fires immediately so the first generation isn't delayed
    /// by one poll interval.
    pub async fn poll_loop(&self) {
        let mut ticker = self
            .shutdown
            .ticker(self.cfg.poll_interval, FirstTick::Immediate);
        while ticker.tick().await {
            self.poll_once();
        }
        tracing::info!("[{}] nowcast poll loop shutting down", self.collection_id);
    }

    /// One poll cycle: regenerate iff the source's latest frame moved.
    /// Public so tests (and pre-warm paths) can drive generations without the
    /// loop.
    pub fn poll_once(&self) {
        let _count_panic = CountPanic(self);
        let sources = self.auxiliary.load_full();
        let source_info = self.source.raster_info();
        let Some(&anchor) = source_info.times.last() else {
            return; // source has no data yet
        };
        {
            let state = self.state.load();
            if state.generations.contains_key(&anchor) {
                // The source may have dropped a frame that failed.
                self.failures_in_a_row.store(0, Ordering::Relaxed);
                return; // already generated for this source frame
            }
        }
        let started = std::time::Instant::now();
        match self.generate(&source_info, anchor, &sources) {
            Ok(generation) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let old = self.state.load();
                // V2.1 (#542): score the PREVIOUS generation's prediction for
                // this anchor against the fresh analysis, next to persistence
                // — continuous skill telemetry, so a quality regression shows
                // in ops instead of only at review time.
                if let Some((_, prev)) = old.generations.iter().next_back() {
                    self.score_previous_generation(prev, &generation, anchor);
                }
                // #648: the deeper leads, from forecasts held past their
                // generation's retention.
                let ring_bytes = self.score_leads(&generation);
                let mut generations = old.generations.clone();
                generations.insert(anchor, Arc::new(generation));
                while generations.len() > self.cfg.max_generations {
                    let oldest = *generations.keys().next().unwrap();
                    generations.remove(&oldest);
                }
                let info = Arc::new(build_info(&source_info, &generations));
                let frame_bytes: u64 = generations
                    .values()
                    .flat_map(|g| &g.frames)
                    .map(FrameData::bytes)
                    .sum::<u64>()
                    + ring_bytes;
                let generation_ref = generations.get(&anchor).expect("just inserted");
                // Impact areas: ONE bounded fetch per generation covering the
                // whole working grid, never one per cell (the `EventSource`
                // contract — an impact source may be a sync bridge over a
                // database, and we are on the poll runtime where that is
                // legal). A source error degrades to "no impact context this
                // generation", never a failed generation.
                let impact_index = sources.impact.as_ref().and_then(|cfg| {
                    let g = generation_ref.geom;
                    match ImpactIndex::build(
                        cfg.source.as_ref(),
                        [g.west, g.south, g.east, g.north],
                        &cfg.name_property,
                        cfg.weight_property.as_deref(),
                    ) {
                        Ok(index) => {
                            if index.is_empty() {
                                tracing::warn!(
                                    collection = %self.collection_id,
                                    name_property = %cfg.name_property,
                                    "impact source returned no usable named areas over the \
                                     nowcast grid; check impact_name_property"
                                );
                            }
                            Some(index)
                        }
                        Err(e) => {
                            tracing::warn!(
                                collection = %self.collection_id,
                                "impact join skipped this generation: {e}"
                            );
                            None
                        }
                    }
                });
                // Radar sites (#642): a snapshot read, never I/O. An empty
                // list (source not yet populated) serves the group as null.
                let radar_sites = sources.radar.as_ref().map(|r| r.radar_sites());
                if let Some(sites) = &radar_sites {
                    if sites.is_empty() {
                        if !self.radar_empty_warned.swap(true, Ordering::Relaxed) {
                            tracing::warn!(
                                collection = %self.collection_id,
                                "radar source advertised no sites; beam geometry skipped until it does"
                            );
                        }
                    } else if self.radar_empty_warned.swap(false, Ordering::Relaxed) {
                        tracing::info!(
                            collection = %self.collection_id,
                            sites = sites.len(),
                            "radar source now advertises sites; beam geometry resumed"
                        );
                    }
                }
                let mut cell_history = old.cell_history.clone();
                cell_history.push(CellSnapshot {
                    anchor,
                    cells: Arc::new(score_cells(
                        &generation_ref.cells,
                        generation_ref.geom,
                        anchor,
                        &self.scorer,
                        impact_index.as_ref(),
                        radar_sites.as_deref(),
                    )),
                });
                if cell_history.len() > CELL_HISTORY_SNAPSHOTS {
                    let excess = cell_history.len() - CELL_HISTORY_SNAPSHOTS;
                    cell_history.drain(..excess);
                }
                self.state.store(Arc::new(NowcastState {
                    source_contract_changed: old.source_contract_changed
                        || (!old.generations.is_empty()
                            && !compatible_source(&old.source_info, &source_info)),
                    // Keep the contract of the retained history, even if the
                    // live source later changes metadata. A reload must then
                    // rebuild rather than declare that mixed history compatible.
                    source_info: if old.generations.is_empty() {
                        source_info.clone()
                    } else {
                        old.source_info.clone()
                    },
                    generations,
                    info,
                    cell_history,
                }));
                self.frame_bytes.store(frame_bytes, Ordering::Relaxed);
                self.generations_total.fetch_add(1, Ordering::Relaxed);
                self.failures_in_a_row.store(0, Ordering::Relaxed);
                self.last_generation_ms.store(elapsed_ms, Ordering::Relaxed);
                let lag = (Utc::now() - anchor).num_seconds().max(0) as u64;
                self.source_lag_secs.store(lag, Ordering::Relaxed);
                tracing::info!(
                    "[{}] nowcast generation for {} in {}ms",
                    self.collection_id,
                    anchor,
                    elapsed_ms
                );
            }
            Err(NoGeneration::Shutdown) => tracing::debug!(
                collection = %self.collection_id,
                "nowcast generation for {anchor} abandoned: shutting down"
            ),
            Err(NoGeneration::Failed(e)) => {
                self.count_failure();
                tracing::warn!(
                    "[{}] nowcast generation for {} failed: {}",
                    self.collection_id,
                    anchor,
                    e
                );
            }
        }
    }

    /// Score the previous generation's prediction for `anchor` (usually its
    /// lead-1 frame) against the new generation's analysis frame, plus the
    /// persistence baseline (previous analysis vs new analysis). Pixel CSI
    /// at the `min_echo` threshold, stored ×1000 in the skill gauges.
    /// Skipped when geometries differ (config change) or the previous
    /// generation never predicted this anchor.
    fn score_previous_generation(
        &self,
        prev: &Generation,
        current: &Generation,
        anchor: DateTime<Utc>,
    ) {
        // Full-geometry guard: same pixel dimensions over a SHIFTED extent
        // (source coverage change, config reload) would silently compare
        // frames that aren't co-located — bail on any geometry difference.
        if prev.geom != current.geom {
            return;
        }
        // STRICT lead-1 only: after a skipped generation (transient failure,
        // source cadence gap) the previous generation's match for `anchor`
        // sits at a deeper lead — reporting that under the lead1 gauge names
        // would silently mix leads. Better no measurement than a mislabeled
        // one.
        let idx = 1;
        if prev.times.get(idx) != Some(&anchor) {
            return;
        }
        let w = current.geom.width as usize;
        let h = current.geom.height as usize;
        let observed = frame_to_grid(&current.frames[0], w, h);
        let predicted = frame_to_grid(&prev.frames[idx], w, h);
        let persisted = frame_to_grid(&prev.frames[0], w, h);
        let threshold = self.cfg.min_echo;
        let forecast_csi = crate::skill::score(&predicted, &observed, threshold).csi();
        let persistence_csi = crate::skill::score(&persisted, &observed, threshold).csi();
        // The measurement is the PAIR: updating one gauge while the other
        // keeps a stale value from an earlier generation would fabricate a
        // skill collapse (e.g. a dry scene where only the extrapolation has
        // a few spurious echo pixels: forecast CSI Some(0), persistence
        // None). Either both update from the same frame pair, or neither.
        let to_permille = |c: Option<f64>| c.map(|v| (v * 1000.0).round() as u64);
        if let (Some(f), Some(p)) = (to_permille(forecast_csi), to_permille(persistence_csi)) {
            self.lead_csi_permille.store(f, Ordering::Relaxed);
            self.lead_persistence_csi_permille
                .store(p, Ordering::Relaxed);
        }
        tracing::info!(
            "[{}] nowcast skill vs {anchor}: CSI {} (persistence {}) at >= {threshold} (lead {} min)",
            self.collection_id,
            forecast_csi.map(|v| format!("{v:.3}")).unwrap_or_else(|| "n/a".into()),
            persistence_csi.map(|v| format!("{v:.3}")).unwrap_or_else(|| "n/a".into()),
            (anchor - prev.reference_time).num_minutes(),
        );
    }

    /// Feed a new generation to the fixed-lead skill ring (#648): score the
    /// forecasts its analysis settles against it and persistence, then hold
    /// its own frames for the leads in flight. Poll runtime only — scoring
    /// decodes up to three frames per lead. Returns the bytes the ring
    /// holds.
    fn score_leads(&self, generation: &Generation) -> u64 {
        let mut ring = self.skill_ring.lock().unwrap_or_else(|e| e.into_inner());
        let outcomes = ring.advance(GenerationFrames {
            times: &generation.times,
            frames: &generation.frames,
            geom: generation.geom,
            width: generation.geom.width as usize,
            height: generation.geom.height as usize,
        });
        self.lead_skill.store(Arc::new(ring.stats()));
        let bytes = ring.heap_bytes();
        drop(ring);
        let show = |c: Option<f64>| c.map_or_else(|| "n/a".to_string(), |v| format!("{v:.3}"));
        for outcome in outcomes {
            match outcome {
                Outcome::Scored {
                    lead_minutes,
                    issued,
                    valid,
                    csi,
                } => {
                    let scores = SKILL_THRESHOLDS
                        .iter()
                        .zip(csi)
                        .map(|(t, (nowcast, persistence))| {
                            format!(
                                ">= {t}: CSI {} (persistence {})",
                                show(nowcast),
                                show(persistence)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    tracing::info!(
                        "[{}] nowcast skill at +{lead_minutes} min for {valid} (issued {issued}): \
                         {scores}",
                        self.collection_id,
                    );
                }
                Outcome::Skipped {
                    lead_minutes,
                    valid,
                    reason,
                } => tracing::debug!(
                    collection = %self.collection_id,
                    lead_minutes,
                    %valid,
                    reason = reason.label(),
                    "nowcast skill pair skipped"
                ),
                Outcome::Unissuable { lead_minutes } => tracing::warn!(
                    "[{}] nowcast skill at +{lead_minutes} min is not measured: no forecast frame \
                     is valid exactly {lead_minutes} minutes after the anchor (a horizon shorter \
                     than the lead, or a step that does not divide it)",
                    self.collection_id,
                ),
            }
        }
        bytes
    }

    /// Produce one generation anchored on `anchor` (the source's latest
    /// frame). Runs on the background runtime. Ends early, publishing
    /// nothing, when the engine is shut down ([`Self::check_running`]).
    fn generate(
        &self,
        source_info: &RasterInfo,
        anchor: DateTime<Utc>,
        sources: &AuxiliarySources,
    ) -> Result<Generation, NoGeneration> {
        let extent = source_info.spatial_extent.ok_or_else(|| {
            DataServerError::Engine("nowcast source reports no spatial extent".into())
        })?;
        let geom = GridGeom::working(
            extent,
            source_info.grid_size.unwrap_or([1024, 1024]),
            self.cfg.max_pixels,
        )?;
        let (w, h) = (geom.width, geom.height);
        if source_info.times.len() < 2 {
            return Err(DataServerError::Engine(
                "nowcast needs at least 2 source frames for motion".into(),
            )
            .into());
        }
        let (history, left_out) =
            motion_history(&source_info.times, self.cfg.history_frames, self.cfg.step);
        if left_out > 0 && !self.short_interval_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                collection = %self.collection_id,
                left_out,
                "source frames are stamped too close together for the configured step: leaving \
                 them out of the motion estimate; logged once"
            );
        }
        if history.len() < 2 {
            return Err(DataServerError::Engine(format!(
                "nowcast source has no frame far enough before {anchor} to measure motion for \
                 the configured step"
            ))
            .into());
        }
        let prev_time = history[history.len() - 2];
        let interval = anchor - prev_time;
        // Reject sub-second cadence too, not just non-ascending times:
        // `num_seconds()` truncates, so a <1 s interval would evaluate to 0
        // in the lead-interval division below — Infinity leads would explode
        // `advect`'s substep count and wedge the poll runtime.
        if interval < Duration::seconds(1) {
            return Err(DataServerError::Engine(format!(
                "nowcast source cadence must be at least 1 second and ascending \
                 (got {} ms between {prev_time} and {anchor})",
                interval.num_milliseconds()
            ))
            .into());
        }

        // Fetch the motion history + anchor frame on the working grid,
        // every fetch pinned to ONE resolved source run (see fetch_frame).
        // `history` holds up to `history_frames` timestamps ending at the
        // anchor; a fetch failure on an OLDER frame degrades to fewer pairs
        // rather than failing the generation (the last pair is mandatory).
        let source_run = self.source.resolve_reference_time(Some(anchor), None);
        let mut motion_frames: Vec<(DateTime<Utc>, Grid)> = Vec::with_capacity(history.len());
        for &t in history.iter().rev().skip(1).rev() {
            self.check_running()?;
            // All but the anchor (fetched below as the stored analysis frame).
            match self.fetch_frame(&geom, t, source_run) {
                Ok(f) => motion_frames.push((t, frame_to_grid(&f, w as usize, h as usize))),
                Err(e) if t != prev_time => {
                    tracing::debug!(
                        "[{}] nowcast history frame {t} unavailable ({e}); \
                         continuing with fewer motion pairs",
                        self.collection_id
                    );
                }
                Err(e) => return Err(e.into()),
            }
        }
        self.check_running()?;
        let analysis = self.fetch_frame(&geom, anchor, source_run)?;
        let analysis_f32 = frame_to_grid(&analysis, w as usize, h as usize);
        motion_frames.push((anchor, analysis_f32));
        let analysis_f32 = &motion_frames.last().expect("anchor pushed").1;

        self.check_running()?;
        // The harness uses this exact production pipeline, including cadence
        // scaling and the previous generation's EMA field (#640).
        let (px_km_x, _) =
            crate::lonlat_grid_km_per_px([geom.west, geom.south, geom.east, geom.north], w, h);
        let refs: Vec<&Grid> = motion_frames.iter().map(|(_, g)| g).collect();
        let intervals: Vec<f32> = motion_frames
            .windows(2)
            .map(|p| (p[1].0 - p[0].0).num_seconds().max(0) as f32)
            .collect();
        let field = {
            let state = self.state.load();
            let previous = state
                .generations
                .iter()
                .next_back()
                .map(|(_, latest)| (&latest.field, latest.interval_secs as f32));
            estimate_production_motion(
                &refs,
                &intervals,
                px_km_x * 1000.0,
                self.cfg.min_echo,
                previous,
            )
            .field
        };

        self.check_running()?;
        // Cell tracking (#544) — now inside generate() so the growth/decay
        // measurement (#546 iteration 1) can condition on per-cell classes.
        let scale = PixelScale::lonlat(
            [geom.west, geom.south, geom.east, geom.north],
            geom.width,
            geom.height,
        );
        let (blobs, labels) = self.segment_tracked_cells(analysis_f32, scale);
        let prev_state = self.state.load();
        let prev_latest = prev_state.generations.iter().next_back();
        // On first generation reconstruct association history without producing
        // forecasts, publishing historical runs, or incrementing telemetry.
        let bootstrap = if prev_latest.is_none() {
            Some(self.replay_tracks(source_info, geom, anchor, scale))
        } else {
            None
        };
        let (previous_cells, coasting, previous_at, coast_at, reset_deaths) = match prev_latest {
            Some((at, prev)) if prev.geom == geom => (
                prev.cells.as_slice(),
                prev.coasting.as_slice(),
                *at,
                prev.coast_at,
                0,
            ),
            Some((_, prev)) => (
                &[][..],
                &[][..],
                anchor - interval,
                anchor - interval,
                (prev.cells.len() + prev.coasting.len()) as u64,
            ),
            None => {
                let history = bootstrap.as_ref().expect("bootstrap created");
                (
                    history.0.as_slice(),
                    history.1.as_slice(),
                    history.2,
                    history.3,
                    0,
                )
            }
        };
        self.check_running()?;
        let displacement_secs = (anchor - previous_at).num_seconds().max(1) as f32;
        let (mut cells, mut coasting, track_stats) = advance_tracks_coasting(
            previous_cells,
            coasting,
            blobs,
            scale,
            &field,
            displacement_secs,
            (anchor - coast_at).num_seconds().max(1) as f32,
            interval.num_seconds() as f32,
            || self.next_track_id.fetch_add(1, Ordering::Relaxed),
        );
        self.track_births_total
            .fetch_add(track_stats.births, Ordering::Relaxed);
        self.track_deaths_total
            .fetch_add(track_stats.deaths + reset_deaths, Ordering::Relaxed);
        self.track_pass1_matches_total
            .fetch_add(track_stats.pass1_matches, Ordering::Relaxed);
        self.track_pass2_matches_total
            .fetch_add(track_stats.pass2_matches, Ordering::Relaxed);
        self.track_velocity_clamps_total
            .fetch_add(track_stats.velocity_clamps, Ordering::Relaxed);
        if prev_latest.is_some_and(|(_, prev)| prev.lightning_epoch != sources.lightning_epoch) {
            // A rebuilt events source can represent different coverage/data.
            // Preserve radar tracks, but never compare its rates with the old
            // source's jump baseline, including tracks rescued from coasting.
            for cell in cells.iter_mut().chain(coasting.iter_mut()) {
                cell.flash_history.clear();
                cell.first_flash = None;
            }
        }
        // Lightning join (#549): one bounded event fetch per generation
        // (we are ON the background poll runtime — the EventSource sync
        // bridge is legal here, root rule 7), binned onto cells via the
        // label map. A source error degrades to "no flash data this
        // generation" (fields stay None), never a failed generation.
        self.check_running()?;
        if let Some(source) = &sources.lightning {
            let mut bounds: Vec<_> = cells
                .iter()
                .map(|t| {
                    let (x, y) = t.blob.centroid;
                    let (rx, ry) = scale.radius_pixels(y, crate::cells2d::LIGHTNING_JOIN_RADIUS_KM);
                    [x - rx, y - ry, x + rx, y + ry]
                })
                .collect();
            for (i, &label) in labels.iter().enumerate() {
                if label == 0 {
                    continue;
                }
                let b = &mut bounds[label as usize - 1];
                let x = (i % geom.width as usize) as f32;
                let y = (i / geom.width as usize) as f32;
                b[0] = b[0].min(x);
                b[1] = b[1].min(y);
                b[2] = b[2].max(x + 1.0);
                b[3] = b[3].max(y + 1.0);
            }
            for (cell, [x0, y0, x1, y1]) in cells.iter_mut().zip(bounds) {
                let lon = |x: f32| {
                    geom.west + f64::from(x) / f64::from(geom.width) * (geom.east - geom.west)
                };
                let lat = |y: f32| {
                    geom.north - f64::from(y) / f64::from(geom.height) * (geom.north - geom.south)
                };
                cell.lightning_coverage = source.covers([lon(x0), lat(y1), lon(x1), lat(y0)]);
            }
            let window_secs = displacement_secs.max(1.0);
            let start = anchor - Duration::seconds(window_secs as i64);
            match source.recent_events(start, anchor, MAX_JOIN_STRIKES) {
                Ok(events) if events.len() >= MAX_JOIN_STRIKES => {
                    tracing::warn!(
                        collection = %self.collection_id,
                        "lightning join skipped: window hit the {MAX_JOIN_STRIKES}-row cap"
                    );
                }
                Ok(events) => {
                    // Carry each strike's reported attributes through the
                    // projection, so the per-cell IC/CG and polarity tallies
                    // have something to count (#616).
                    let strikes_px: Vec<((f32, f32), ds_core::events::EventAttrs)> = events
                        .iter()
                        .filter_map(|e| {
                            geom.frac_px(e.lon, e.lat)
                                .map(|(x, y)| ((x as f32, y as f32), e.attrs))
                        })
                        .collect();
                    apply_lightning(
                        &mut cells,
                        &strikes_px,
                        &labels,
                        geom.width as usize,
                        scale,
                        window_secs,
                        anchor,
                    );
                    tracing::debug!(
                        collection = %self.collection_id,
                        strikes = strikes_px.len(),
                        "lightning join complete"
                    );
                }
                Err(e) => tracing::warn!(
                    collection = %self.collection_id,
                    "lightning join skipped this generation: {e}"
                ),
            }
        }
        let cells = Arc::new(cells);

        // Per-pixel LABEL map + per-cell tendency table (#546 iteration 1
        // pivot): each pixel of tracked cell L gets L's OWN EMA'd intensity
        // tendency (a tracker-level signal, robust to pixel misalignment);
        // background and newborns get 0 = pure advection. Labels ride the
        // u8 trajectory sampler, so only cells 1..=254 carry tendencies:
        // labels above 254 (rare; FMI convective days run ~150 cells) fall
        // back to 0 = pure advection rather than clamping onto 255, which
        // would silently borrow cell #254's tendency for every overflow
        // cell.
        let label_map: Vec<u8> = labels
            .iter()
            .map(|&l| if l <= 254 { l as u8 } else { 0 })
            .collect();
        let mut cell_tendency = [0f32; 256];
        for (i, t) in cells.iter().take(254).enumerate() {
            // Per-interval units to pair with lead_intervals below.
            cell_tendency[i + 1] = t.intensity_tendency * interval.num_seconds() as f32;
        }

        // Lead schedule. An explicit step was validated against MAX_LEADS at
        // construction; the source-cadence default can still exceed it (a
        // fast-cadence source under a long horizon), so make the truncation
        // visible instead of silent (root rule: no silent caps). Warned once
        // per engine — the same clamp would otherwise log every generation.
        let step = self.cfg.step.unwrap_or(interval);
        let wanted = ((self.cfg.horizon.num_seconds() as f64 / step.num_seconds().max(1) as f64)
            .ceil() as usize)
            .max(1);
        let k = wanted.min(MAX_LEADS);
        if wanted > MAX_LEADS && !self.lead_cap_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "[{}] nowcast horizon needs {wanted} lead frames at the source cadence but \
                 the cap is {MAX_LEADS}: serving only {} of the configured horizon — set an \
                 explicit larger `step` or shorten `horizon`",
                self.collection_id,
                format_args!("{}s", step.num_seconds() * MAX_LEADS as i64),
            );
        }

        let mut times = Vec::with_capacity(k + 1);
        let mut frames = Vec::with_capacity(k + 1);
        times.push(anchor);
        frames.push(analysis);
        // One trajectory set, extended lead by lead (#528): each iteration
        // integrates only the newest `delta` of every pixel's backward
        // trajectory, making the whole schedule O(leads) in field samples
        // instead of the O(leads²) of per-lead from-scratch integration
        // (67 s per prod generation at 2.27 Mpx × 24 leads). With the
        // default source-cadence step (`delta == 1.0`) this reproduces the
        // one-shot trajectories bit-for-bit; an explicit fractional `step`
        // integrates at least as finely (see `TrajectoryIntegrator` docs).
        //
        // `interval` ≥ 1 s is guaranteed by the cadence guard above;
        // `.max(1)` keeps the division safe against future edits. And
        // `motion_history` keeps `delta` within `MAX_STEPS_PER_LEAD`.
        let delta = (step.num_seconds() as f64 / interval.num_seconds().max(1) as f64) as f32;
        let mut trajectories = TrajectoryIntegrator::new(w as usize, h as usize, &field);
        for i in 1..=k {
            self.check_running()?;
            let lead_time = anchor + step * (i as i32);
            trajectories.advance(delta, SUBSTEPS);
            let lead_intervals = delta * i as f32;
            let frame = match &frames[0] {
                FrameData::U8 {
                    data,
                    nodata,
                    gain,
                    offset,
                } => {
                    let mut sampled = trajectories.sample_u8(data, *nodata);
                    if self.cfg.growth_decay {
                        let moved = trajectories.sample_u8(&label_map, 0);
                        let damp =
                            EFOLD_INTERVALS * (1.0 - (-lead_intervals / EFOLD_INTERVALS).exp());
                        for (raw, k) in sampled.iter_mut().zip(&moved) {
                            if *raw == *nodata || *k == 0 {
                                continue;
                            }
                            let v = (f64::from(*raw) * *gain + *offset) as f32;
                            let adjusted = v + cell_tendency[*k as usize] * damp;
                            if adjusted != v {
                                let mut r = ((f64::from(adjusted) - *offset) / *gain)
                                    .round()
                                    .clamp(0.0, 255.0)
                                    as u8;
                                if r == *nodata {
                                    // Never collide with the nodata byte —
                                    // step AWAY from it in whichever
                                    // direction exists (nodata = 0 sources
                                    // can't step down).
                                    r = if r == 0 { 1 } else { r - 1 };
                                }
                                *raw = r;
                            }
                        }
                    }
                    FrameData::U8 {
                        data: sampled,
                        nodata: *nodata,
                        gain: *gain,
                        offset: *offset,
                    }
                }
                FrameData::F32(_) => {
                    let mut sampled = trajectories.sample(analysis_f32).data;
                    if self.cfg.growth_decay {
                        let moved = trajectories.sample_u8(&label_map, 0);
                        let damp =
                            EFOLD_INTERVALS * (1.0 - (-lead_intervals / EFOLD_INTERVALS).exp());
                        for (v, k) in sampled.iter_mut().zip(&moved) {
                            if v.is_finite() && *k > 0 {
                                *v += cell_tendency[*k as usize] * damp;
                            }
                        }
                    }
                    FrameData::F32(sampled)
                }
            };
            times.push(lead_time);
            frames.push(frame);
        }
        drop(trajectories); // release the borrow of `field` before moving it
        self.check_running()?;

        Ok(Generation {
            lightning_epoch: sources.lightning_epoch,
            reference_time: anchor,
            times: times.into(),
            frames,
            geom,
            field,
            interval_secs: interval.num_seconds() as f64,
            cells,
            coasting,
            coast_at: previous_at,
        })
    }

    /// Boot replay uses the same eight-fetch ceiling as motion history.
    /// Retain only cells and one frame at a time.
    /// Gaps/unreadable frames break continuity; no invented observations.
    /// A shutdown ends it between two frames; the caller checks for it.
    fn replay_tracks(
        &self,
        info: &RasterInfo,
        geom: GridGeom,
        anchor: DateTime<Utc>,
        scale: PixelScale,
    ) -> TrackReplay {
        let mut tracks = Vec::new();
        let mut coasts = Vec::new();
        let mut at = anchor;
        let mut coast_at = anchor;
        let field = MotionField {
            block: 1,
            bw: 1,
            bh: 1,
            u: vec![0.0],
            v: vec![0.0],
            measured: vec![false],
            matched: vec![false],
        };
        let times: Vec<_> = info
            .times
            .iter()
            .copied()
            .filter(|t| *t < anchor)
            .rev()
            .take(MAX_HISTORY_FRAMES)
            .collect();
        for time in times.into_iter().rev() {
            if self.shutdown.is_shutdown() {
                break;
            }
            let run = self.source.resolve_reference_time(Some(time), None);
            let frame = match self.fetch_frame(&geom, time, run) {
                Ok(frame) => frame,
                Err(error) => {
                    tracing::warn!(collection = %self.collection_id, %time,
                        "cell bootstrap frame skipped: {error}");
                    tracks.clear();
                    coasts.clear();
                    at = time;
                    coast_at = time;
                    continue;
                }
            };
            let grid = frame_to_grid(&frame, geom.width as usize, geom.height as usize);
            let (blobs, _) = self.segment_tracked_cells(&grid, scale);
            let dt = (time - at).num_seconds().max(1) as f32;
            let (next, next_coasts, _) = advance_tracks_coasting(
                &tracks,
                &coasts,
                blobs,
                scale,
                &field,
                dt,
                (time - coast_at).num_seconds().max(1) as f32,
                dt,
                || self.next_track_id.fetch_add(1, Ordering::Relaxed),
            );
            tracks = next;
            // Replay deliberately estimates no ambient field. It reconstructs
            // track motion, but cannot establish sustained deviation from an
            // ambient flow it never measured.
            for track in &mut tracks {
                track.deviant_streak = None;
            }
            coasts = next_coasts;
            coast_at = at;
            at = time;
        }
        (tracks, coasts, at, coast_at)
    }

    /// Fetch one source frame on the working WGS84 grid.
    fn fetch_frame(
        &self,
        geom: &GridGeom,
        time: DateTime<Utc>,
        source_run: Option<DateTime<Utc>>,
    ) -> Result<FrameData, DataServerError> {
        let tile = self.source.get_raster_tile(
            [geom.west, geom.south, geom.east, geom.north],
            geom.width,
            geom.height,
            Some(time),
            &OutputCrs::Wgs84,
            None,
            None,
            // Both frames of a generation pin the SAME source run: if the
            // source is itself a forecast engine, a run rollover landing
            // between the two fetches must fail the generation (retried next
            // poll) rather than silently mix runs into the motion estimate.
            // Non-forecast sources resolve this to `None` — no change.
            source_run,
        )?;
        if (tile.width, tile.height) != (geom.width, geom.height) {
            return Err(DataServerError::Engine(format!(
                "nowcast source returned {}x{}, requested {}x{}",
                tile.width, tile.height, geom.width, geom.height
            )));
        }
        let pixels = geom.width as usize * geom.height as usize;
        if tile.values.len() != pixels {
            return Err(DataServerError::Engine(format!(
                "nowcast source returned {} values for a {}x{} tile",
                tile.values.len(),
                geom.width,
                geom.height
            )));
        }
        Ok(match tile.values {
            // Keep the raw-byte form only when a nodata byte exists — the
            // advected inflow boundary needs one to stay transparent.
            RasterValues::U8 {
                data,
                nodata: Some(nodata),
                gain,
                offset,
            } => FrameData::U8 {
                data,
                nodata,
                gain,
                offset,
            },
            RasterValues::U8 {
                data,
                nodata: None,
                gain,
                offset,
            } => FrameData::F32(
                data.into_iter()
                    .map(|raw| (raw as f64 * gain + offset) as f32)
                    .collect(),
            ),
            RasterValues::F64(values) => FrameData::F32(
                values
                    .into_iter()
                    .map(|v| v.map(|x| x as f32).unwrap_or(f32::NAN))
                    .collect(),
            ),
            // Already the frame's representation: only the sentinel (and
            // ±∞) need rewriting to NaN — in place, no boxing.
            RasterValues::F32 { data, nodata } => FrameData::F32(
                data.into_iter()
                    .map(|raw| RasterValues::decode_f32(raw, nodata).map_or(f32::NAN, |_| raw))
                    .collect(),
            ),
        })
    }

    /// Generation selection shared by `get_raster_tile` and `resolve_time`
    /// (#521): `None` ⇒ latest, `Some` ⇒ exact.
    fn select_generation(
        state: &NowcastState,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<Arc<Generation>> {
        match reference_time {
            None => state.generations.iter().next_back().map(|(_, g)| g.clone()),
            Some(rt) => state.generations.get(&rt).cloned(),
        }
    }

    /// Timestep selection shared by `get_raster_tile` and `resolve_time`
    /// (#507): latest-not-after, clamped to the first frame.
    fn select_time(generation: &Generation, time: Option<DateTime<Utc>>) -> DateTime<Utc> {
        match time {
            None => *generation.times.last().expect("generation has frames"),
            Some(t) => generation
                .times
                .iter()
                .rev()
                .find(|&&ts| ts <= t)
                .copied()
                .unwrap_or(generation.times[0]),
        }
    }
}

impl ds_poll::PollLoop for NowcastEngine {
    fn collection_id(&self) -> &str {
        &self.collection_id
    }

    fn lifecycle(&self) -> &ds_poll::Shutdown {
        &self.shutdown
    }

    fn poll_interval(&self) -> std::time::Duration {
        self.cfg.poll_interval
    }

    async fn run_poll_loop(&self) {
        self.poll_loop().await;
    }
}

/// The frames motion is estimated over, oldest first, ending at the newest
/// of `times` (ascending): at most `count`. Also how many newer frames than
/// the oldest one were left out.
///
/// Under an explicit `step` a frame is left out when the interval to the
/// next one is so short that advecting a step over it would take more than
/// [`MAX_STEPS_PER_LEAD`] integration steps. Motion over it is seldom
/// a pixel, scaled up by the same factor, so it is no measurement either.
/// Without one the step is the interval itself and every frame counts.
fn motion_history(
    times: &[DateTime<Utc>],
    count: usize,
    step: Option<Duration>,
) -> (Vec<DateTime<Utc>>, usize) {
    let most_intervals = (MAX_STEPS_PER_LEAD / SUBSTEPS) as i64;
    let mut history: Vec<DateTime<Utc>> = Vec::with_capacity(count);
    let mut skipped = 0;
    let mut left_out = 0;
    for &t in times.iter().rev() {
        if history.len() == count {
            break;
        }
        if let (Some(&next), Some(step)) = (history.last(), step) {
            if (next - t).num_seconds().saturating_mul(most_intervals) < step.num_seconds() {
                skipped += 1;
                continue;
            }
        }
        left_out = skipped;
        history.push(t);
    }
    // Only the newest frame is left: every other one was too close to it.
    if history.len() < 2 {
        left_out = skipped;
    }
    history.reverse();
    (history, left_out)
}

/// `RasterInfo` before the first generation: source geometry, no times.
fn empty_info(source_info: &RasterInfo) -> RasterInfo {
    RasterInfo {
        native_crs: "CRS:84".into(),
        spatial_extent: source_info.spatial_extent,
        times: Vec::new(),
        parameter: source_info.parameter.clone(),
        unit: source_info.unit.clone(),
        parameters: Vec::new(),
        vertical: None,
        grid_size: None,
        layer_subtitle: None,
        reference_times: Vec::new(),
        native_grid: None,
    }
}

/// Snapshot `RasterInfo` from the retained generations (O(1) to serve).
fn build_info(
    source_info: &RasterInfo,
    generations: &BTreeMap<DateTime<Utc>, Arc<Generation>>,
) -> RasterInfo {
    let latest = generations.iter().next_back().map(|(_, g)| g);
    RasterInfo {
        native_crs: "CRS:84".into(),
        spatial_extent: source_info.spatial_extent,
        times: latest.map(|g| g.times.to_vec()).unwrap_or_default(),
        parameter: source_info.parameter.clone(),
        unit: source_info.unit.clone(),
        parameters: Vec::new(),
        vertical: None,
        grid_size: latest.map(|g| [g.geom.width, g.geom.height]),
        layer_subtitle: None,
        // Ascending by BTreeMap order — the #521 cache-pinning contract.
        reference_times: generations.keys().copied().collect(),
        // The working grid the frames are on (#1237): lon/lat over the
        // source's extent, not the source's own grid, which the nowcast
        // does not serve. A lat/lon grid gets no `meteocore:nativeGrid`
        // member; the CRS84 `grid` describes it.
        native_grid: latest.and_then(|g| {
            let geom = &g.geom;
            NativeGrid::new(
                ds_core::geo::Crs::Wgs84,
                None,
                [geom.width, geom.height],
                [geom.west, geom.south],
                [
                    (geom.east - geom.west) / f64::from(geom.width),
                    (geom.north - geom.south) / f64::from(geom.height),
                ],
            )
        }),
    }
}

/// NaN-for-nodata f32 view of a stored frame (motion estimation input).
fn frame_to_grid(frame: &FrameData, width: usize, height: usize) -> Grid {
    let data: Vec<f32> = match frame {
        FrameData::U8 {
            data,
            nodata,
            gain,
            offset,
        } => data
            .iter()
            .map(|&raw| {
                if raw == *nodata {
                    f32::NAN
                } else {
                    (raw as f64 * *gain + *offset) as f32
                }
            })
            .collect(),
        FrameData::F32(values) => values.clone(),
    };
    Grid::new(width, height, data)
}

impl MapEngine for NowcastEngine {
    fn get_raster_tile(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let state = self.state.load();
        let generation =
            Self::select_generation(&state, reference_time).ok_or_else(
                || match reference_time {
                    // A syntactically valid run the engine no longer retains
                    // maps to HTTP 404 — the GRIB/QueryData convention.
                    Some(rt) => DataServerError::ReferenceTimeNotFound(format!(
                        "nowcast generation {rt} is no longer retained"
                    )),
                    None => DataServerError::Engine("nowcast has no generations yet".into()),
                },
            )?;
        let resolved = Self::select_time(&generation, time);
        let idx = generation
            .times
            .iter()
            .position(|&t| t == resolved)
            .expect("select_time returns a member of times");
        let frame = &generation.frames[idx];
        let geom = generation.geom;
        let n = (width as usize) * (height as usize);

        // Output→source mapping. The internal grid is linear in lon/lat, so
        // `frac_px` is affine; Wgs84/WebMercator nodes are cheap to project
        // per pixel, while a projected CRS goes through the coarse
        // `ProjectionGrid` (Critical Rule 5), mirroring engine-zarr.
        let src_index = |lon: f64, lat: f64| -> Option<usize> {
            geom.frac_px(lon, lat)
                .map(|(fx, fy)| fy as usize * geom.width as usize + fx as usize)
        };
        let mut indices: Vec<Option<usize>> = Vec::with_capacity(n);
        match output_crs {
            OutputCrs::Wgs84 | OutputCrs::WebMercator => {
                for row in 0..height {
                    let fy = (row as f64 + 0.5) / height as f64;
                    for col in 0..width {
                        let fx = (col as f64 + 0.5) / width as f64;
                        let (lon, lat) = output_crs.project_node(bbox, fx, fy);
                        indices.push(src_index(lon, lat));
                    }
                }
            }
            OutputCrs::Projected { .. } => {
                let grid = ProjectionGrid::build_2d(
                    width,
                    height,
                    geom.width,
                    geom.height,
                    |fx, fy| output_crs.project_node(bbox, fx, fy),
                    |lon, lat| geom.frac_px_unclamped(lon, lat),
                );
                let env = [geom.west, geom.south, geom.east, geom.north];
                let (px_lo, px_hi, py_lo, py_hi) =
                    output_crs.footprint_pixel_window(bbox, env, width, height);
                for oy in 0..height {
                    let in_y = oy >= py_lo && oy <= py_hi;
                    for ox in 0..width {
                        if !in_y || ox < px_lo || ox > px_hi {
                            indices.push(None);
                            continue;
                        }
                        let (fx, fy) = grid.sample(ox, oy);
                        if fx < 0.0
                            || fy < 0.0
                            || fx >= geom.width as f64
                            || fy >= geom.height as f64
                            || !fx.is_finite()
                            || !fy.is_finite()
                        {
                            indices.push(None);
                        } else {
                            indices.push(Some(fy as usize * geom.width as usize + fx as usize));
                        }
                    }
                }
            }
        }

        let values = match frame {
            FrameData::U8 {
                data,
                nodata,
                gain,
                offset,
            } => RasterValues::U8 {
                data: indices
                    .iter()
                    .map(|src| src.map(|i| data[i]).unwrap_or(*nodata))
                    .collect(),
                nodata: Some(*nodata),
                gain: *gain,
                offset: *offset,
            },
            FrameData::F32(field) => RasterValues::F64(
                indices
                    .iter()
                    .map(|src| {
                        src.and_then(|i| {
                            let v = field[i];
                            v.is_finite().then_some(v as f64)
                        })
                    })
                    .collect(),
            ),
        };
        Ok(RasterTile {
            width,
            height,
            values,
        })
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.state.load().info.clone()
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let state = self.state.load();
        let generation = Self::select_generation(&state, reference_time)?;
        Some(Self::select_time(&generation, time))
    }

    /// A generation's own valid times, its analysis frame first (#337):
    /// `RasterInfo::times` is the latest generation's.
    fn run_times(
        &self,
        _parameter: Option<&str>,
        run: DateTime<Utc>,
    ) -> Option<Arc<[DateTime<Utc>]>> {
        let state = self.state.load();
        Self::select_generation(&state, Some(run)).map(|g| g.times.clone())
    }

    fn resolve_reference_time(
        &self,
        _time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        // The run-axis cache-key authority (#521) — load-bearing here: every
        // generation rewrites ALL future valid times, so a `None`-keyed cache
        // entry would freeze the first generation's pixels within minutes.
        // Same `select_generation` the render path uses (`None` ⇒ latest
        // generation, `Some` ⇒ exact); an unretained pin echoes back (the
        // render errors and caches nothing).
        let state = self.state.load();
        Self::select_generation(&state, reference_time)
            .map(|g| Some(g.reference_time))
            .unwrap_or(reference_time)
    }
}

/// Round to `places` decimals — serde's shortest-roundtrip float printing
/// then emits the short form (`14.3`, not `14.300000000000001`).
pub(crate) fn round_to(v: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (v * f).round() / f
}

/// Project tracked cells into fact sheets and score them, once per
/// generation.
///
/// The fact sheet is the widest description of a cell and has four consumers
/// (feature properties, ranking, narrative, learned models) — building it here
/// means all four see identical numbers by construction.
///
/// Score ties break by **feature id string**, not by track order (#635). The
/// scorer breaks ties by input position, so the input is sorted by id string
/// first — matching `ds_core::feature::sort_features`, which is what serves
/// these cells. When the two comparators disagreed, a limited page returned
/// ranks 1-29 then 31: a hole where nothing had been skipped.
///
/// Determinism is unchanged — repeated generations over unchanged data still
/// produce byte-identical rankings — but it now rests on the id ordering
/// rather than on `advance_tracks`' track order.
fn score_cells(
    cells: &[CellTrack],
    g: GridGeom,
    anchor: DateTime<Utc>,
    scorer: &WeightedScorer,
    impact: Option<&ImpactIndex>,
    radar_sites: Option<&[ds_core::radar_sites::RadarSiteInfo]>,
) -> Vec<ScoredCell> {
    let scale = PixelScale::lonlat([g.west, g.south, g.east, g.north], g.width, g.height);
    let mut facts: Vec<CellFactSheet> = cells
        .iter()
        .map(|t| {
            let lon =
                g.west + (f64::from(t.blob.centroid.0) / f64::from(g.width)) * (g.east - g.west);
            let lat = g.north
                - (f64::from(t.blob.centroid.1) / f64::from(g.height)) * (g.north - g.south);
            // Keep the RAW motion for the impact lookahead and round only for
            // the served payload. The rounding below was calibrated to cut
            // JSON size, not for geometric accuracy: a whole-degree bearing
            // error displaces the end of a ~126 km sweep by over a kilometre,
            // which is enough to flip which area a cell is reported as
            // approaching when it passes near a boundary.
            let speed_raw = t.speed_ms().map(f64::from);
            let bearing_raw = t.bearing_deg();
            let impact_facts = impact.map(|idx| idx.resolve(lon, lat, speed_raw, bearing_raw));
            let radar_facts =
                radar_sites.and_then(|sites| crate::radar::radar_facts(lon, lat, sites));

            // 5 decimals ≈ 1 m — far finer than the source-dependent working grid; raw f64s
            // would roughly double the payload to carry pure noise.
            let lon = round_to(lon, 5);
            let lat = round_to(lat, 5);
            // Bound once: the fact sheet reports it and flash density
            // divides by it, and the two must be the same number.
            let area_km2 = round_to(t.blob.area_km2(scale), 1);
            CellFactSheet {
                id: t.id,
                observed: anchor,
                lon,
                lat,
                severity: t.severity,
                // f32→f64 promotion of a gain-scaled byte prints noise for
                // gains that aren't binary-exact (SMHI 0.4 ⇒ 36.400001525878906).
                max_dbz: round_to(f64::from(t.blob.max_value), 1),
                area_km2,
                age: t.age,
                age_minutes: round_to(f64::from(t.tracked_secs) / 60.0, 1),
                speed_ms: speed_raw.map(|v| round_to(v, 1)),
                bearing_deg: bearing_raw.map(|b| round_to(b, 0) % 360.0),
                // Only knowable once the track has a velocity. A newborn
                // cannot be shown to move with the flow or against it, and
                // `false` would assert non-deviance from unknown motion. Nor
                // where no block match supports the flow around it (#651).
                deviant_mover: t.deviant(),
                // Only meaningful once there is a track: a newborn has not
                // had the chance to go anywhere, which is not the same as
                // having failed to.
                net_displacement_km: (t.age > 1)
                    .then(|| round_to(f64::from(t.net_displacement_km), 1)),
                path_straightness: t.path_straightness().map(|v| round_to(f64::from(v), 2)),
                // From the RAW speed, like the impact lookahead: the rounded
                // value is for display and a threshold comparison should not
                // depend on it.
                likely_clutter: ds_core::cell_facts::is_likely_clutter(
                    speed_raw,
                    t.age,
                    // Only once there is a track; a newborn's zero is "has
                    // not had the chance to move", not "did not move".
                    (t.age > 1).then(|| f64::from(t.net_displacement_km)),
                ),
                trend: match t.growing {
                    Some(true) => Some(Trend::Growing),
                    Some(false) => Some(Trend::Decaying),
                    None => None,
                },
                // A newborn has no measured tendency; emitting 0.0 would read
                // as "steady" and score as such.
                intensity_trend_dbz_min: (t.age >= 2)
                    .then(|| round_to(f64::from(t.intensity_tendency) * 60.0, 3)),
                // Tri-state preserved: None here covers both "no source
                // wired" and "join skipped"; the served property set
                // distinguishes them via the engine's `lightning` flag.
                lightning_coverage: t.lightning_coverage,
                lightning: t.flash_count.map(|count| LightningFacts {
                    flash_count: count,
                    // Unknown stays unknown: a defaulted 0.0 would serve
                    // (and score) an unmeasured rate as a quiet cell.
                    flash_rate_per_min: t.flash_rate_per_min.map(|r| round_to(f64::from(r), 2)),
                    flash_density_per_km2: flash_density(count, area_km2),
                    // Not computable from a single frame: with no baseline
                    // the test never runs, so `false` would claim a jump was
                    // ruled out rather than never tested.
                    jump: t.jump_sigma.map(|_| t.lightning_jump),
                    jump_sigma: t.jump_sigma.map(|v| round_to(f64::from(v), 2)),
                    cg_count: t.cg_count,
                    ic_count: t.ic_count,
                    cg_polarity_known: t.cg_polarity_known_count,
                    // Denominator is the CG flashes whose polarity was
                    // REPORTED, not every CG flash. A network that classifies
                    // only part of its CG population would otherwise have the
                    // share divided by flashes it never looked at — 4 of 5
                    // known positives reported as 0.4 instead of 0.8.
                    //
                    // Guarded against 0/0 either way: a cell with no
                    // classifiable CG flashes has no positive share, which is
                    // not the same as 0%.
                    positive_cg_fraction: match (t.cg_polarity_known_count, t.cg_positive_count) {
                        (Some(known), Some(pos)) if known > 0 => {
                            Some(round_to(f64::from(pos) / f64::from(known), 3))
                        }
                        _ => None,
                    },
                    first_flash: t.first_flash,
                }),
                // Absent when no impact source is wired — the term then
                // renormalizes out rather than scoring every cell as
                // unexposed.
                impact: impact_facts,
                // Wired by later phases: the 3-D volume join and NWP
                // environment sampling.
                volume: None,
                environment: Vec::new(),
                radar: radar_facts,
            }
        })
        .collect();

    // Rank ties break by input position, and the Features layer breaks ties by
    // feature id STRING (`sort_features`). Ordering the input the same way is
    // what makes the two agree — otherwise a limited page can return ranks
    // 1–29 then 31, a hole where nothing was skipped (#635).
    //
    // Compared as strings, not as numbers, because that is what the serving
    // comparator does; matching it matters more than being numerically tidy.
    facts.sort_by_cached_key(|f| f.id.to_string());
    // Rank on the ROUNDED score (#644): the client sorts on the 4-dp served
    // value, so near-ties must tie here too or a limited page holes again.
    let scores = scorer.rank_quantized(&facts, SIGNIFICANCE_DECIMALS);
    facts
        .into_iter()
        .zip(scores)
        .map(|(facts, significance)| ScoredCell {
            facts,
            significance,
        })
        .collect()
}

/// Flashes per km² of footprint, at served precision.
///
/// `None` for a degenerate zero-area cell: dividing would produce inf and
/// poison every downstream comparison, and 0.0 would claim a measured-quiet
/// cell. A density over no area is undefined (#650).
fn flash_density(count: u32, area_km2: f64) -> Option<f64> {
    (area_km2 > 0.0).then(|| round_to(f64::from(count) / area_km2, 4))
}

/// Resolve the accepted property groups once when sources are wired.
///
/// Every served property is filterable except `significance_contributions`:
/// a list of `{term, value}` records has no exact-string form, so accepting
/// it would answer every request with zero cells instead of a 400.
fn cell_filterables(
    lightning: bool,
    impact: bool,
    radar: bool,
) -> ds_core::feature::FilterableProperties {
    let mut names = vec![
        "severity",
        "max_dbz",
        "area_km2",
        "track_age",
        "age_minutes",
        "net_displacement_km",
        "path_straightness",
        "deviant_mover",
        "likely_clutter",
        "speed_ms",
        "bearing_deg",
        "observed",
        "significance",
        "significance_rank",
        "significance_reasons",
        "volume_trend",
        "intensity_trend_dbz_min",
    ];
    if lightning {
        names.extend([
            "lightning_coverage",
            "flash_count",
            "flash_rate_per_min",
            "cg_count",
            "ic_count",
            "cg_polarity_known",
            "positive_cg_fraction",
            "flash_density_per_km2",
            "jump_sigma",
            "first_flash",
            "lightning_jump",
        ]);
    }
    if impact {
        names.extend([
            "impact_over",
            "impact_approaching",
            "impact_boundary_eta_minutes",
            "impact_eta_minutes",
            "impact_exposure",
        ]);
    }
    if radar {
        names.extend([
            "nearest_radar_id",
            "nearest_radar_name",
            "nearest_radar_distance_km",
            "in_radar_coverage",
            "beam_height_m",
            "beam_elevation_deg",
        ]);
    }
    Arc::new(names.into_iter().map(String::from).collect())
}

/// Build one cell feature from its fact sheet and score. Shared by
/// `get_features` and `get_feature` so the two paths cannot drift (and the
/// by-id path needn't materialize every cell).
///
/// The `lightning` / `impact` / `radar` flags say which optional join groups
/// this engine has WIRED, and all three follow one rule (#650): an unwired
/// group is absent; a wired group whose join was skipped this generation is
/// present with its per-generation keys null (`lightning_coverage` describes
/// the source's configured footprint, not the fetch, so it keeps its value);
/// a join that ran serves its values, where null means "nothing there" or
/// "not computable". Keying presence on the
/// fact sheet instead made a skipped impact join drop its keys while a
/// skipped lightning join nulled them — two encodings of one state.
fn cell_feature(
    cell: &ScoredCell,
    lightning: bool,
    impact: bool,
    radar: bool,
) -> (f64, f64, Feature) {
    let t = &cell.facts;
    // Values were rounded to their MEANINGFUL precision when the fact sheet
    // was built (5 lon/lat decimals ≈ 1 m, finer than the working grid;
    // raw f64s roughly double the GeoJSON payload to carry noise).
    let (lon, lat) = (t.lon, t.lat);
    let mut props = std::collections::HashMap::new();
    props.insert(
        "severity".into(),
        PropertyValue::String(t.severity.as_str().into()),
    );
    props.insert("max_dbz".into(), PropertyValue::Float(t.max_dbz));
    props.insert("area_km2".into(), PropertyValue::Float(t.area_km2));
    props.insert("track_age".into(), PropertyValue::Integer(t.age as i64));
    // Frames and minutes are different clocks: a missed or skipped frame is
    // invisible in `track_age` and counted at its real length here.
    props.insert("age_minutes".into(), PropertyValue::Float(t.age_minutes));
    for (key, value) in [
        ("net_displacement_km", t.net_displacement_km),
        ("path_straightness", t.path_straightness),
    ] {
        props.insert(
            key.into(),
            value
                .map(PropertyValue::Float)
                .unwrap_or(PropertyValue::Null),
        );
    }
    props.insert(
        "deviant_mover".into(),
        t.deviant_mover
            .map(PropertyValue::Bool)
            .unwrap_or(PropertyValue::Null),
    );
    // Surfaced, not hidden: a demoted cell stays inspectable so a client can
    // say "persistent stationary echo, probably a wind farm" rather than
    // either "severe storm" or nothing at all.
    props.insert(
        "likely_clutter".into(),
        PropertyValue::Bool(t.likely_clutter),
    );
    props.insert(
        "speed_ms".into(),
        t.speed_ms
            .map(PropertyValue::Float)
            .unwrap_or(PropertyValue::Null),
    );
    props.insert(
        "bearing_deg".into(),
        t.bearing_deg
            .map(PropertyValue::Float)
            .unwrap_or(PropertyValue::Null),
    );
    props.insert(
        "observed".into(),
        PropertyValue::String(
            t.observed
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        ),
    );
    // Significance (0..=1) and its 1-based rank within this snapshot: what
    // makes ~150 tracked cells tractable for a client that wants the handful
    // that matter. Served whether or not any narrative layer is wired.
    props.insert(
        "significance".into(),
        // Already quantized by `rank_quantized`; the round is a no-op kept so
        // the served precision is stated where it is served.
        PropertyValue::Float(round_to(cell.significance.score, SIGNIFICANCE_DECIMALS)),
    );
    props.insert(
        "significance_rank".into(),
        PropertyValue::Integer(cell.significance.rank as i64),
    );
    // WHY it ranked there, biggest reason first — an unexplainable ranking
    // is one nobody can argue with, and a weight table with no ground truth
    // has to be arguable to be tunable. Signed (#650): a bare list of names
    // read `["clutter", "impact", …]` as three reasons a cell ranked HIGH;
    // the value says what each term added or, negative, removed. At the
    // score's own precision, so the values sum to `significance` up to
    // rounding (to the unclamped score, which differs only under a negative
    // graded weight override).
    let contributions: Vec<(&'static str, f64)> = cell
        .significance
        .contributions
        .iter()
        .map(|c| (c.term, round_to(c.value, SIGNIFICANCE_DECIMALS)))
        // A term that contributed NOTHING is not a reason. Every weighted
        // term appears in `contributions`, including flags that are false or
        // unknown, so an unfiltered list will name `deviant_mover` on a cell
        // whose motion is unknown — an explanation citing a flag that is not
        // set. "Nothing" is judged at served precision, so the reasons are
        // always the first three served contributions. Negative ones stay:
        // "demoted as likely clutter" is a real reason a cell ranked where
        // it did.
        .filter(|&(_, value)| value != 0.0)
        .collect();
    props.insert(
        "significance_reasons".into(),
        PropertyValue::List(
            contributions
                .iter()
                .take(3)
                .map(|&(term, _)| PropertyValue::String(term.into()))
                .collect(),
        ),
    );
    props.insert(
        "significance_contributions".into(),
        PropertyValue::List(
            contributions
                .iter()
                .map(|&(term, value)| {
                    PropertyValue::Object(vec![
                        ("term".into(), PropertyValue::String(term.into())),
                        ("value".into(), PropertyValue::Float(value)),
                    ])
                })
                .collect(),
        ),
    );
    // Impact context: absent unless a source is wired, all null when this
    // generation's join was skipped (source error, bad grid bbox).
    if impact {
        let i = t.impact.as_ref();
        let name = |v: Option<&String>| {
            v.map_or(PropertyValue::Null, |n| PropertyValue::String(n.clone()))
        };
        props.insert("impact_over".into(), name(i.and_then(|i| i.over.as_ref())));
        props.insert(
            "impact_approaching".into(),
            name(i.and_then(|i| i.approaching.as_ref())),
        );
        // The time to the edge of `impact_approaching`, not to the place it
        // is named after. `impact_eta_minutes` is the same value under its
        // first name, which read as an arrival there (#622).
        let boundary_eta = i
            .and_then(|i| i.eta_minutes)
            .map_or(PropertyValue::Null, PropertyValue::Float);
        props.insert("impact_boundary_eta_minutes".into(), boundary_eta.clone());
        props.insert("impact_eta_minutes".into(), boundary_eta);
        // The input to the most heavily weighted term, and a number whenever
        // the join ran (0.0 = measured, nothing near). That also makes it the
        // group's joined-this-generation marker: a null `impact_over` beside
        // a numeric exposure is "over no area", beside a null one "unknown".
        // Rounded here, not in `score_cells`: it is a scoring input, and the
        // ranking must see the unrounded value it always has.
        props.insert(
            "impact_exposure".into(),
            i.map_or(PropertyValue::Null, |i| {
                PropertyValue::Float(round_to(i.exposure, SIGNIFICANCE_DECIMALS))
            }),
        );
    }
    // Beam geometry (#642). Same tri-state as the impact group: absent when
    // no radar source is wired; every key null when the source advertised
    // no sites this generation; inside coverage the beam fields are numbers,
    // outside it they are null and `in_radar_coverage` says why.
    if radar {
        let r = t.radar.as_ref();
        let opt_s = |v: Option<&String>| {
            v.map(|s| PropertyValue::String(s.clone()))
                .unwrap_or(PropertyValue::Null)
        };
        let opt_f = |v: Option<f64>| v.map(PropertyValue::Float).unwrap_or(PropertyValue::Null);
        props.insert(
            "nearest_radar_id".into(),
            opt_s(r.map(|r| &r.nearest_radar_id)),
        );
        props.insert(
            "nearest_radar_name".into(),
            opt_s(r.and_then(|r| r.nearest_radar_name.as_ref())),
        );
        props.insert(
            "nearest_radar_distance_km".into(),
            opt_f(r.map(|r| r.nearest_radar_distance_km)),
        );
        props.insert(
            "in_radar_coverage".into(),
            r.and_then(|r| r.in_radar_coverage)
                .map(PropertyValue::Bool)
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "beam_height_m".into(),
            opt_f(r.and_then(|r| r.beam_height_m)),
        );
        props.insert(
            "beam_elevation_deg".into(),
            opt_f(r.and_then(|r| r.beam_elevation_deg)),
        );
    }
    // Lifecycle as DATA, not field modification: three gate runs showed
    // tendency extrapolation loses to pure advection (#546), but the
    // measured trend is still valuable client-side ("intensifying" /
    // "weakening" badges).
    props.insert(
        "volume_trend".into(),
        t.trend
            .map(|v| PropertyValue::String(v.as_str().into()))
            .unwrap_or(PropertyValue::Null),
    );
    props.insert(
        "intensity_trend_dbz_min".into(),
        t.intensity_trend_dbz_min
            .map(PropertyValue::Float)
            .unwrap_or(PropertyValue::Null),
    );
    // Flash properties exist only when a lightning source is wired —
    // absent means "not measured", null means "join skipped this
    // generation" (source error), values mean measured (0 = quiet cell).
    if lightning {
        props.insert(
            "lightning_coverage".into(),
            t.lightning_coverage
                .map(PropertyValue::Bool)
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "flash_count".into(),
            t.lightning
                .map(|l| PropertyValue::Integer(i64::from(l.flash_count)))
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "flash_rate_per_min".into(),
            t.lightning
                .and_then(|l| l.flash_rate_per_min)
                .map(PropertyValue::Float)
                .unwrap_or(PropertyValue::Null),
        );
        for (key, value) in [
            ("cg_count", t.lightning.and_then(|l| l.cg_count)),
            ("ic_count", t.lightning.and_then(|l| l.ic_count)),
            // The denominator behind positive_cg_fraction. Served so a
            // consumer can weigh "3 of 4" against "300 of 400".
            (
                "cg_polarity_known",
                t.lightning.and_then(|l| l.cg_polarity_known),
            ),
        ] {
            props.insert(
                key.into(),
                value
                    .map(|v| PropertyValue::Integer(i64::from(v)))
                    .unwrap_or(PropertyValue::Null),
            );
        }
        props.insert(
            "positive_cg_fraction".into(),
            t.lightning
                .and_then(|l| l.positive_cg_fraction)
                .map(PropertyValue::Float)
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "flash_density_per_km2".into(),
            // Null for a zero-area cell too: a density over no area is
            // undefined, not a measured zero.
            t.lightning
                .and_then(|l| l.flash_density_per_km2)
                .map(PropertyValue::Float)
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "jump_sigma".into(),
            // Null covers both "no source this generation" and "no baseline
            // yet" — in either case the magnitude is unknown, not zero.
            t.lightning
                .and_then(|l| l.jump_sigma)
                .map(PropertyValue::Float)
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "first_flash".into(),
            t.lightning
                .and_then(|l| l.first_flash)
                .map(|ts| {
                    PropertyValue::String(ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                })
                .unwrap_or(PropertyValue::Null),
        );
        props.insert(
            "lightning_jump".into(),
            // Same tri-state as the counts: a skipped join is "unknown",
            // not "no jump" — the lightning group doubles as the
            // joined-this-generation marker.
            t.lightning
                .and_then(|l| l.jump)
                .map(PropertyValue::Bool)
                .unwrap_or(PropertyValue::Null),
        );
    }
    (
        lon,
        lat,
        Feature {
            id: t.id.to_string(),
            geometry: Arc::new(Geometry::Point { x: lon, y: lat }),
            properties: Arc::new(props),
            related: Vec::new(),
        },
    )
}

// ---------------------------------------------------------------------------
// EdrEngine: the motion field as a data product (#661)
// ---------------------------------------------------------------------------

/// Parameter metadata for the served motion field, from the one static
/// table in `motion_grid` (see `PARAM_SPECS` for why the labels say
/// "precipitation motion"): built once, shared by every nowcast collection
/// (#1500).
static MOTION_PARAMETER_DESCRIPTIONS: LazyLock<Arc<ParameterDescriptions>> = LazyLock::new(|| {
    Arc::new(
        PARAM_SPECS
            .iter()
            .map(|p| (p.name.to_string(), describe_motion_param(p)))
            .collect(),
    )
});

fn describe_motion_param(p: &motion_grid::ParamSpec) -> ParameterDescription {
    ParameterDescription {
        label: p.label.into(),
        unit: p.unit.into(),
        observed_property: p.observed_property.into(),
        standard_name: None,
    }
}

impl NowcastEngine {
    /// Generation selection for the EDR motion product. `reference_time`
    /// (an instance pin) wins: it must name a retained generation
    /// (`ReferenceTimeNotFound` otherwise), and because the product has
    /// exactly ONE valid time — the anchor — a `datetime` that excludes the
    /// anchor has no data. Without a pin, `datetime` picks the NEWEST
    /// generation anchored INSIDE the interval — the same rule
    /// `get_features` applies to cell snapshots (#548), so a client
    /// animating source frames gets cells and motion from the same anchor.
    /// Neither ⇒ latest. A window holding no anchor is `LocationNotFound`
    /// (404), the "no step in the window" a `datetime` list skips: any
    /// other error fails the whole list (#968, #1500).
    fn select_motion_generation(
        state: &NowcastState,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<Arc<Generation>, DataServerError> {
        if let Some(rt) = reference_time {
            let generation = Self::generation_by_instance(state, rt).ok_or_else(|| {
                DataServerError::ReferenceTimeNotFound(format!(
                    "no retained nowcast generation with reference time {}",
                    rt.to_rfc3339()
                ))
            })?;
            if let Some((start, end)) = datetime {
                let anchor = generation.reference_time;
                if anchor < start || anchor > end {
                    return Err(DataServerError::LocationNotFound(format!(
                        "instance {} is valid only at that instant, outside the requested {} / {}",
                        format_instance_id(anchor),
                        start.to_rfc3339(),
                        end.to_rfc3339()
                    )));
                }
            }
            return Ok(generation);
        }
        if let Some((start, end)) = datetime {
            if start > end {
                // `BTreeMap::range` panics on an inverted range; the API layer
                // normally rejects these, but the engine must not trust it.
                return Err(DataServerError::InvalidDatetime(format!(
                    "interval start {} is after end {}",
                    start.to_rfc3339(),
                    end.to_rfc3339()
                )));
            }
        }
        let picked = match datetime {
            None => state.generations.iter().next_back(),
            Some((start, end)) => state.generations.range(start..=end).next_back(),
        };
        picked
            .map(|(_, g)| g.clone())
            .ok_or_else(|| match datetime {
                None => DataServerError::ReferenceTimeNotFound(
                    "no nowcast generation available yet".to_string(),
                ),
                Some((start, end)) => DataServerError::LocationNotFound(format!(
                    "no nowcast generation anchored inside {} / {}",
                    start.to_rfc3339(),
                    end.to_rfc3339()
                )),
            })
    }

    /// Instance lookup: exact, then to the minute. The EDR instance id
    /// (`ds_core::instances::format_instance_id`) is exact since #947, but
    /// the compact id served before it is minute-precision: without the
    /// fallback, a link to a generation anchored on a source frame with a
    /// seconds component would no longer resolve.
    fn generation_by_instance(state: &NowcastState, rt: DateTime<Utc>) -> Option<Arc<Generation>> {
        if let Some(g) = state.generations.get(&rt) {
            return Some(g.clone());
        }
        let minute = rt.timestamp().div_euclid(60);
        state
            .generations
            .iter()
            .find(|(k, _)| k.timestamp().div_euclid(60) == minute)
            .map(|(_, g)| g.clone())
    }
}

impl EdrEngine for NowcastEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }

    /// Every retained generation is an instance, exactly as WMS advertises
    /// them via `reference_times` — one run list, two APIs. The instance's
    /// valid times describe THIS product, though: the motion field is valid
    /// at the anchor only, not at the forecast leads the WMS layer renders.
    fn get_instances(&self) -> Vec<RunInfo> {
        let state = self.state.load();
        build_instances(&state.generations, |rt, _| vec![*rt])
    }

    fn has_instances(&self) -> bool {
        !self.state.load().generations.is_empty()
    }

    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        self.state.load().generations.keys().copied().collect()
    }

    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        self.state.load().generations.keys().next_back().copied()
    }

    fn find_instance(&self, reference_time: DateTime<Utc>) -> Option<RunInfo> {
        let state = self.state.load();
        Self::generation_by_instance(&state, reference_time).map(|g| RunInfo {
            reference_time: g.reference_time,
            valid_times: vec![g.reference_time],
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
            "Location queries are not supported by nowcast collections".into(),
        ))
    }

    fn get_parameters(&self) -> Vec<String> {
        PARAM_SPECS.iter().map(|p| p.name.to_string()).collect()
    }

    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        Arc::clone(&MOTION_PARAMETER_DESCRIPTIONS)
    }

    /// The motion field is an analysis product: one per generation, valid
    /// at the anchor. The extent spans the retained generations, not the
    /// forecast leads (those are the WMS layer's business).
    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let state = self.state.load();
        let first = state.generations.keys().next()?;
        let last = state.generations.keys().next_back()?;
        Some((*first, *last))
    }

    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        let state = self.state.load();
        if state.generations.is_empty() {
            return None;
        }
        Some(state.generations.keys().copied().collect())
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.state.load().info.spatial_extent
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec!["area".to_string(), "radius".to_string()]
    }

    /// A tracked cell as an EDR item (#970): the radius query over the
    /// motion field centred on it, as wide as the cell (its `area_km2` as a
    /// disc), at the frame the cell was `observed` in. A circle narrower than
    /// a motion block still answers: the area mask then keeps the block
    /// nearest its vertices (#671), so no floor is needed.
    fn item_radius(&self, feature: &Feature) -> Option<ItemRadius> {
        let &PropertyValue::Float(area_km2) = feature.properties.get("area_km2")? else {
            return None;
        };
        let datetime = match feature.properties.get("observed") {
            Some(PropertyValue::String(observed)) => DateTime::parse_from_rfc3339(observed)
                .ok()
                .map(|t| t.with_timezone(&Utc)),
            _ => None,
        };
        (area_km2 > 0.0).then(|| ItemRadius {
            within_km: (area_km2 / std::f64::consts::PI).sqrt(),
            datetime,
        })
    }

    /// The block-centre motion field inside the query polygon's bbox as a
    /// CoverageJSON `Grid` (`[t, y, x]`, one `t` = the generation anchor).
    /// The same shape a GRIB `10u`/`10v` area query returns, so one particle
    /// renderer consumes either.
    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let polygon = ds_core::feature::parse_area_coords(coords)?;
        let bbox = polygon.bbox;

        let names: Vec<&'static str> = PARAM_SPECS.iter().map(|p| p.name).collect();
        let wanted: Vec<&'static motion_grid::ParamSpec> =
            ds_core::edr_engine::select_parameters(parameters, &names)?
                .into_iter()
                .filter_map(param_spec)
                .collect();

        let state = self.state.load();
        let generation = Self::select_motion_generation(&state, datetime, reference_time)?;
        let geom = &generation.geom;
        let spec = GridSpec {
            west: geom.west,
            north: geom.north,
            dlon: (geom.east - geom.west) / geom.width as f64,
            dlat: (geom.north - geom.south) / geom.height as f64,
            width: geom.width,
            height: geom.height,
        };
        let grid = motion_grid::motion_grid(
            &generation.field,
            &spec,
            generation.interval_secs,
            [bbox.west, bbox.south, bbox.east, bbox.north],
        )
        .map_err(|why| {
            no_motion_grid(
                why,
                generation.reference_time,
                &generation.field,
                generation.interval_secs,
            )
        })?;

        // Blocks outside the area are null, per `QueryPolygon::mask_cells`:
        // a rectangle keeps the blocks whose footprint meets it (#966),
        // any other polygon the blocks centred inside it, with the vertex
        // fallback (#671). `MotionGrid` is row-major over y × x.
        ds_core::feature::check_mask_budget(grid.x.len() * grid.y.len(), &polygon)?;
        let mask = polygon.mask_cells(&grid.x, &grid.y);
        // The padding blocks the mask may keep do not count: the polygon
        // itself must reach the grid (#809).
        let extent = [geom.west, geom.south, geom.east, geom.north];
        ds_core::footprint::require_polygon(
            &polygon,
            Some(extent),
            std::iter::empty(),
            |lon, lat| {
                (geom.west..=geom.east).contains(&lon) && (geom.south..=geom.north).contains(&lat)
            },
        )?;

        let mut param_descs = HashMap::new();
        let mut ranges = HashMap::new();
        let shape = vec![1, grid.y.len(), grid.x.len()];
        let axis_names = vec!["t".to_string(), "y".to_string(), "x".to_string()];
        for spec in wanted {
            let values: &[f64] = match spec.name {
                PARAM_U => &grid.u,
                PARAM_V => &grid.v,
                PARAM_QUALITY => &grid.quality,
                other => unreachable!("PARAM_SPECS entry without a range: {other}"),
            };
            param_descs.insert(spec.name.to_string(), describe_motion_param(spec));
            ranges.insert(
                spec.name.to_string(),
                NdArray {
                    shape: shape.clone(),
                    axis_names: axis_names.clone(),
                    // 2 decimals of m/s is well inside the estimator's noise
                    // and keeps the document small (#661: ~3k vectors).
                    values: values
                        .iter()
                        .zip(&mask)
                        .map(|(&v, &inside)| inside.then(|| round_to(v, 2)))
                        .collect(),
                    precision: ValuePrecision::F64,
                },
            );
        }

        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::Grid {
                x: grid.x.iter().map(|&v| round_to(v, 5)).collect(),
                y: grid.y.iter().map(|&v| round_to(v, 5)).collect(),
                t: Some(vec![generation.reference_time]),
                z: None,
                coarsened: None,
            },
            parameters: param_descs,
            ranges,
        }))
    }
}

/// The error for an area the motion field cannot answer. Off the grid is no
/// data there, a 404 as on the other gridded engines, never a 400 that
/// would fail a `datetime` list. A degenerate field is the engine's fault:
/// an internal error (a logged, generic 500), never a "no data" a list
/// skips without a word.
fn no_motion_grid(
    why: motion_grid::NoMotionGrid,
    anchor: DateTime<Utc>,
    field: &MotionField,
    interval_secs: f64,
) -> DataServerError {
    match why {
        motion_grid::NoMotionGrid::OffGrid => DataServerError::LocationNotFound(
            "The polygon lies outside the motion field grid".to_string(),
        ),
        motion_grid::NoMotionGrid::Degenerate => DataServerError::Engine(format!(
            "nowcast generation {} has no usable motion field ({}×{} blocks over {interval_secs} s)",
            format_instance_id(anchor),
            field.bw,
            field.bh,
        )),
    }
}

/// The retained snapshot a `datetime` selects: the NEWEST whose analysis
/// instant falls inside the interval; none ⇒ the latest. Shared by
/// `get_features` and `get_feature_at`, so a frame query and a by-id lookup
/// for the same interval cannot resolve to different frames.
fn select_snapshot<'a>(
    history: &'a [CellSnapshot],
    datetime: Option<&DatetimeInterval>,
) -> Option<&'a CellSnapshot> {
    match datetime {
        None => history.last(),
        Some(dt) => history.iter().rev().find(|s| {
            dt.start.is_none_or(|st| s.anchor >= st) && dt.end.is_none_or(|e| s.anchor <= e)
        }),
    }
}

impl NowcastEngine {
    /// One track of `snapshot` as a feature, without building the rest of
    /// the frame. Shared by `get_feature` and `get_feature_at`.
    fn snapshot_feature(
        &self,
        snapshot: Option<&CellSnapshot>,
        feature_id: &str,
    ) -> Result<Feature, DataServerError> {
        let not_found = || DataServerError::FeatureNotFound(feature_id.to_string());
        let snapshot = snapshot.ok_or_else(not_found)?;
        let id: u64 = feature_id.parse().map_err(|_| not_found())?;
        let track = snapshot
            .cells
            .iter()
            .find(|t| t.facts.id == id)
            .ok_or_else(not_found)?;
        Ok(cell_feature(
            track,
            self.lightning_configured,
            self.impact_configured,
            self.radar_configured,
        )
        .2)
    }
}

/// A tracked cell's label from its feature properties (see
/// [`FeatureEngine::label`]); `None` when it carries none of them.
fn cell_label(properties: &HashMap<String, PropertyValue>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(PropertyValue::Integer(rank)) = properties.get("significance_rank") {
        parts.push(format!("Rank {rank}"));
    }
    if let Some(severity) = properties.get("severity").and_then(PropertyValue::as_str) {
        parts.push(severity.replace('_', " "));
    }
    if let Some(dbz) = properties.get("max_dbz").and_then(PropertyValue::as_f64) {
        parts.push(format!("max {} dBZ", ds_core::html::display_number(dbz, 1)));
    }
    if properties.get("likely_clutter") == Some(&PropertyValue::Bool(true)) {
        parts.push("likely clutter".into());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

impl FeatureEngine for NowcastEngine {
    fn filterables(&self) -> ds_core::feature::FilterableProperties {
        self.filterables.clone()
    }

    /// Tracked cells as Point features (#544/#548). With no `datetime`,
    /// the latest snapshot is served; `datetime` selects the NEWEST retained
    /// snapshot whose analysis instant falls inside the interval (history
    /// spans ~4 h), so an animating client can query the exact situation
    /// for each frame it shows. Outside the retained range ⇒ 0 features.
    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        let state = self.state.load();
        let empty = || {
            Ok(FeaturePage {
                features: Vec::new(),
                number_matched: Some(0),
                number_returned: 0,
                next_offset: None,
                next_cursor: None,
            })
        };
        let Some(snapshot) = select_snapshot(&state.cell_history, query.datetime.as_ref()) else {
            return empty();
        };
        let filters = ds_core::feature::PropertyFilters::new(&query.property_filters);
        let mut matched: Vec<Feature> = snapshot
            .cells
            .iter()
            .filter_map(|t| {
                let (lon, lat, feature) = cell_feature(
                    t,
                    self.lightning_configured,
                    self.impact_configured,
                    self.radar_configured,
                );
                if let Some(b) = &query.bbox {
                    if !b.contains(lon, lat) {
                        return None;
                    }
                }
                filters.matches_feature(&feature).then_some(feature)
            })
            .collect();
        // BEFORE paging: slicing first and sorting the slice would return the
        // wrong rows entirely, which is the failure this whole parameter
        // exists to make impossible.
        ds_core::feature::sort_features(&mut matched, &query.sortby);
        let number_matched = matched.len();
        let page: Vec<Feature> = matched
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect();
        let number_returned = page.len();
        let next_offset = (query.offset + number_returned < number_matched)
            .then(|| query.offset + number_returned);
        Ok(FeaturePage {
            features: page,
            number_matched: Some(number_matched),
            number_returned,
            next_offset,
            next_cursor: None,
        })
    }

    /// Sortable cell properties (#605), resolved per instance — see
    /// `recompute_sortables`. A borrow of the stored list, so this stays a
    /// cheap per-request accessor.
    ///
    /// `severity` is deliberately ABSENT: as a string it orders
    /// `moderate < severe < very_severe < weak`, which looks almost right and
    /// puts the weakest cells last. `significance` already incorporates it.
    fn sortables(&self) -> &[Sortable] {
        &self.sortables
    }

    /// The cell's rank, severity class and peak reflectivity, from its own
    /// properties (#1143): `Rank 2 · very severe · max 52 dBZ`. Each part is
    /// a value the cell carries, worded as data: the rank orders a heuristic
    /// significance and the class is this engine's, neither a warning.
    fn label(&self, feature: &Feature) -> Option<String> {
        cell_label(&feature.properties)
    }

    /// Significance first, then what it rests on (#1143).
    fn summary_properties(&self) -> &[&'static str] {
        &["significance", "severity", "max_dbz", "area_km2"]
    }

    /// O(1) from the snapshot — the default would build every feature just
    /// to count them, on every collection-metadata request.
    fn feature_count(&self) -> usize {
        self.state
            .load()
            .cell_history
            .last()
            .map(|s| s.cells.len())
            .unwrap_or(0)
    }

    /// By-id lookup serves the LATEST snapshot's version of the track
    /// (history is reachable via `get_feature_at`, or `get_features` +
    /// `datetime`).
    fn get_feature(&self, feature_id: &str) -> Result<Feature, DataServerError> {
        self.snapshot_feature(self.state.load().cell_history.last(), feature_id)
    }

    /// The track as it stood in the snapshot `datetime` selects (#646): one
    /// scan of that snapshot's tracks, one feature built — a history walk no
    /// longer materializes and pages whole frames to find one cell.
    fn get_feature_at(
        &self,
        feature_id: &str,
        datetime: &DatetimeInterval,
    ) -> Result<Feature, DataServerError> {
        let state = self.state.load();
        self.snapshot_feature(
            select_snapshot(&state.cell_history, Some(datetime)),
            feature_id,
        )
    }

    /// Bumps every generation, so any future consumer keying caches/ETags on
    /// the feature snapshot (e.g. MVT serving of tracked cells) invalidates
    /// correctly — cells are rebuilt per generation. Currently only the
    /// plain Features path is wired, which doesn't read this; overriding
    /// anyway removes the stale-tile trap before it can exist.
    fn data_version(&self) -> u64 {
        self.generations_total.load(Ordering::Relaxed)
    }

    fn spatial_extent(&self) -> Option<[f64; 4]> {
        self.state.load().info.spatial_extent
    }

    /// Span of the retained cell history (~4 h) — the datetime range an
    /// animating client can query snapshots for.
    fn temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let state = self.state.load();
        match (state.cell_history.first(), state.cell_history.last()) {
            (Some(first), Some(last)) => Some((first.anchor, last.anchor)),
            _ => None,
        }
    }

    /// Every retained snapshot's analysis instant, oldest first — quiet
    /// generations included, since a snapshot is pushed whatever its cell
    /// count. At most `CELL_HISTORY_SNAPSHOTS` instants.
    fn available_times(&self) -> Vec<DateTime<Utc>> {
        self.state
            .load()
            .cell_history
            .iter()
            .map(|s| s.anchor)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_core::cell_facts::{ImpactFacts, Severity};

    /// Whatever the spacing of the source's frames, a lead costs at most
    /// [`MAX_STEPS_PER_LEAD`] integration steps per pixel.
    #[test]
    fn motion_history_bounds_the_cost_of_a_lead() {
        let anchor: DateTime<Utc> = "2026-09-28T12:00:00Z".parse().unwrap();
        let step = Duration::minutes(5);
        for spacing in 1..=400 {
            let times: Vec<_> = (0..600)
                .rev()
                .map(|i| anchor - Duration::seconds(i * spacing))
                .collect();
            let (history, _) = motion_history(&times, 4, Some(step));
            assert_eq!(history.len(), 4, "every {spacing} s");
            assert_eq!(history[3], anchor);
            for pair in history.windows(2) {
                let interval = (pair[1] - pair[0]).num_seconds();
                let delta = (step.num_seconds() as f64 / interval as f64) as f32;
                let steps = (delta * SUBSTEPS as f32).ceil() as usize;
                assert!(steps <= MAX_STEPS_PER_LEAD, "{steps} every {spacing} s");
            }
            // Without a step the newest frames are taken as they are.
            assert_eq!(motion_history(&times, 4, None), (times[596..].to_vec(), 0));
        }

        let at = |secs: i64| anchor - Duration::seconds(secs);
        // A one-minute source under a longer step keeps every frame.
        let minutes = [at(180), at(120), at(60), anchor];
        assert_eq!(
            motion_history(&minutes, 4, Some(Duration::minutes(15))),
            (minutes.to_vec(), 0)
        );
        assert_eq!(
            motion_history(&[at(300), at(1), anchor], 4, Some(step)),
            (vec![at(300), anchor], 1)
        );
        assert_eq!(
            motion_history(&[at(1), anchor], 4, Some(step)),
            (vec![anchor], 1)
        );
    }

    fn facts() -> CellFactSheet {
        CellFactSheet {
            id: 7,
            observed: "2026-09-28T12:00:00Z".parse().unwrap(),
            lon: 24.9,
            lat: 60.2,
            severity: Severity::Severe,
            max_dbz: 52.0,
            area_km2: 30.0,
            age: 3,
            age_minutes: 15.0,
            speed_ms: Some(10.0),
            bearing_deg: Some(90.0),
            deviant_mover: Some(false),
            net_displacement_km: Some(9.0),
            path_straightness: Some(0.9),
            likely_clutter: false,
            trend: None,
            intensity_trend_dbz_min: None,
            lightning: None,
            lightning_coverage: None,
            volume: None,
            impact: None,
            radar: None,
            environment: Vec::new(),
        }
    }

    /// Serve `facts` with the given join groups wired: (lightning, impact,
    /// radar).
    fn served(facts: CellFactSheet, wired: (bool, bool, bool)) -> HashMap<String, PropertyValue> {
        let significance = WeightedScorer::new(DEFAULT_CELL_WEIGHTS)
            .rank_quantized(std::slice::from_ref(&facts), SIGNIFICANCE_DECIMALS);
        let cell = ScoredCell {
            facts,
            significance: significance.into_iter().next().unwrap(),
        };
        let (_, _, feature) = cell_feature(&cell, wired.0, wired.1, wired.2);
        feature.properties.as_ref().clone()
    }

    /// A polygon off the motion grid is no data there (a 404 a `datetime`
    /// list skips); a degenerate generation's field is an internal error,
    /// a generic 500, never "no data" (#1500).
    #[test]
    fn a_degenerate_motion_field_is_an_internal_error() {
        use ds_core::error::ErrorClass;
        let anchor: DateTime<Utc> = "2026-09-28T12:00:00Z".parse().unwrap();
        let field = MotionField {
            block: 8,
            bw: 0,
            bh: 2,
            u: Vec::new(),
            v: Vec::new(),
            measured: Vec::new(),
            matched: Vec::new(),
        };
        let off = no_motion_grid(motion_grid::NoMotionGrid::OffGrid, anchor, &field, 300.0);
        assert!(matches!(off, DataServerError::LocationNotFound(_)), "{off}");
        let fault = no_motion_grid(motion_grid::NoMotionGrid::Degenerate, anchor, &field, 300.0);
        assert_eq!(fault.class(), ErrorClass::Internal, "{fault}");
        assert!(
            fault.to_string().contains("2026-09-28T12:00:00Z"),
            "{fault}"
        );
        // Through the grid itself: the same field over any bbox.
        let spec = GridSpec {
            west: 0.0,
            north: 60.0,
            dlon: 0.1,
            dlat: 0.1,
            width: 16,
            height: 16,
        };
        let why = motion_grid::motion_grid(&field, &spec, 300.0, [0.0, 58.0, 1.0, 60.0])
            .err()
            .unwrap();
        assert_eq!(
            no_motion_grid(why, anchor, &field, 300.0).class(),
            ErrorClass::Internal
        );
    }

    /// #1143: a cell is labelled by its rank, severity class and peak
    /// reflectivity, the values it carries; a likely-clutter echo says so.
    #[test]
    fn cells_are_labelled_from_their_own_values() {
        let mut f = facts();
        f.max_dbz = 52.0;
        f.severity = Severity::VerySevere;
        assert_eq!(
            cell_label(&served(f, (false, false, false))).as_deref(),
            Some("Rank 1 · very severe · max 52 dBZ")
        );
        let mut clutter = facts();
        clutter.max_dbz = 41.5;
        clutter.likely_clutter = true;
        let label = cell_label(&served(clutter, (false, false, false))).unwrap();
        assert!(label.ends_with("max 41.5 dBZ · likely clutter"), "{label}");
        assert_eq!(cell_label(&HashMap::new()), None);
    }

    #[test]
    fn a_zero_area_cell_has_no_flash_density() {
        // #650: this used to serve 0.0 — a measured-quiet claim about a
        // quantity that is undefined for a cell with no footprint.
        assert_eq!(flash_density(4, 0.0), None);
        assert_eq!(flash_density(4, 8.0), Some(0.5));
        assert_eq!(
            flash_density(0, 8.0),
            Some(0.0),
            "no flashes is a real zero"
        );
    }

    #[test]
    fn unmeasured_flash_numbers_serve_as_null_not_zero() {
        let mut f = facts();
        f.lightning_coverage = Some(true);
        f.lightning = Some(LightningFacts {
            flash_count: 3,
            flash_rate_per_min: None,
            flash_density_per_km2: None,
            jump: None,
            jump_sigma: None,
            cg_count: None,
            ic_count: None,
            cg_polarity_known: None,
            positive_cg_fraction: None,
            first_flash: None,
        });
        let p = served(f, (true, false, false));
        assert_eq!(p.get("flash_count"), Some(&PropertyValue::Integer(3)));
        assert_eq!(p.get("flash_rate_per_min"), Some(&PropertyValue::Null));
        assert_eq!(p.get("flash_density_per_km2"), Some(&PropertyValue::Null));
    }

    #[test]
    fn every_join_group_encodes_a_skipped_join_the_same_way() {
        // #650: a skipped impact join dropped its keys while a skipped
        // lightning or radar join nulled them. Wired + skipped = present and
        // null for all three; unwired = absent for all three.
        let keys = [
            "flash_count",
            "flash_rate_per_min",
            "lightning_jump",
            "impact_over",
            "impact_approaching",
            "impact_boundary_eta_minutes",
            "impact_eta_minutes",
            "impact_exposure",
            "nearest_radar_id",
            "beam_height_m",
        ];
        let skipped = served(facts(), (true, true, true));
        for key in keys {
            assert_eq!(skipped.get(key), Some(&PropertyValue::Null), "{key}");
        }
        let unwired = served(facts(), (false, false, false));
        for key in keys {
            assert!(!unwired.contains_key(key), "{key}");
        }
    }

    /// #622: the time to the next area's edge is served under a name that
    /// says so, and under its first name with the same value.
    #[test]
    fn the_impact_eta_is_served_as_a_boundary_time() {
        let mut f = facts();
        f.impact = Some(ds_core::cell_facts::ImpactFacts {
            over: Some("Padasjoki".into()),
            approaching: Some("Hämeenlinna".into()),
            eta_minutes: Some(2.0),
            exposure: 0.5,
        });
        let p = served(f, (false, true, false));
        for key in ["impact_boundary_eta_minutes", "impact_eta_minutes"] {
            assert_eq!(p.get(key), Some(&PropertyValue::Float(2.0)), "{key}");
        }
    }

    #[test]
    fn a_joined_impact_serves_its_exposure_even_over_nothing() {
        let mut f = facts();
        f.impact = Some(ImpactFacts {
            over: None,
            approaching: None,
            eta_minutes: None,
            exposure: 0.0,
        });
        let p = served(f.clone(), (false, true, false));
        assert_eq!(p.get("impact_over"), Some(&PropertyValue::Null));
        assert_eq!(
            p.get("impact_exposure"),
            Some(&PropertyValue::Float(0.0)),
            "a number marks the join as run: over nothing, not unknown"
        );
        f.impact = Some(ImpactFacts {
            over: Some("Bigtown".into()),
            approaching: None,
            eta_minutes: None,
            exposure: 0.123456,
        });
        let p = served(f, (false, true, false));
        assert_eq!(
            p.get("impact_exposure"),
            Some(&PropertyValue::Float(0.1235))
        );
    }

    #[test]
    fn contributions_are_signed_sum_to_the_score_and_lead_the_reasons() {
        let mut f = facts();
        f.likely_clutter = true;
        f.impact = Some(ImpactFacts {
            over: Some("Bigtown".into()),
            approaching: None,
            eta_minutes: None,
            exposure: 0.8,
        });
        let p = served(f, (false, true, false));
        let Some(PropertyValue::List(entries)) = p.get("significance_contributions") else {
            panic!("contributions must be a list: {p:?}");
        };
        let pairs: Vec<(String, f64)> = entries
            .iter()
            .map(|e| match e {
                PropertyValue::Object(fields) => match fields.as_slice() {
                    [(t, PropertyValue::String(term)), (v, PropertyValue::Float(value))]
                        if t == "term" && v == "value" =>
                    {
                        (term.clone(), *value)
                    }
                    other => panic!("expected {{term, value}}, got {other:?}"),
                },
                other => panic!("expected a record, got {other:?}"),
            })
            .collect();
        let clutter = pairs
            .iter()
            .find(|(t, _)| t == "clutter")
            .expect("the clutter discount is served");
        assert!(clutter.1 < 0.0, "a demotion is negative: {pairs:?}");
        assert!(pairs.iter().all(|(_, v)| *v != 0.0), "no zero entries");

        let Some(PropertyValue::Float(score)) = p.get("significance") else {
            panic!("missing significance");
        };
        let sum: f64 = pairs.iter().map(|(_, v)| v).sum();
        assert!(
            (sum - score).abs() < 1e-3,
            "contributions {sum} must add up to the score {score}"
        );

        let Some(PropertyValue::List(reasons)) = p.get("significance_reasons") else {
            panic!("missing reasons");
        };
        let leading: Vec<PropertyValue> = pairs
            .iter()
            .take(3)
            .map(|(t, _)| PropertyValue::String(t.clone()))
            .collect();
        assert_eq!(reasons, &leading, "reasons are the leading contributions");
    }

    #[test]
    fn age_minutes_is_served_next_to_track_age() {
        let p = served(facts(), (false, false, false));
        assert_eq!(p.get("track_age"), Some(&PropertyValue::Integer(3)));
        assert_eq!(p.get("age_minutes"), Some(&PropertyValue::Float(15.0)));
    }
}
