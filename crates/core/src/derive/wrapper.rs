//! [`Derived`]: serves a [`Plan`]'s parameters over any engine's
//! `MapEngine` + `EdrEngine`, the way a nowcast wraps its source.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chrono::{DateTime, Utc};

use super::{DerivationLog, Derivations, DerivedParameter, Outcome, Plan};
use crate::cube::CubeResolution;
use crate::edr_engine::{EdrEngine, ItemRadius, LocationFilter, TrajectoryShape};
use crate::error::DataServerError;
use crate::feature::{AreaShare, Bbox, DatetimeInterval, Feature, MAX_AREA_VALUES};
use crate::feature_pick::{FeaturePick, PickedFeatures};
use crate::geo::Convergence;
use crate::instances::RunInfo;
use crate::map_engine::{
    CompositeDef, LayerOverlay, MapEngine, OutputCrs, ParameterInfo, RasterInfo, RasterTile,
    RasterValues,
};
use crate::model::{
    CoverageResponse, DomainDescription, LocationSnapshot, NdArray, ParameterDescription,
    ParameterDescriptions, QueryResult,
};
use crate::vertical::{VerticalDimension, VerticalKind};
use crate::wind::{OutcomeLog, WindFacts, WindSource};

type Times = Arc<[DateTime<Utc>]>;
type Datetime = Option<(DateTime<Utc>, DateTime<Utc>)>;
type OutcomeKey = (&'static str, String, String);
/// A derived parameter's inputs have no level in common.
struct NoSharedLevel;
/// The valid time and model run a frame is rendered at.
type TimeAndRun = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// An engine with parameters derived from its own (wind speed and direction
/// from u/v components, #897; geopotential height from geopotential, #948;
/// relative humidity and dew point from their ingredients, #898).
/// Every `MapEngine` and `EdrEngine` method delegates to the wrapped
/// engine; the derived parameters are added on top:
///
/// - **Map APIs**: the derived parameters a palette can draw
///   ([`super::Formula::on_map`]: wind speed, geopotential height, relative
///   humidity, dew point), as extra `RasterInfo::parameters`. A derived
///   tile is its input tiles of the same request (bbox, size, time, z,
///   run), combined per pixel: no second projection, and the engine's own
///   sampling. The level is first resolved, `z` or the default, to the
///   one the engine draws the first input at
///   ([`MapEngine::resolve_elevation`]), or where another input lacks it
///   to the nearest level every input has, and every input is drawn at
///   that one level, never each at a nearest level of its own (#1477).
///   Inputs with no level in common are no data without a `z`, and have no
///   level to draw for one. A formula that reads the level's pressure
///   ([`super::Formula::reads_level_pressure`]) takes the isobaric level
///   the engine draws its first input at ([`MapEngine::resolve_elevation`]).
/// - **EDR**: every derived parameter in `parameter_names` and every
///   query; the wrapped engine's 400 for an unknown `parameter-name` lists
///   them too (`relist`, #1500). The inputs are queried in place of the
///   derived names and
///   combined per value; inputs the client did not ask for are dropped
///   again. The response, derived values included, must fit the shared
///   value budget ([`MAX_AREA_VALUES`]); it is counted before anything is
///   derived. An engine that fits an area grid to that budget leaves room
///   for the derived ranges, and one refusing a position response before it
///   reads counts the response's ranges, not the inputs only the derivation
///   asked for ([`AreaShare::derived`], #1436, #1500). A
///   formula that reads the level's pressure takes each value's level from
///   the coverage's `z`.
///
/// Time, run and content resolve as the inputs do (root `CLAUDE.md`,
/// adding-an-engine step 7). A parameter derived from one input resolves
/// exactly as that input does. One derived from several has the
/// intersection of their time axes, and its cache-key time is
/// `resolve_parameters_time` over them, so a cached tile never names a
/// timestep that was not rendered (#507/#521).
///
/// Every capability accessor stays O(1) (Critical Rule 10): the plan is
/// rebuilt only when the source's [`WindFacts`] snapshot changes, and the
/// extended `RasterInfo` and parameter descriptions only when the plan or
/// the engine's snapshot does.
pub struct Derived {
    collection_id: String,
    map: Arc<dyn MapEngine>,
    edr: Arc<dyn EdrEngine>,
    source: Arc<dyn WindSource>,
    derive: Derivations,
    log: DerivationLog,
    plan: RwLock<Option<(Arc<WindFacts>, Arc<Plan>)>>,
    raster: RwLock<Option<RasterSnapshot>>,
    descriptions: RwLock<Option<DescriptionSnapshot>>,
    axes: RwLock<HashMap<String, AxisSnapshot>>,
    logged: Mutex<HashMap<OutcomeKey, Outcome>>,
}

struct RasterSnapshot {
    inner: Arc<RasterInfo>,
    plan: Arc<Plan>,
    info: Arc<RasterInfo>,
}

/// The engine's parameter descriptions with the derived ones added, and
/// the snapshots they were built from (#1500).
struct DescriptionSnapshot {
    inner: Arc<ParameterDescriptions>,
    plan: Arc<Plan>,
    descriptions: Arc<ParameterDescriptions>,
}

struct AxisSnapshot {
    inputs: Vec<Times>,
    common: Times,
}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

fn lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

impl Derived {
    /// Wrap `engine` for wind only (#897), reporting each u/v pair's
    /// outcome to `log`. The server registers through [`Derived::with`],
    /// which takes the collection's derivations.
    pub fn new<E>(collection_id: impl Into<String>, engine: Arc<E>, log: OutcomeLog) -> Self
    where
        E: MapEngine + EdrEngine + WindSource + 'static,
    {
        let log: DerivationLog = Arc::new(move |id: &str, outcome: &Outcome| {
            if let Outcome::Wind(pair) = outcome {
                log(id, pair);
            }
        });
        Self::with(collection_id, engine, Derivations::WIND, log)
    }

    /// Wrap `engine` for the derivations `derive` turns on, plan them and
    /// report each candidate's outcome.
    pub fn with<E>(
        collection_id: impl Into<String>,
        engine: Arc<E>,
        derive: Derivations,
        log: DerivationLog,
    ) -> Self
    where
        E: MapEngine + EdrEngine + WindSource + 'static,
    {
        let wrapper = Self {
            collection_id: collection_id.into(),
            map: engine.clone(),
            edr: engine.clone(),
            source: engine,
            derive,
            log,
            plan: RwLock::new(None),
            raster: RwLock::new(None),
            descriptions: RwLock::new(None),
            axes: RwLock::new(HashMap::new()),
            logged: Mutex::new(HashMap::new()),
        };
        wrapper.plan();
        wrapper
    }

    /// The collection this wrapper serves.
    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// The plan for the source's current snapshot.
    pub fn plan(&self) -> Arc<Plan> {
        let facts = self.source.wind_facts();
        if let Some((cached, plan)) = &*read(&self.plan) {
            if Arc::ptr_eq(cached, &facts) {
                return plan.clone();
            }
        }
        let plan = Arc::new(Plan::build(&facts, self.derive));
        self.report(&plan);
        *write(&self.plan) = Some((facts, plan.clone()));
        plan
    }

    fn report(&self, plan: &Plan) {
        let mut logged = lock(&self.logged);
        for outcome in &plan.outcomes {
            let (kind, a, b) = outcome.key();
            let key = (kind, a.to_string(), b.to_string());
            if logged.get(&key) != Some(outcome) {
                (self.log)(&self.collection_id, outcome);
                logged.insert(key, outcome.clone());
            }
        }
    }

    /// A derived tile: its input tiles of the request, combined per pixel.
    /// Each input but the last is converted as it arrives, so a boxed `F64`
    /// input is never held twice.
    #[allow(clippy::too_many_arguments)] // mirrors get_raster_tile
    fn derived_tile(
        &self,
        d: &DerivedParameter,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        output_crs: &OutputCrs,
        z: Option<f64>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let names: Vec<&str> = d.inputs.iter().map(String::as_str).collect();
        let (time, reference_time) = self.input_frame(d, &names, time, reference_time)?;
        let pixels = width as usize * height as usize;
        let z = match self.input_level(&names, z, time, reference_time) {
            Ok(level) => level,
            // No level holds the quantity, so the layer is empty: not a
            // failure, and `content_version_for` moves with the catalog, so
            // a level arriving later is not hidden by a cached empty tile.
            Err(NoSharedLevel) if z.is_none() => {
                return Ok(RasterTile {
                    width,
                    height,
                    values: RasterValues::F32 {
                        data: vec![f32::NAN; pixels],
                        nodata: None,
                    },
                });
            }
            Err(NoSharedLevel) => {
                return Err(DataServerError::InvalidParameter(format!(
                    "'{}' has no level to draw: {} have no level in common",
                    d.name,
                    DerivedParameter::quoted(&d.inputs)
                )));
            }
        };
        // The pressure of the level the inputs are drawn at, in Pa.
        let pressure = if d.formula.reads_level_pressure() {
            Some(self.level_pressure(d, names[0], z, time, reference_time)?)
        } else {
            None
        };
        let input = |name: &str| {
            let tile = self.map.get_raster_tile(
                bbox,
                width,
                height,
                time,
                output_crs,
                Some(name),
                z,
                reference_time,
            )?;
            if tile.width != width || tile.height != height || tile.values.len() != pixels {
                return Err(DataServerError::Engine(format!(
                    "{} '{name}' returned a {}×{} tile for a {width}×{height} request",
                    d.formula.input_noun(),
                    tile.width,
                    tile.height
                )));
            }
            Ok(tile)
        };
        let Some((&last, first)) = names.split_last() else {
            return Err(DataServerError::Engine(format!(
                "'{}' is derived from no parameter",
                d.name
            )));
        };
        let mut converted: Vec<Vec<f64>> = Vec::with_capacity(first.len());
        for &name in first {
            let tile = input(name)?;
            converted.push(
                tile.values
                    .iter_values()
                    .map(|value| value.unwrap_or(f64::NAN))
                    .collect(),
            );
            crate::deadline::check()?;
        }
        let last = input(last)?;
        let mut samples: Vec<Option<f64>> = Vec::with_capacity(names.len());
        let data = last
            .values
            .iter_values()
            .enumerate()
            .map(|(i, value)| {
                samples.clear();
                samples.extend(converted.iter().map(|values| Some(values[i])));
                samples.push(value);
                if pressure.is_some() {
                    samples.push(pressure);
                }
                d.value(&samples).map_or(f32::NAN, |value| value as f32)
            })
            .collect();
        Ok(RasterTile {
            width,
            height,
            values: RasterValues::F32 { data, nodata: None },
        })
    }

    /// The time and run `d`'s inputs (`names`) render at for a request at
    /// `time` and `reference_time`. `derived_tile` and
    /// `content_version_for` share it, so a version names the input frames
    /// rendered (#1334).
    ///
    /// One input renders as the engine renders it. Several render from one
    /// run: the one the cache key names (`resolve_parameter_reference_time`).
    /// Unpinned, an engine whose run depends on the parameter would
    /// otherwise pick one for each, and pair a new run's u with an older
    /// run's v (#1026).
    fn input_frame(
        &self,
        d: &DerivedParameter,
        names: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<TimeAndRun, DataServerError> {
        if names.len() < 2 {
            return Ok((time, reference_time));
        }
        let reference_time = reference_time.or_else(|| {
            self.map
                .resolve_parameters_reference_time(names, time, None)
        });
        // Inputs on time axes of their own render from one timestep they
        // share: the one the cache key names (`resolve_parameter_time`).
        let time = if names.iter().any(|p| self.map.parameter_times(p).is_some()) {
            let shared = self
                .map
                .resolve_parameters_time(names, time, reference_time)
                .ok_or_else(|| {
                    DataServerError::InvalidParameter(format!(
                        "{} share no timestep",
                        DerivedParameter::quoted(&d.inputs)
                    ))
                })?;
            Some(shared)
        } else {
            time
        };
        Ok((time, reference_time))
    }

    /// The one level every input of a derived parameter is drawn at for `z`
    /// (#1477): the level the engine draws the first of `names` at
    /// ([`MapEngine::resolve_elevation`]), for `z` or, without one, by
    /// default, when every other input draws it as itself. Otherwise the
    /// level nearest `z`, or nearest the first input's default, that every
    /// input has ([`Self::common_level`]): the inputs of one request share
    /// one level even where the engine would pick another for each on its
    /// own. The level is one every input has, so resolving it again gives
    /// it back.
    ///
    /// `Ok(None)` when the engine names no level for the first input (no
    /// vertical axis, or none to draw).
    fn shared_level(
        &self,
        names: &[&str],
        z: Option<f64>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<Option<f64>, NoSharedLevel> {
        let Some((&first, others)) = names.split_first() else {
            return Ok(None);
        };
        let Some(level) = self
            .map
            .resolve_elevation(Some(first), z, time, reference_time)
        else {
            return Ok(None);
        };
        if self.all_draw(others, level, time, reference_time) {
            return Ok(Some(level));
        }
        self.common_level(names, z.unwrap_or(level), time, reference_time)
            .map(Some)
            .ok_or(NoSharedLevel)
    }

    /// Whether the engine draws every one of `names` at `level` itself.
    fn all_draw(
        &self,
        names: &[&str],
        level: f64,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> bool {
        names.iter().all(|&name| {
            self.map
                .resolve_elevation(Some(name), Some(level), time, reference_time)
                == Some(level)
        })
    }

    /// Of the collection's advertised levels, the one nearest `z` that
    /// every one of `names` has at this frame, by the rule every engine
    /// draws a nearest level by ([`crate::vertical::nearest`]). Asks the
    /// engine about each level, so it runs only for inputs that do not
    /// share the first one's.
    fn common_level(
        &self,
        names: &[&str],
        z: f64,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        let info = self.map.raster_info_shared();
        let common = info
            .vertical
            .iter()
            .flat_map(|vertical| vertical.levels.iter().copied())
            .filter(|&level| self.all_draw(names, level, time, reference_time));
        crate::vertical::nearest(common, z, |&level| level)
    }

    /// The `z` every input (`names`) is drawn at: [`Self::shared_level`],
    /// else `z` itself when the engine names no level for the first input,
    /// so the inputs fail as the engine fails, or have no levels.
    fn input_level(
        &self,
        names: &[&str],
        z: Option<f64>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<Option<f64>, NoSharedLevel> {
        self.shared_level(names, z, time, reference_time)
            .map(|level| level.or(z))
    }

    /// The pressure, in Pa, of the isobaric level the engine draws `input`
    /// at for this request: its own level selection
    /// ([`MapEngine::resolve_elevation`]), in hPa on a pressure axis.
    fn level_pressure(
        &self,
        d: &DerivedParameter,
        input: &str,
        z: Option<f64>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<f64, DataServerError> {
        let isobaric = self
            .map
            .raster_info_shared()
            .vertical
            .as_ref()
            .is_some_and(|v| v.kind == VerticalKind::Pressure);
        isobaric
            .then(|| {
                self.map
                    .resolve_elevation(Some(input), z, time, reference_time)
            })
            .flatten()
            .filter(|hpa| hpa.is_finite() && *hpa > 0.0)
            .map(|hpa| hpa * 100.0)
            .ok_or_else(|| {
                DataServerError::Engine(format!(
                    "'{}' needs the pressure of the level it is drawn at, and the collection \
                     has no pressure level there",
                    d.name
                ))
            })
    }

    /// The timesteps several inputs share: cached until any axis snapshot
    /// changes.
    fn common_axis(&self, name: &str, inputs: Vec<Times>) -> Times {
        if let Some(axis) = read(&self.axes).get(name) {
            if axis.inputs.len() == inputs.len()
                && axis
                    .inputs
                    .iter()
                    .zip(&inputs)
                    .all(|(a, b)| Arc::ptr_eq(a, b))
            {
                return axis.common.clone();
            }
        }
        let common: Times = intersect(&inputs).into();
        write(&self.axes).insert(
            name.to_string(),
            AxisSnapshot {
                inputs,
                common: common.clone(),
            },
        );
        common
    }

    /// The EDR parameters: the wrapped engine's, then each derived one
    /// whose inputs it serves under EDR.
    fn edr_parameters(&self, plan: &Plan) -> Vec<String> {
        let mut names = self.edr.get_parameters();
        let derived = derived_edr_names(plan, &names);
        names.extend(derived);
        names
    }

    /// The wrapped engine's refusal of a `parameter-name`, listing the
    /// derived parameters too (#1500). The engine applies the shared rule
    /// over its stored parameters, so its 400 lists those alone: a client
    /// never learns of the derived ones, and the EDR HTML error page, which
    /// checks the message against `get_parameters`, offered no choices.
    /// Only that refusal is rewritten, after the engine made it: an engine
    /// may take names it does not list (QueryData's short names, #1215),
    /// which a check here against the listed names would refuse. Its own
    /// list is kept as it gave it: a run older than the latest, or a
    /// catalog replaced mid-request, may list other names than
    /// `get_parameters` does now.
    fn relist(&self, plan: &Plan, error: DataServerError) -> DataServerError {
        let DataServerError::InvalidParameter(message) = &error else {
            return error;
        };
        if plan.derived.is_empty() {
            return error;
        }
        let derived = derived_edr_names(plan, &self.edr.get_parameters());
        let derived: Vec<&str> = derived.iter().map(String::as_str).collect();
        match crate::edr_engine::relist_parameters(message, &derived) {
            Some(message) => DataServerError::InvalidParameter(message),
            None => error,
        }
    }

    /// Run an EDR query, deriving the requested derived parameters from the
    /// inputs the wrapped engine returns.
    fn derive_query(
        &self,
        parameters: Option<&[String]>,
        query: impl FnOnce(Option<&[String]>) -> Result<CoverageResponse, DataServerError>,
    ) -> Result<CoverageResponse, DataServerError> {
        let plan = self.plan();
        match EdrSelection::new(&plan, parameters) {
            None => query(parameters).map_err(|e| self.relist(&plan, e)),
            Some(selection) => {
                // An area grid fitted to the budget leaves room for the
                // ranges added here, or the response check below would
                // refuse what a coarser grid serves (#1436).
                let _share = selection.share();
                let response =
                    query(selection.inner.as_deref()).map_err(|e| self.relist(&plan, e))?;
                selection.finish(response)
            }
        }
    }
}

/// The derived parameters EDR serves over the stored `names`, in plan
/// order: each whose inputs they all hold, unless they hold it already.
fn derived_edr_names(plan: &Plan, names: &[String]) -> Vec<String> {
    let mut derived: Vec<String> = Vec::new();
    for d in &plan.derived {
        if d.edr_inputs.iter().all(|input| names.contains(input))
            && !names.contains(&d.name)
            && !derived.contains(&d.name)
        {
            derived.push(d.name.clone());
        }
    }
    derived
}

/// `parameters` with each derived one replaced by its inputs, each name
/// once, in order: what the wrapped engine renders.
fn inputs<'a>(plan: &'a Plan, parameters: &[&'a str]) -> Vec<&'a str> {
    let mut expanded: Vec<&str> = Vec::with_capacity(parameters.len() + 2);
    for &p in parameters {
        let names: Vec<&str> = match plan.get(p) {
            Some(d) => d.inputs.iter().map(String::as_str).collect(),
            None => vec![p],
        };
        for name in names {
            if !expanded.contains(&name) {
                expanded.push(name);
            }
        }
    }
    expanded
}

/// Ascending timesteps present in every one of the ascending axes.
fn intersect(axes: &[impl AsRef<[DateTime<Utc>]>]) -> Vec<DateTime<Utc>> {
    let Some((first, rest)) = axes.split_first() else {
        return Vec::new();
    };
    first
        .as_ref()
        .iter()
        .filter(|t| {
            rest.iter()
                .all(|axis| axis.as_ref().binary_search(t).is_ok())
        })
        .copied()
        .collect()
}

/// An EDR request rewritten for the wrapped engine.
struct EdrSelection {
    /// The `parameter-name` list the wrapped engine sees: the requested
    /// names, derived ones replaced by their inputs.
    inner: Option<Vec<String>>,
    derive: Vec<DerivedParameter>,
    /// Inputs only the derivation asked for.
    drop: Vec<String>,
}

impl EdrSelection {
    /// `None` when the request names no derived parameter (pass through).
    fn new(plan: &Plan, requested: Option<&[String]>) -> Option<Self> {
        if plan.derived.is_empty() {
            return None;
        }
        let Some(names) = requested else {
            // Every parameter: the inputs are in the response anyway.
            return Some(Self {
                inner: None,
                derive: plan.derived.clone(),
                drop: Vec::new(),
            });
        };
        let mut inner: Vec<String> = Vec::with_capacity(names.len() + 2);
        let mut derive: Vec<DerivedParameter> = Vec::new();
        for name in names {
            match plan.edr_parameter(name) {
                Some(d) if derive.iter().any(|x| x.name == d.name) => {}
                Some(d) => derive.push(d.clone()),
                None => inner.push(name.clone()),
            }
        }
        if derive.is_empty() {
            return None;
        }
        let mut drop = Vec::new();
        for d in &derive {
            for input in &d.edr_inputs {
                if !inner.iter().any(|n| n.eq_ignore_ascii_case(input)) {
                    inner.push(input.clone());
                    drop.push(input.clone());
                }
            }
        }
        Some(Self {
            inner: Some(inner),
            derive,
            drop,
        })
    }

    /// The response's ranges against the wrapped engine's, for the engines
    /// that fit an area grid or refuse a position response to the value
    /// budget: a range per derived parameter more, the inputs only the
    /// derivation asked for fewer.
    fn share(&self) -> AreaShare {
        AreaShare::derived(self.derive.len(), self.drop.len())
    }

    fn finish(&self, response: CoverageResponse) -> Result<CoverageResponse, DataServerError> {
        let results = match &response {
            CoverageResponse::Single(result) => std::slice::from_ref(result),
            CoverageResponse::Collection(results) => results.as_slice(),
        };
        self.check_budget(results, MAX_AREA_VALUES)?;
        Ok(match response {
            CoverageResponse::Single(mut result) => {
                self.finish_result(&mut result)?;
                CoverageResponse::Single(result)
            }
            CoverageResponse::Collection(mut results) => {
                for result in &mut results {
                    self.finish_result(result)?;
                }
                CoverageResponse::Collection(results)
            }
        })
    }

    /// The response budget, counted before any derived value is computed.
    /// The wrapped engine checked its own request, which named the inputs
    /// in place of the derived parameters; the response adds a range per
    /// derived parameter and drops the inputs only the derivation asked
    /// for. Its values must still fit the shared response budget
    /// ([`MAX_AREA_VALUES`]), or the query is too large: without
    /// `parameter-name` a collection holding little but one u/v pair would
    /// otherwise answer with twice what its engine allowed.
    fn check_budget(&self, results: &[QueryResult], limit: usize) -> Result<(), DataServerError> {
        let (mut served, mut derived) = (0usize, 0usize);
        for result in results {
            for (name, range) in &result.ranges {
                if !self.drop.contains(name) {
                    served = served.saturating_add(range.values.len());
                }
            }
            for d in &self.derive {
                let input = d.edr_inputs.iter().find_map(|name| result.ranges.get(name));
                if let Some(range) = input {
                    derived = derived.saturating_add(range.values.len());
                }
            }
        }
        let total = served.saturating_add(derived);
        if total > limit {
            // `derived wind values` when every derived parameter is wind's.
            let quantity = match self.derive.split_first() {
                Some((first, rest))
                    if rest
                        .iter()
                        .all(|d| d.formula.quantity() == first.formula.quantity()) =>
                {
                    format!("{} ", first.formula.quantity())
                }
                _ => String::new(),
            };
            return Err(DataServerError::QueryTooLarge(format!(
                "Query would return {total} values ({served} queried + {derived} derived \
                 {quantity}values); the limit is {limit} — narrow the datetime window, the \
                 area, z or the parameters"
            )));
        }
        Ok(())
    }

    /// Combine the input ranges value by value, after sampling: a derived
    /// value is never interpolated.
    fn finish_result(&self, result: &mut QueryResult) -> Result<(), DataServerError> {
        for d in &self.derive {
            let ranges: Vec<Option<&NdArray>> = d
                .edr_inputs
                .iter()
                .map(|name| result.ranges.get(name))
                .collect();
            let Some(first) = ranges.iter().flatten().next().copied() else {
                continue;
            };
            // The pressure of each value's level, in Pa: none known gives
            // missing values.
            let pressures = if d.formula.reads_level_pressure() {
                level_pressures(&result.domain, first)
            } else {
                None
            };
            let pressure_missing = d.formula.reads_level_pressure() && pressures.is_none();
            // The convergence at each value's position, for components
            // turned to true north there: none known gives missing values.
            let convergences = d
                .formula
                .convergence()
                .map(|convergence| Convergences::new(&convergence, &result.domain, first));
            let convergence_missing = matches!(convergences, Some(None));
            let range = if ranges.iter().all(Option::is_some)
                && !pressure_missing
                && !convergence_missing
            {
                let ranges: Vec<&NdArray> = ranges.into_iter().flatten().collect();
                if ranges
                    .iter()
                    .any(|r| r.shape != first.shape || r.values.len() != first.values.len())
                {
                    return Err(DataServerError::Engine(format!(
                        "{}s {} returned ranges of different shapes",
                        d.formula.input_noun(),
                        DerivedParameter::quoted(&d.edr_inputs)
                    )));
                }
                let mut samples: Vec<Option<f64>> = Vec::with_capacity(ranges.len());
                NdArray {
                    shape: first.shape.clone(),
                    axis_names: first.axis_names.clone(),
                    values: (0..first.values.len())
                        .map(|i| {
                            samples.clear();
                            samples.extend(ranges.iter().map(|r| r.values[i]));
                            if let Some(pressures) = &pressures {
                                samples.push(Some(pressures[i]));
                            }
                            if let Some(Some(convergences)) = &convergences {
                                samples.push(convergences.at(i));
                            }
                            d.value(&samples)
                        })
                        .collect(),
                    // No more digits than the coarsest input carries (#1341);
                    // the level pressure is a coordinate, exact.
                    precision: ranges.iter().map(|r| r.precision).min().unwrap_or_default(),
                }
            } else {
                // An input missing throughout, or no level pressure or
                // value positions: missing values.
                NdArray {
                    shape: first.shape.clone(),
                    axis_names: first.axis_names.clone(),
                    values: vec![None; first.values.len()],
                    precision: first.precision,
                }
            };
            result.ranges.insert(d.name.clone(), range);
            result.parameters.insert(d.name.clone(), description(d));
        }
        for name in &self.drop {
            result.ranges.remove(name);
            result.parameters.remove(name);
        }
        Ok(())
    }
}

/// The pressure, in Pa, of each value's level in a range over `domain`: the
/// domain's isobaric `z` (hPa), one level for every value, or one along the
/// range's `z` axis, or one per trajectory node. `None` when the domain has
/// no isobaric level for some value.
fn level_pressures(domain: &DomainDescription, range: &NdArray) -> Option<Vec<f64>> {
    let (z, node_z) = match domain {
        DomainDescription::Point { z, .. }
        | DomainDescription::PointSeries { z, .. }
        | DomainDescription::Grid { z, .. } => (z.as_ref(), None),
        DomainDescription::VerticalProfile { z, .. } | DomainDescription::Section { z, .. } => {
            (Some(z), None)
        }
        DomainDescription::Trajectory { node_z, z, .. } => (z.as_ref(), node_z.as_ref()),
    };
    let n = range.values.len();
    let hpa: Vec<f64> = match node_z {
        Some(node_z) => {
            if node_z.kind != VerticalKind::Pressure || node_z.values.len() != n {
                return None;
            }
            node_z.values.clone()
        }
        None => {
            let z = z.filter(|z| z.kind == VerticalKind::Pressure)?;
            match range.axis_names.iter().position(|axis| axis == "z") {
                Some(axis) => {
                    let len = *range.shape.get(axis)?;
                    if len != z.values.len() || range.shape.len() != range.axis_names.len() {
                        return None;
                    }
                    let stride: usize = range.shape[axis + 1..].iter().product();
                    (0..n).map(|i| z.values[(i / stride) % len]).collect()
                }
                None if z.values.len() == 1 => vec![z.values[0]; n],
                None => return None,
            }
        }
    };
    hpa.iter()
        .all(|p| p.is_finite() && *p > 0.0)
        .then(|| hpa.into_iter().map(|p| p * 100.0).collect())
}

/// A grid's convergence at each value of a range over a domain, in degrees:
/// computed once per distinct position (a point, a grid cell, a path node),
/// from the domain's CRS84 longitude and latitude, and looked up per value.
struct Convergences {
    /// One per distinct position: the point, the grid's cells row by row
    /// (`y` then `x`), or the path's nodes.
    at: Vec<Option<f64>>,
    layout: Layout,
}

/// Where value `i` of a range lies among a domain's distinct positions.
enum Layout {
    /// Every value at the one point.
    One,
    /// Along one axis of the range: position `(i / stride) % len`.
    Axis { stride: usize, len: usize },
    /// On a grid: cell `(i / y_stride) % ny` by `(i / x_stride) % nx`.
    Grid {
        x_stride: usize,
        nx: usize,
        y_stride: usize,
        ny: usize,
    },
}

impl Convergences {
    /// `None` when the range's shape does not say where its values lie on
    /// the domain.
    fn new(convergence: &Convergence, domain: &DomainDescription, range: &NdArray) -> Option<Self> {
        let n = range.values.len();
        if range.shape.len() != range.axis_names.len() || range.shape.iter().product::<usize>() != n
        {
            return None;
        }
        // The stride and length of the range's axis `name`.
        let axis = |name: &str| {
            let at = range.axis_names.iter().position(|axis| axis == name)?;
            Some((
                range.shape[at + 1..].iter().product::<usize>(),
                range.shape[at],
            ))
        };
        let gamma = |lon: f64, lat: f64| convergence.degrees(lon, lat);
        let (at, layout) = match domain {
            DomainDescription::Point { x, y, .. }
            | DomainDescription::PointSeries { x, y, .. }
            | DomainDescription::VerticalProfile { x, y, .. } => (vec![gamma(*x, *y)], Layout::One),
            DomainDescription::Grid { x, y, .. } => {
                // A one-cell axis may be left out of the range.
                let along = |name: &str, len: usize| match axis(name) {
                    Some((stride, n)) if n == len => Some(stride),
                    None if len == 1 => Some(1),
                    _ => None,
                };
                let (x_stride, y_stride) = (along("x", x.len())?, along("y", y.len())?);
                let at = y
                    .iter()
                    .flat_map(|&lat| x.iter().map(move |&lon| gamma(lon, lat)))
                    .collect();
                let layout = Layout::Grid {
                    x_stride,
                    nx: x.len(),
                    y_stride,
                    ny: y.len(),
                };
                (at, layout)
            }
            DomainDescription::Trajectory { nodes, .. }
            | DomainDescription::Section { nodes, .. } => {
                let (stride, len) = axis("composite")?;
                if len != nodes.len() {
                    return None;
                }
                let at = nodes.iter().map(|&(_, lon, lat)| gamma(lon, lat)).collect();
                (at, Layout::Axis { stride, len })
            }
        };
        Some(Self { at, layout })
    }

    /// The convergence where value `i` lies.
    fn at(&self, i: usize) -> Option<f64> {
        let position = match self.layout {
            Layout::One => 0,
            Layout::Axis { stride, len } => (i / stride) % len,
            Layout::Grid {
                x_stride,
                nx,
                y_stride,
                ny,
            } => (i / y_stride) % ny * nx + (i / x_stride) % nx,
        };
        self.at.get(position).copied().flatten()
    }
}

/// The content version of a frame drawn from several frames: `0` while none
/// of theirs is ever revised, so an immutable engine keeps `immutable`
/// responses, else a nonzero hash that moves with any of them.
fn combined_version(versions: impl IntoIterator<Item = u64>) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut revised = false;
    for version in versions {
        revised |= version != 0;
        version.hash(&mut hasher);
    }
    if revised {
        hasher.finish().max(1)
    } else {
        0
    }
}

fn description(d: &DerivedParameter) -> ParameterDescription {
    ParameterDescription {
        label: d.title.clone(),
        unit: d.unit.clone(),
        observed_property: d.name.clone(),
        // Asserted by construction: this is the quantity computed.
        standard_name: Some(d.formula.standard_name().to_string()),
    }
}

impl MapEngine for Derived {
    #[allow(clippy::too_many_arguments)] // mirrors the trait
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
        if let Some(name) = parameter {
            let plan = self.plan();
            if let Some(d) = plan.get(name) {
                if !d.formula.on_map() {
                    return Err(DataServerError::InvalidParameter(format!(
                        "'{name}' is a wind direction, which only EDR serves"
                    )));
                }
                return self.derived_tile(
                    d,
                    bbox,
                    width,
                    height,
                    time,
                    output_crs,
                    z,
                    reference_time,
                );
            }
        }
        self.map.get_raster_tile(
            bbox,
            width,
            height,
            time,
            output_crs,
            parameter,
            z,
            reference_time,
        )
    }

    #[allow(clippy::too_many_arguments)] // mirrors the trait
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
        let plan = self.plan();
        if !parameters.iter().any(|p| plan.get(p).is_some()) {
            return self.map.get_raster_tiles(
                bbox,
                width,
                height,
                time,
                output_crs,
                parameters,
                z,
                reference_time,
            );
        }
        // `time` is the one timestep `resolve_parameters_time` picked for
        // every band, so each band renders from exactly it.
        parameters
            .iter()
            .map(|p| {
                self.get_raster_tile(
                    bbox,
                    width,
                    height,
                    time,
                    output_crs,
                    Some(p),
                    z,
                    reference_time,
                )
            })
            .collect()
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        let inner = self.map.raster_info_shared();
        let plan = self.plan();
        if !plan.derived.iter().any(|d| d.formula.on_map()) {
            return inner;
        }
        if let Some(snapshot) = &*read(&self.raster) {
            if Arc::ptr_eq(&snapshot.inner, &inner) && Arc::ptr_eq(&snapshot.plan, &plan) {
                return snapshot.info.clone();
            }
        }
        let mut info = (*inner).clone();
        for d in plan.derived.iter().filter(|d| d.formula.on_map()) {
            let has = |name: &str| info.parameters.iter().any(|p| p.name == name);
            if d.inputs.iter().all(|input| has(input)) && !has(&d.name) {
                info.parameters.push(ParameterInfo {
                    name: d.name.clone(),
                    title: d.title.clone(),
                    unit: d.unit.clone(),
                });
            }
        }
        let info = Arc::new(info);
        *write(&self.raster) = Some(RasterSnapshot {
            inner,
            plan,
            info: info.clone(),
        });
        info
    }

    fn default_time(&self) -> Option<DateTime<Utc>> {
        self.map.default_time()
    }

    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.map.resolve_time(time, reference_time)
    }

    fn resolve_reference_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        self.map.resolve_reference_time(time, reference_time)
    }

    /// A parameter derived from one input renders from that input's run. One
    /// derived from several renders from the run they are rendered together
    /// from (`resolve_parameters_reference_time`): a u component only an
    /// older run still has pairs from that run (#1026).
    /// `resolve_parameter_time` then picks the step they all have within
    /// that run, so the cache key keeps naming what is rendered.
    fn resolve_parameter_reference_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let plan = self.plan();
        match parameter.and_then(|p| plan.get(p)) {
            Some(d) => match d.inputs.as_slice() {
                [input] => {
                    self.map
                        .resolve_parameter_reference_time(Some(input), time, reference_time)
                }
                inputs => {
                    let names: Vec<&str> = inputs.iter().map(String::as_str).collect();
                    self.map
                        .resolve_parameters_reference_time(&names, time, reference_time)
                }
            },
            None => self
                .map
                .resolve_parameter_reference_time(parameter, time, reference_time),
        }
    }

    fn resolve_parameters_reference_time(
        &self,
        parameters: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let plan = self.plan();
        self.map
            .resolve_parameters_reference_time(&inputs(&plan, parameters), time, reference_time)
    }

    fn content_version(&self) -> u64 {
        self.map.content_version()
    }

    /// A derived parameter is drawn from its inputs' frames: their versions
    /// at the time and run `derived_tile` renders them at, combined, so a
    /// change to any input's message moves it (#1334). Every other layer is
    /// the wrapped engine's.
    fn content_version_for(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
        z: Option<f64>,
    ) -> u64 {
        let plan = self.plan();
        let Some(d) = parameter.and_then(|p| plan.get(p)) else {
            return self
                .map
                .content_version_for(parameter, time, reference_time, z);
        };
        let names: Vec<&str> = d.inputs.iter().map(String::as_str).collect();
        // The one frame and level `derived_tile` draws every input at.
        let frame = self
            .input_frame(d, &names, time, reference_time)
            .ok()
            .and_then(|(time, reference_time)| {
                let z = self.input_level(&names, z, time, reference_time).ok()?;
                Some((time, reference_time, z))
            });
        match frame {
            Some((time, reference_time, z)) => combined_version(names.iter().map(|&input| {
                self.map
                    .content_version_for(Some(input), time, reference_time, z)
            })),
            // The render fails the same way and caches nothing, or draws no
            // data for inputs without a shared level, until the catalog
            // changes.
            None => self.map.content_version(),
        }
    }

    fn parameter_times(&self, parameter: &str) -> Option<Times> {
        let plan = self.plan();
        let Some(d) = plan.get(parameter) else {
            return self.map.parameter_times(parameter);
        };
        let mut axes: Vec<Times> = d
            .inputs
            .iter()
            .filter_map(|input| self.map.parameter_times(input))
            .collect();
        match axes.len() {
            0 => None,
            // An input without an axis of its own has every time.
            1 => axes.pop(),
            _ => Some(self.common_axis(&d.name, axes)),
        }
    }

    /// A derived parameter has its first input's times in the run: the
    /// render then picks the step every input has, as
    /// `resolve_parameter_time` does, and a map of an interval whose step
    /// that puts outside it draws nothing (`api_common::subset`, #1451).
    /// A run without one of the inputs has no times for it, so a map naming
    /// that run is no data with a time or without, never the inputs' "share
    /// no timestep". Every other layer is the wrapped engine's. One `Arc`
    /// clone per input, no allocation (Critical Rule 10).
    fn run_times(&self, parameter: Option<&str>, run: DateTime<Utc>) -> Option<Times> {
        let plan = self.plan();
        let Some(d) = parameter.and_then(|p| plan.get(p)) else {
            return self.map.run_times(parameter, run);
        };
        let mut first = None;
        for (i, input) in d.inputs.iter().enumerate() {
            let times = self.map.run_times(Some(input), run);
            if times.as_ref().is_some_and(|times| times.is_empty()) {
                return times;
            }
            if i == 0 {
                first = times;
            }
        }
        first
    }

    fn resolve_parameter_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let plan = self.plan();
        match parameter.and_then(|p| plan.get(p)) {
            Some(d) => match d.inputs.as_slice() {
                [input] => self
                    .map
                    .resolve_parameter_time(Some(input), time, reference_time),
                inputs => {
                    let names: Vec<&str> = inputs.iter().map(String::as_str).collect();
                    self.map
                        .resolve_parameters_time(&names, time, reference_time)
                }
            },
            None => self
                .map
                .resolve_parameter_time(parameter, time, reference_time),
        }
    }

    fn resolve_parameters_time(
        &self,
        parameters: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        let plan = self.plan();
        if !parameters.iter().any(|p| plan.get(p).is_some()) {
            return self
                .map
                .resolve_parameters_time(parameters, time, reference_time);
        }
        self.map
            .resolve_parameters_time(&inputs(&plan, parameters), time, reference_time)
    }

    fn composites(&self) -> Arc<[CompositeDef]> {
        self.map.composites()
    }

    /// A derived parameter shows its own values, which the wrapped position
    /// query derives too; every other layer is the wrapped engine's.
    fn layer_shows_values(&self, parameter: &str) -> bool {
        self.plan().get(parameter).is_some() || self.map.layer_shows_values(parameter)
    }

    /// A derived parameter paints no marks of its own (#410).
    fn layer_overlay(&self, parameter: &str) -> Option<LayerOverlay> {
        if self.plan().get(parameter).is_some() {
            return None;
        }
        self.map.layer_overlay(parameter)
    }

    /// A derived parameter shows values and draws no features; every other
    /// layer is the wrapped engine's.
    fn layer_picks_features(&self, parameter: &str) -> bool {
        self.plan().get(parameter).is_none() && self.map.layer_picks_features(parameter)
    }

    fn pick_features(&self, pick: &FeaturePick<'_>) -> Result<PickedFeatures, DataServerError> {
        if pick.parameter.is_some_and(|p| self.plan().get(p).is_some()) {
            return Err(DataServerError::InvalidParameter(
                "a derived parameter draws no features to pick".into(),
            ));
        }
        self.map.pick_features(pick)
    }

    /// A derived parameter is drawn at the level the wrapped engine draws
    /// its first input (u, geopotential) at, or the nearest one every input
    /// has where another lacks that ([`Derived::shared_level`], #1477):
    /// `None`, no level to draw, when they have none in common, never
    /// inputs at different levels. At the frame `derived_tile` draws; a
    /// frame that fails echoes `z`, as the render then fails. Every other
    /// layer is the wrapped engine's.
    fn resolve_elevation(
        &self,
        parameter: Option<&str>,
        z: Option<f64>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        let plan = self.plan();
        let Some(d) = parameter.and_then(|p| plan.get(p)) else {
            return self
                .map
                .resolve_elevation(parameter, z, time, reference_time);
        };
        let names: Vec<&str> = d.inputs.iter().map(String::as_str).collect();
        match self.input_frame(d, &names, time, reference_time) {
            Ok((time, reference_time)) => self
                .shared_level(&names, z, time, reference_time)
                .ok()
                .flatten(),
            Err(_) => z,
        }
    }
}

impl EdrEngine for Derived {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        self.edr.get_locations()
    }

    fn location_time_filter<'a>(
        &'a self,
        intervals: &'a [DatetimeInterval],
    ) -> Option<LocationFilter<'a>> {
        self.edr.location_time_filter(intervals)
    }

    fn item_radius(&self, feature: &Feature) -> Option<ItemRadius> {
        self.edr.item_radius(feature)
    }

    fn get_instances(&self) -> Vec<RunInfo> {
        self.edr.get_instances()
    }

    fn has_instances(&self) -> bool {
        self.edr.has_instances()
    }

    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        self.edr.instance_reference_times()
    }

    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        self.edr.latest_reference_time()
    }

    fn find_instance(&self, reference_time: DateTime<Utc>) -> Option<RunInfo> {
        self.edr.find_instance(reference_time)
    }

    fn query_location(
        &self,
        location_id: &str,
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.derive_query(parameters, |parameters| {
            self.edr
                .query_location(location_id, datetime, parameters, z, reference_time)
        })
    }

    fn get_parameters(&self) -> Vec<String> {
        self.edr_parameters(&self.plan())
    }

    /// The engine's descriptions and every derived parameter whose inputs
    /// it describes, built again only when the engine's `Arc` or the plan
    /// changes (#1500).
    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        let inner = self.edr.get_parameter_descriptions();
        let plan = self.plan();
        if let Some(snapshot) = &*read(&self.descriptions) {
            if Arc::ptr_eq(&snapshot.inner, &inner) && Arc::ptr_eq(&snapshot.plan, &plan) {
                return snapshot.descriptions.clone();
            }
        }
        let mut extended = (*inner).clone();
        for d in &plan.derived {
            if d.edr_inputs
                .iter()
                .all(|input| extended.contains_key(input))
                && !extended.contains_key(&d.name)
            {
                extended.insert(d.name.clone(), description(d));
            }
        }
        let descriptions = if extended.len() == inner.len() {
            inner.clone()
        } else {
            Arc::new(extended)
        };
        *write(&self.descriptions) = Some(DescriptionSnapshot {
            inner,
            plan,
            descriptions: descriptions.clone(),
        });
        descriptions
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.edr.get_temporal_extent()
    }

    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        self.edr.get_available_times()
    }

    fn observation_instants(&self) -> Option<Arc<[DateTime<Utc>]>> {
        self.edr.observation_instants()
    }

    fn get_parameter_available_times(&self, parameter: &str) -> Option<Vec<DateTime<Utc>>> {
        let plan = self.plan();
        let Some(d) = plan.get(parameter) else {
            return self.edr.get_parameter_available_times(parameter);
        };
        let mut axes: Vec<Vec<DateTime<Utc>>> = d
            .edr_inputs
            .iter()
            .filter_map(|input| self.edr.get_parameter_available_times(input))
            .collect();
        match axes.len() {
            0 => None,
            1 => axes.pop(),
            _ => Some(intersect(&axes)),
        }
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.edr.get_spatial_extent()
    }

    fn get_vertical_extent(&self) -> Option<VerticalDimension> {
        self.edr.get_vertical_extent()
    }

    fn supported_query_types(&self) -> Vec<String> {
        self.edr.supported_query_types()
    }

    fn serves_station_series(&self) -> bool {
        self.edr.serves_station_series()
    }

    fn coarsens_areas(&self) -> bool {
        self.edr.coarsens_areas()
    }

    fn query_area(
        &self,
        coords: &str,
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.derive_query(parameters, |parameters| {
            self.edr
                .query_area(coords, datetime, parameters, z, reference_time)
        })
    }

    fn query_radius(
        &self,
        coords: &str,
        within_m: f64,
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.derive_query(parameters, |parameters| {
            self.edr
                .query_radius(coords, within_m, datetime, parameters, z, reference_time)
        })
    }

    fn query_position(
        &self,
        coords: &str,
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.derive_query(parameters, |parameters| {
            self.edr
                .query_position(coords, datetime, parameters, z, reference_time)
        })
    }

    fn query_positions(
        &self,
        points: &[String],
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
        emit: &mut dyn FnMut(CoverageResponse) -> Result<(), DataServerError>,
    ) -> Result<(), DataServerError> {
        let plan = self.plan();
        let Some(selection) = EdrSelection::new(&plan, parameters) else {
            return self
                .edr
                .query_positions(points, datetime, parameters, z, reference_time, emit)
                .map_err(|e| self.relist(&plan, e));
        };
        // An engine refusing an oversize response before it reads counts
        // the response's ranges, not its inputs (#1500).
        let _share = selection.share();
        self.edr
            .query_positions(
                points,
                datetime,
                selection.inner.as_deref(),
                z,
                reference_time,
                &mut |response| emit(selection.finish(response)?),
            )
            .map_err(|e| self.relist(&plan, e))
    }

    fn query_cube(
        &self,
        bbox: &Bbox,
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        resolution: CubeResolution,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.derive_query(parameters, |parameters| {
            self.edr
                .query_cube(bbox, datetime, parameters, z, resolution, reference_time)
        })
    }

    fn trajectory_shape(&self) -> TrajectoryShape {
        self.edr.trajectory_shape()
    }

    fn query_trajectory(
        &self,
        coords: &str,
        datetime: Datetime,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.derive_query(parameters, |parameters| {
            self.edr
                .query_trajectory(coords, datetime, parameters, z, reference_time)
        })
    }
}
