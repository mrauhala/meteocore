//! Forecast catalog: maps (reference_time, step) → file + message offsets.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use ds_core::config::GribLevelType;

use crate::step::Step;

/// The longest GRIB2 message an index may name, in bytes: 1 GiB. A longer
/// one is a corrupt index or data file, and reading it would buffer it
/// whole. The longest seen in the 2026-12-27 public indexes is 3.8 MB
/// (HRRR native levels; GFS 0.25° has 1.7 MB), and the largest grid the
/// reader decodes, 64 M nodes, packs to 256 MB at 32 bits a value.
/// Every way a length enters holds it: both index parsers, the catalog
/// snapshot, and the `HEAD` that resolves a wgrib2 index's last record.
pub(crate) const MAX_MESSAGE_LEN: u64 = 1 << 30;

/// The level identity behind a public parameter name. Keep the level type:
/// pressure at 2 hPa and height at 2 m must never name the same message.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParameterKey {
    pub param: String,
    pub levtype: String,
    pub level: Option<u32>,
}

pub type ParameterKeys = BTreeMap<String, ParameterKey>;

fn is_named_single_level(levtype: &str) -> bool {
    matches!(
        levtype,
        "sfc"
            | "msl"
            | "atmosphere"
            | "atmosphere_layer"
            | "tropopause"
            | "max_wind"
            | "convective_cloud_bottom"
            | "convective_cloud_top"
            | "convective_cloud"
            | "pbl"
            | "cloud_ceiling"
            | "zero_isotherm"
            | "highest_freezing"
            | "cloud_base"
            | "cloud_top"
            | "adiabatic_condensation"
            | "top_of_atmosphere"
            | "free_convection"
            | "boundary_layer_cloud"
            | "low_cloud_bottom"
            | "low_cloud_top"
            | "low_cloud"
            | "middle_cloud_bottom"
            | "middle_cloud_top"
            | "middle_cloud"
            | "high_cloud_bottom"
            | "high_cloud_top"
            | "high_cloud"
            | "equilibrium"
    )
    // One an index-less source's message states (`files::level_of`).
    || levtype.starts_with("surface-type-")
}

fn is_near_surface(levtype: &str, level: Option<u32>) -> bool {
    match levtype {
        "sfc" | "msl" | "atmosphere" | "atmosphere_layer" | "pbl" => true,
        "hag" => level.is_some_and(|l| l <= 100),
        _ => false,
    }
}

fn level_type(levtype: &str, level: Option<u32>) -> Option<GribLevelType> {
    match levtype {
        "hag" => Some(GribLevelType::Single),
        named if is_named_single_level(named) => Some(GribLevelType::Single),
        "pl" if level.is_some() => Some(GribLevelType::Pressure),
        "ml" if level.is_some() => Some(GribLevelType::Model),
        _ => None,
    }
}

impl ParameterKey {
    fn level_type(&self) -> Option<GribLevelType> {
        level_type(&self.levtype, self.level)
    }

    pub fn matches(&self, message: &MessageEntry) -> bool {
        self.matches_at(message, self.level)
    }

    /// [`Self::matches`] with `level` in place of the key's own: a map
    /// field at the level it is drawn at, without a copy of the key.
    pub fn matches_at(&self, message: &MessageEntry, level: Option<u32>) -> bool {
        self.param == message.param && self.levtype == message.levtype && level == message.level
    }
}

#[cfg(test)]
use chrono::{NaiveDate, NaiveTime};

/// A single GRIB message location within a file.
#[derive(Debug, Clone, Hash)]
pub struct MessageEntry {
    /// Origin when a forecast step contains messages from multiple files.
    /// Unset in a freshly parsed sidecar; scanning attaches the actual path.
    pub source_url: Option<Arc<str>>,
    /// Parameter short name (e.g., "2t", "msl").
    pub param: String,
    /// Preserved source statistic/window (wgrib2); JSON sidecars do not carry it.
    pub step_kind: crate::wgrib2_index::StepKind,
    /// Level type: "sfc" (surface), "hag" (height above ground),
    /// "pl" (pressure level), "ml" (model level), "iso" (isentropic),
    /// "isothermal" (level value a temperature in K), or a
    /// distinct named single level. Wgrib2 soil layers use "sol:top-bottom"
    /// in metres to retain both boundaries; ECMWF types are unchanged.
    pub levtype: String,
    /// Level value (e.g., 850 for pressure levels). None for surface.
    pub level: Option<u32>,
    /// Byte offset within the GRIB file.
    pub offset: u64,
    /// Byte length of this GRIB message.
    ///
    /// `None` means "last record in the file, length not yet known" — this
    /// happens for wgrib2 index files, which only carry offsets. The engine
    /// resolves the length via a HEAD request on the data file the first
    /// time someone actually fetches this message, not during scan.
    pub length: Option<u64>,
    /// The most bytes the message can hold, where `length` is not known but
    /// the file is one message and a directory listing gave its size
    /// rounded (`[grib.files]`). A GET of that many bytes reads the whole
    /// file without asking for its size first.
    pub at_most: Option<u64>,
}

impl MessageEntry {
    /// About how many bytes the message holds, never fewer than it does:
    /// for ranges to read and for cache weights.
    pub(crate) fn size_hint(&self) -> Option<u64> {
        self.length.or(self.at_most)
    }

    /// Whether `bytes`, read for the range [`Self::size_hint`] gives, are
    /// the whole message. Where that is only a bound, the message itself
    /// says how long it is.
    pub(crate) fn is_whole(&self, bytes: &[u8]) -> bool {
        match self.length {
            Some(length) => bytes.len() as u64 == length,
            None => bytes
                .get(8..16)
                .and_then(|length| length.try_into().ok())
                .is_some_and(|length| u64::from_be_bytes(length) == bytes.len() as u64),
        }
    }

    pub fn level_type(&self) -> Option<GribLevelType> {
        level_type(&self.levtype, self.level)
    }

    pub fn key(&self) -> ParameterKey {
        ParameterKey {
            param: self.param.clone(),
            levtype: self.levtype.clone(),
            level: self.level,
        }
    }

    fn preference(&self) -> (u8, Option<u32>, &str) {
        (self.surface_priority(), self.level, &self.levtype)
    }

    /// Near-surface and column products eligible for default queries. Named
    /// upper-air fields such as tropopause remain single-level products, but
    /// must not take the place of surface or whole-atmosphere fields.
    pub fn is_near_surface(&self) -> bool {
        is_near_surface(&self.levtype, self.level)
    }

    /// Priority score for "how canonical is this surface for the parameter
    /// it carries", used to pick which of several levels to probe for
    /// metadata when a short name appears at multiple levels. **Lower is
    /// more preferred.**
    ///
    /// Rationale:
    /// - `hag` at ≤ 10 m captures the conventional 2 m temperature / 10 m
    ///   wind defaults, so it outranks plain `sfc` (e.g. skin temperature).
    /// - Ground, MSL and whole-atmosphere fields outrank named upper-air
    ///   surfaces/layers, independent of their order in the source index.
    /// - Pressure / model / other levels come last because they represent
    ///   deliberate upper-air measurements, not a default surface view.
    pub fn surface_priority(&self) -> u8 {
        match (self.levtype.as_str(), self.level) {
            ("hag", Some(n)) if n <= 10 => 0,
            ("hag", Some(n)) if n <= 100 => 1,
            ("sfc", _) => 2,
            ("msl", _) => 3,
            ("atmosphere" | "atmosphere_layer", _) => 4,
            ("hag", _) => 5,
            ("pbl", _) => 6,
            (named, _) if is_named_single_level(named) => 7,
            ("pl", _) => 8,
            ("ml", _) => 9,
            ("iso" | "isothermal", _) => 10,
            (soil, _) if soil == "sol" || soil.starts_with("sol:") => 11,
            _ => 12,
        }
    }
}

/// Sidecars can repeat a catalog key at distinct offsets (including GFS
/// accumulation records). Report these without assuming their payloads are
/// equivalent or inventing a scientific discriminator absent from the index.
pub(crate) fn duplicate_message_keys<'a>(
    messages: impl IntoIterator<Item = &'a MessageEntry>,
) -> impl Iterator<Item = (&'a MessageEntry, &'a MessageEntry)> {
    let mut first = HashMap::new();
    messages.into_iter().filter_map(move |message| {
        let key = (&message.param, &message.levtype, message.level);
        match first.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(message);
                None
            }
            std::collections::hash_map::Entry::Occupied(entry) => Some((*entry.get(), message)),
        }
    })
}

/// One forecast step file with its message index.
#[derive(Debug, Clone, Hash)]
pub struct StepFile {
    /// URL or path to the .grib2 file.
    pub grib_url: String,
    /// All GRIB messages in this file, indexed by (param, levtype, level).
    pub messages: Vec<MessageEntry>,
    /// Fields the source is known not to have published at this step: a map
    /// draws nodata for one. Only a `[grib.files]` source knows
    /// (`GribEngine::scan_files`); any other field missing here is a fault
    /// of the data. Hashed into the catalog's version with the messages, so
    /// a field that arrives, or is found missing, is a new catalog.
    pub unpublished: Vec<ParameterKey>,
}

impl StepFile {
    pub fn message_url<'a>(&'a self, entry: &'a MessageEntry) -> &'a str {
        entry.source_url.as_deref().unwrap_or(&self.grib_url)
    }

    /// Preserve the existing surface default when newly supported acc/ave
    /// records precede it in an index. An aggregate-only collection still
    /// has a useful default, as does a collection containing only upper air.
    pub fn default_message(&self) -> Option<&MessageEntry> {
        self.messages
            .iter()
            .find(|m| {
                m.is_near_surface()
                    && !matches!(
                        m.step_kind,
                        crate::wgrib2_index::StepKind::Accumulation { .. }
                            | crate::wgrib2_index::StepKind::Average { .. }
                    )
            })
            .or_else(|| self.messages.iter().find(|m| m.is_near_surface()))
            .or_else(|| self.messages.first())
    }

    /// Find a message by parameter short name and optional level.
    /// For surface parameters, level should be None.
    pub fn find_message(&self, param: &str, level: Option<u32>) -> Option<&MessageEntry> {
        self.messages
            .iter()
            .find(|m| m.param == param && m.level == level)
    }

    /// List all unique parameter names in this step file.
    pub fn param_names(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut names = Vec::new();
        for m in &self.messages {
            if seen.insert(&m.param) {
                names.push(m.param.clone());
            }
        }
        names
    }
}

/// A single forecast run (e.g., 00z on 2026-04-05).
#[derive(Debug, Clone, Hash)]
pub struct ForecastRun {
    /// Model reference time (analysis time).
    pub reference_time: DateTime<Utc>,
    /// Available forecast steps.
    pub steps: BTreeMap<Step, StepFile>,
}

impl ForecastRun {
    /// Valid times for all available steps.
    pub fn valid_times(&self) -> Vec<DateTime<Utc>> {
        self.steps
            .keys()
            .map(|&step| step.valid_time(self.reference_time))
            .collect()
    }

    /// The steps valid inside `[start, end]`, ascending: for an instant
    /// `(t, t)` only a step valid at exactly `t`. An open bound is chrono's
    /// `MIN_UTC`/`MAX_UTC`, which compares like any other time.
    pub fn steps_within(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> impl Iterator<Item = (DateTime<Utc>, &StepFile)> + '_ {
        self.steps
            .iter()
            .map(|(&step, file)| {
                let time = step.valid_time(self.reference_time);
                (time, file)
            })
            .filter(move |(time, _)| start <= *time && *time <= end)
    }

    /// Find the closest step within this run's available valid-time extent.
    pub fn find_step_for_time(&self, valid_time: DateTime<Utc>) -> Option<(Step, &StepFile)> {
        let (&first, _) = self.steps.first_key_value()?;
        let (&last, _) = self.steps.last_key_value()?;
        let first_time = first.valid_time(self.reference_time);
        let last_time = last.valid_time(self.reference_time);
        if valid_time < first_time || valid_time > last_time {
            return None;
        }
        // Only the preceding and following steps can be closest. Compare
        // actual instants (including fractional minutes), preferring the earlier
        // step on ties, without scanning every step on each render request.
        let last = Step::at_or_before(self.reference_time, valid_time)?;
        let before = self.steps.range(..=last).next_back();
        let after = self
            .steps
            .range((std::ops::Bound::Excluded(last), std::ops::Bound::Unbounded))
            .next();
        before
            .into_iter()
            .chain(after)
            .min_by_key(|(&step, _)| {
                let time = step.valid_time(self.reference_time);
                (time - valid_time).abs()
            })
            .map(|(&step, file)| (step, file))
    }
}

/// The steps of one run that carry a set of parameters (#1005), ascending:
/// a map render of those parameters reads only these.
#[derive(Debug, Clone)]
pub enum CarriedSteps<'a> {
    /// Every step of the run.
    Every(&'a ForecastRun),
    /// Only the listed steps, possibly none.
    Listed(&'a ForecastRun, Cow<'a, [Step]>),
}

impl<'a> CarriedSteps<'a> {
    fn run(&self) -> &'a ForecastRun {
        match self {
            Self::Every(run) | Self::Listed(run, _) => run,
        }
    }

    fn valid(&self, step: Step) -> DateTime<Utc> {
        step.valid_time(self.run().reference_time)
    }

    fn file(&self, step: Step) -> Option<(Step, &'a StepFile)> {
        self.run().steps.get(&step).map(|file| (step, file))
    }

    fn first(&self) -> Option<Step> {
        match self {
            Self::Every(run) => run.steps.keys().next().copied(),
            Self::Listed(_, steps) => steps.first().copied(),
        }
    }

    pub fn last(&self) -> Option<(Step, &'a StepFile)> {
        match self {
            Self::Every(run) => run.steps.iter().next_back().map(|(&s, f)| (s, f)),
            Self::Listed(_, steps) => steps.last().and_then(|&s| self.file(s)),
        }
    }

    /// The last of these steps before `step`: the frame a map animation
    /// stepping forward drew before it (#1335).
    pub fn before(&self, step: Step) -> Option<Step> {
        match self {
            Self::Every(run) => run.steps.range(..step).next_back().map(|(&s, _)| s),
            Self::Listed(_, steps) => {
                let split = steps.partition_point(|&s| s < step);
                split.checked_sub(1).map(|i| steps[i])
            }
        }
    }

    /// These steps after `step`, ascending: the frames a map animation
    /// draws next (#1335).
    pub fn after(&self, step: Step) -> impl Iterator<Item = (Step, &'a StepFile)> + '_ {
        let after = (std::ops::Bound::Excluded(step), std::ops::Bound::Unbounded);
        let (every, listed) = match self {
            Self::Every(run) => (Some(run.steps.range(after)), None),
            Self::Listed(_, steps) => {
                let split = steps.partition_point(|&s| s <= step);
                (None, Some(steps[split..].iter()))
            }
        };
        let every = every.into_iter().flatten().map(|(&s, file)| (s, file));
        let listed = listed.into_iter().flatten().filter_map(|&s| self.file(s));
        every.chain(listed)
    }

    /// Whether `time` lies within the first and last of these steps.
    pub fn covers(&self, time: DateTime<Utc>) -> bool {
        match (self.first(), self.last()) {
            (Some(first), Some((last, _))) => self.valid(first) <= time && time <= self.valid(last),
            _ => false,
        }
    }

    /// The step closest to `time`, the earlier one on a tie, wherever
    /// `time` lies. Only the steps either side of it can be closest, so this
    /// is a range lookup, never a scan of the run.
    pub fn nearest(&self, time: DateTime<Utc>) -> Option<(Step, &'a StepFile)> {
        let reference = self.run().reference_time;
        let last = Step::at_or_before(reference, time);
        let (before, after) = match (self, last) {
            (Self::Every(run), None) => (None, run.steps.keys().next().copied()),
            (Self::Every(run), Some(last)) => (
                run.steps.range(..=last).next_back().map(|(&s, _)| s),
                run.steps
                    .range((std::ops::Bound::Excluded(last), std::ops::Bound::Unbounded))
                    .next()
                    .map(|(&s, _)| s),
            ),
            (Self::Listed(_, steps), last) => {
                let split = last.map_or(0, |last| steps.partition_point(|&s| s <= last));
                (
                    split.checked_sub(1).map(|i| steps[i]),
                    steps.get(split).copied(),
                )
            }
        };
        before
            .into_iter()
            .chain(after)
            .min_by_key(|&step| (self.valid(step) - time).abs())
            .and_then(|step| self.file(step))
    }
}

/// The full forecast catalog.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    /// Forecast runs keyed by reference time (most recent last).
    pub runs: BTreeMap<DateTime<Utc>, ForecastRun>,
    /// Fingerprint for rendered caches, computed on publication from the
    /// ordered message identities (including origins, offsets and levels).
    pub content_version: u64,
    /// Parameter union over every retained run, newest run first (#1026),
    /// rebuilt on the poll path before publication.
    parameters: Vec<(String, String, Option<u32>)>,
    /// Canonical levels per run, selected once on publication. A missing
    /// canonical level in a step is missing data, not a switch to upper air.
    parameter_keys: BTreeMap<DateTime<Utc>, ParameterKeys>,
    /// Each advertised parameter's canonical key in the newest run that has
    /// it (#1026): what its label, unit and wind facts describe.
    advertised_keys: ParameterKeys,
    /// Built once on the scan path. Child catalogs contain no further children.
    pub families: BTreeMap<GribLevelType, Arc<Catalog>>,
    /// Per-run level union, also precomputed for vertical query selection.
    pub levels: BTreeMap<DateTime<Utc>, Vec<f64>>,
    /// Per run, each parameter's own levels, bottom first (#1477): those
    /// some step of the run carries it at, of which a map draws the
    /// nearest, so a map never picks a level only other parameters have.
    /// Built with `levels` on the scan path.
    parameter_levels: BTreeMap<DateTime<Utc>, HashMap<String, Vec<f64>>>,
    pub vertical_levels: Vec<f64>,
    valid_times: Vec<DateTime<Utc>>,
    param_names: Vec<String>,
    /// A pressure or model-level family: a parameter spans the family's
    /// levels, so a step carries it at any of them. Elsewhere a step
    /// carries a parameter only at its run's canonical level.
    any_level: bool,
    /// Per run, the steps carrying each parameter that some of the run's
    /// steps lack (#1005): hour-window aggregates, `TMAX` at the analysis.
    /// A parameter of the run that is not listed here is at every step.
    partial_steps: BTreeMap<DateTime<Utc>, HashMap<String, Vec<Step>>>,
    /// Each advertised parameter's valid times over every retained run,
    /// kept only where they differ from `valid_times` (#1005).
    parameter_times: HashMap<String, Arc<[DateTime<Utc>]>>,
    /// Per run, its own valid times, for a map naming it (#337).
    run_times: BTreeMap<DateTime<Utc>, RunTimes>,
    /// No time: what a run has for a parameter it lacks (#1451). One empty
    /// `Arc`, so a request clones it rather than allocating.
    no_times: Arc<[DateTime<Utc>]>,
}

/// One run's valid times: every step's, and the steps carrying each
/// parameter some of its steps lack (`partial_steps`).
#[derive(Debug, Clone, Default)]
struct RunTimes {
    every: Arc<[DateTime<Utc>]>,
    partial: HashMap<String, Arc<[DateTime<Utc>]>>,
}

impl Catalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// `parameter`'s own levels in `run`, bottom first (#1477); empty for a
    /// parameter the run does not carry at any level. From the snapshot.
    pub(crate) fn parameter_levels(&self, run: &DateTime<Utc>, parameter: &str) -> &[f64] {
        self.parameter_levels
            .get(run)
            .and_then(|levels| levels.get(parameter))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Get the latest (most recent) forecast run.
    pub fn latest_run(&self) -> Option<&ForecastRun> {
        self.runs.values().next_back()
    }

    /// Find the best run+step for a requested valid time.
    /// Prefers the most recent run that has a step close to the requested time.
    pub fn find_for_time(&self, valid_time: DateTime<Utc>) -> Option<(Step, &StepFile)> {
        // Try runs from most recent to oldest
        for run in self.runs.values().rev() {
            if let Some(result) = run.find_step_for_time(valid_time) {
                return Some(result);
            }
        }
        None
    }

    /// All unique valid times across all runs, sorted.
    pub fn all_valid_times(&self) -> Vec<DateTime<Utc>> {
        self.valid_times.clone()
    }

    /// Temporal extent (earliest, latest) across all valid times.
    pub fn temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.valid_times
            .first()
            .copied()
            .zip(self.valid_times.last().copied())
    }

    /// Parameters are unioned across the steps of every retained run: f000
    /// commonly lacks aggregates.
    pub fn surface_params(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.all_params_with_levels()
            .into_iter()
            .filter(|(_, levtype, level)| is_near_surface(levtype, *level))
            .map(|(param, _, _)| param)
            .filter(|p| seen.insert(p.clone()))
            .collect()
    }

    pub fn all_params(&self) -> Vec<String> {
        self.param_names.clone()
    }

    /// [`Self::all_params`] without a copy: the names EDR `parameter-name`
    /// is matched against (#1493).
    pub fn param_names(&self) -> &[String] {
        &self.param_names
    }

    /// All unique parameters with level info from every step of every
    /// retained run, the newest run's first (#1026).
    pub fn all_params_with_levels(&self) -> Vec<(String, String, Option<u32>)> {
        self.parameters.clone()
    }

    pub fn parameter_keys(&self, reference_time: &DateTime<Utc>) -> Option<&ParameterKeys> {
        self.parameter_keys.get(reference_time)
    }

    /// Each advertised parameter's canonical key in the newest run that has
    /// it: a parameter only an older run still has is described by that
    /// run's key (#1026).
    pub fn advertised_keys(&self) -> &ParameterKeys {
        &self.advertised_keys
    }

    /// Whether `run` has every one of `parameters` (at some step).
    pub fn run_has(&self, run: &ForecastRun, parameters: &[&str]) -> bool {
        let keys = self.parameter_keys.get(&run.reference_time);
        parameters
            .iter()
            .all(|name| keys.is_some_and(|keys| keys.contains_key(*name)))
    }

    /// `parameter`'s valid times over every retained run, when they are not
    /// the collection's ([`Self::all_valid_times`]): an `Arc` clone from the
    /// publication snapshot.
    pub fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
        self.parameter_times.get(parameter).cloned()
    }

    /// The valid times of run `run` for `parameter` (`None`: every step's),
    /// the steps carrying it where some of the run's steps lack it, none
    /// for a parameter the run lacks (#1451): an `Arc` clone from the
    /// publication snapshot. `None` for a run not retained.
    pub fn run_times(
        &self,
        parameter: Option<&str>,
        run: DateTime<Utc>,
    ) -> Option<Arc<[DateTime<Utc>]>> {
        let times = self.run_times.get(&run)?;
        let Some(parameter) = parameter else {
            return Some(times.every.clone());
        };
        let has = self
            .parameter_keys
            .get(&run)
            .is_some_and(|keys| keys.contains_key(parameter));
        if !has {
            return Some(self.no_times.clone());
        }
        Some(times.partial.get(parameter).unwrap_or(&times.every).clone())
    }

    /// Whether any retained run has `parameter`.
    pub fn has_parameter(&self, parameter: &str) -> bool {
        self.advertised_keys.contains_key(parameter)
    }

    /// The steps of `run` that carry every one of `parameters`; with none,
    /// every step. A parameter the run lacks leaves none. From the
    /// publication snapshot: the single-parameter case borrows its list.
    pub fn carried_steps<'a>(
        &'a self,
        run: &'a ForecastRun,
        parameters: &[&str],
    ) -> CarriedSteps<'a> {
        let keys = self.parameter_keys.get(&run.reference_time);
        let partial = self.partial_steps.get(&run.reference_time);
        let mut listed: Option<Cow<'a, [Step]>> = None;
        for &name in parameters {
            if !keys.is_some_and(|keys| keys.contains_key(name)) {
                return CarriedSteps::Listed(run, Cow::Borrowed(&[]));
            }
            let Some(steps) = partial.and_then(|partial| partial.get(name)) else {
                continue;
            };
            listed = Some(match listed {
                None => Cow::Borrowed(steps.as_slice()),
                Some(previous) => previous
                    .iter()
                    .copied()
                    .filter(|step| steps.binary_search(step).is_ok())
                    .collect(),
            });
        }
        match listed {
            Some(steps) => CarriedSteps::Listed(run, steps),
            None => CarriedSteps::Every(run),
        }
    }

    /// Per run, the steps carrying each of its parameters, for the
    /// parameters some steps lack: one pass over each step's messages.
    fn build_partial_steps(&self) -> BTreeMap<DateTime<Utc>, HashMap<String, Vec<Step>>> {
        self.runs
            .iter()
            .map(|(reference_time, run)| {
                let mut carried: HashMap<&str, Vec<Step>> = HashMap::new();
                if let Some(keys) = self.parameter_keys.get(reference_time) {
                    for (&step, file) in &run.steps {
                        for message in &file.messages {
                            let Some((name, key)) = keys.get_key_value(&message.param) else {
                                continue;
                            };
                            if !(self.any_level || key.matches(message)) {
                                continue;
                            }
                            let steps = carried.entry(name.as_str()).or_default();
                            if steps.last() != Some(&step) {
                                steps.push(step);
                            }
                        }
                    }
                }
                let partial = carried
                    .into_iter()
                    .filter(|(_, steps)| steps.len() != run.steps.len())
                    .map(|(name, steps)| (name.to_owned(), steps))
                    .collect();
                (*reference_time, partial)
            })
            .collect()
    }

    /// Each run's own valid times, and its partial parameters' (#337).
    fn build_run_times(&self) -> BTreeMap<DateTime<Utc>, RunTimes> {
        self.runs
            .iter()
            .map(|(&reference_time, run)| {
                let valid = |step: &Step| step.valid_time(reference_time);
                let partial = self
                    .partial_steps
                    .get(&reference_time)
                    .into_iter()
                    .flatten()
                    .map(|(name, steps)| (name.clone(), steps.iter().map(valid).collect()))
                    .collect();
                let times = RunTimes {
                    every: run.valid_times().into(),
                    partial,
                };
                (reference_time, times)
            })
            .collect()
    }

    /// The advertised parameters' own valid-time axes: the union over runs
    /// of the steps carrying each, kept where it is not `valid_times`.
    fn build_parameter_times(&self) -> HashMap<String, Arc<[DateTime<Utc>]>> {
        self.param_names
            .iter()
            .filter_map(|name| {
                let mut times: Vec<DateTime<Utc>> = self
                    .runs
                    .values()
                    .flat_map(|run| {
                        let steps: Vec<Step> = match self.carried_steps(run, &[name]) {
                            CarriedSteps::Every(run) => run.steps.keys().copied().collect(),
                            CarriedSteps::Listed(_, steps) => steps.into_owned(),
                        };
                        steps
                            .into_iter()
                            .map(move |step| step.valid_time(run.reference_time))
                    })
                    .collect();
                times.sort_unstable();
                times.dedup();
                (times != self.valid_times).then(|| (name.clone(), Arc::from(times)))
            })
            .collect()
    }

    /// Call after modifying runs, before publishing the immutable snapshot.
    /// Request-time metadata and cache keys must not scan forecast steps.
    pub fn refresh_metadata(&mut self) {
        self.valid_times = self
            .runs
            .values()
            .flat_map(ForecastRun::valid_times)
            .collect();
        self.valid_times.sort_unstable();
        self.valid_times.dedup();
        // This keys process-local caches, not persistent IDs or public ETags.
        // A content hash preserves hits on no-op rebuilds and cannot reset to
        // an old revision counter when an evicted family reappears.
        let mut hasher = DefaultHasher::new();
        self.runs.hash(&mut hasher);
        self.content_version = hasher.finish().max(1);
        self.parameters.clear();
        self.param_names.clear();
        self.parameter_keys = self
            .runs
            .iter()
            .map(|(&reference_time, run)| {
                let mut chosen: BTreeMap<&str, &MessageEntry> = BTreeMap::new();
                for message in run.steps.values().flat_map(|sf| &sf.messages) {
                    chosen
                        .entry(&message.param)
                        .and_modify(|current| {
                            if message.preference() < current.preference() {
                                *current = message;
                            }
                        })
                        .or_insert(message);
                }
                (
                    reference_time,
                    chosen
                        .into_iter()
                        .map(|(name, m)| (name.to_owned(), m.key()))
                        .collect(),
                )
            })
            .collect();
        self.partial_steps = self.build_partial_steps();
        self.run_times = self.build_run_times();
        // Every retained run's parameters, newest first (#1026): while a new
        // run has only its analysis, its windows and maxima, and anything
        // else only older runs still have, stay advertised, and in the same
        // order once the new run has them.
        let mut advertised = ParameterKeys::new();
        for keys in self.parameter_keys.values().rev() {
            for (name, key) in keys {
                advertised
                    .entry(name.clone())
                    .or_insert_with(|| key.clone());
            }
        }
        self.advertised_keys = advertised;
        let mut seen = HashSet::new();
        for m in self
            .runs
            .values()
            .rev()
            .flat_map(|run| run.steps.values())
            .flat_map(|sf| &sf.messages)
        {
            if seen.insert((&m.param, &m.levtype, m.level)) {
                self.parameters
                    .push((m.param.clone(), m.levtype.clone(), m.level));
            }
        }
        let mut seen = HashSet::new();
        self.param_names = self
            .parameters
            .iter()
            .map(|(name, _, _)| name)
            .filter(|name| seen.insert(*name))
            .cloned()
            .collect();
        self.parameter_times = self.build_parameter_times();
    }

    pub fn refresh_families(&mut self, enabled: &[GribLevelType]) {
        self.families.clear();
        for &family in enabled {
            let mut catalog = Catalog::new();
            for (&rt, run) in &self.runs {
                let mut steps = BTreeMap::new();
                let mut levels = std::collections::BTreeSet::new();
                let mut by_parameter: HashMap<&str, std::collections::BTreeSet<u32>> =
                    HashMap::new();
                for (&step, file) in &run.steps {
                    let messages: Vec<_> = file
                        .messages
                        .iter()
                        .filter(|m| m.level_type() == Some(family))
                        .cloned()
                        .collect();
                    if messages.is_empty() {
                        continue;
                    }
                    if family != GribLevelType::Single {
                        levels.extend(messages.iter().filter_map(|m| m.level));
                        for m in file
                            .messages
                            .iter()
                            .filter(|m| m.level_type() == Some(family))
                        {
                            if let Some(level) = m.level {
                                by_parameter.entry(&m.param).or_default().insert(level);
                            }
                        }
                    }
                    steps.insert(
                        step,
                        StepFile {
                            grib_url: file.grib_url.clone(),
                            messages,
                            unpublished: file
                                .unpublished
                                .iter()
                                .filter(|key| key.level_type() == Some(family))
                                .cloned()
                                .collect(),
                        },
                    );
                }
                if !steps.is_empty() {
                    catalog.runs.insert(
                        rt,
                        ForecastRun {
                            reference_time: rt,
                            steps,
                        },
                    );
                    // Bottom first: largest pressure / largest model level.
                    let levels: Vec<_> = levels.into_iter().rev().map(f64::from).collect();
                    catalog.levels.insert(rt, levels);
                    let by_parameter = by_parameter
                        .into_iter()
                        .map(|(name, levels)| {
                            let levels = levels.into_iter().rev().map(f64::from).collect();
                            (name.to_string(), levels)
                        })
                        .collect();
                    catalog.parameter_levels.insert(rt, by_parameter);
                }
            }
            let levels: std::collections::BTreeSet<_> = catalog
                .levels
                .values()
                .flatten()
                .map(|&v| v as u32)
                .collect();
            catalog.vertical_levels = levels.into_iter().rev().map(f64::from).collect();
            catalog.any_level = family != GribLevelType::Single;
            catalog.refresh_metadata();
            self.families.insert(family, Arc::new(catalog));
        }
    }

    /// Apply `max_runs` eviction (#1562): keep the newest `max_runs` runs
    /// that have finished publishing, and on top of them the newest run
    /// while it is still `publishing`. The flag is about the newest run by
    /// construction (the poll's `Publication` tracks no other), so the runs
    /// kept are always the newest `max_runs + 1`: a run with its first
    /// steps adds to the runs that cover the horizon until it has them all,
    /// instead of replacing the oldest. Returns the runs evicted, oldest
    /// first: the scan reads their listed index files no more (#1567).
    pub fn evict(&mut self, max_runs: usize, publishing: bool) -> Vec<ForecastRun> {
        let keep = max_runs.saturating_add(usize::from(publishing));
        let mut evicted = Vec::new();
        while self.runs.len() > keep {
            evicted.extend(self.runs.pop_first().map(|(_, run)| run));
        }
        evicted
    }
}

#[cfg(test)]
fn parse_reference_time(date: &str, time: &str) -> Option<DateTime<Utc>> {
    let nd = NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    let nt = NaiveTime::parse_from_str(time, "%H%M").ok()?;
    Some(nd.and_time(nt).and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_step_respects_actual_extent_and_fractional_hours() {
        let reference_time = parse_reference_time("20260405", "0000").unwrap();
        let run = ForecastRun {
            reference_time,
            steps: [3, 6]
                .map(Step::hours)
                .into_iter()
                .map(|step| {
                    (
                        step,
                        StepFile {
                            grib_url: "unused".into(),
                            messages: vec![],
                            unpublished: Vec::new(),
                        },
                    )
                })
                .collect(),
        };
        let at = |minutes| reference_time + chrono::Duration::minutes(minutes);
        assert!(run.find_step_for_time(at(179)).is_none());
        assert!(run.find_step_for_time(at(361)).is_none());
        assert_eq!(run.find_step_for_time(at(180)).unwrap().0, Step::hours(3));
        assert_eq!(run.find_step_for_time(at(270)).unwrap().0, Step::hours(3)); // tie
        assert_eq!(run.find_step_for_time(at(271)).unwrap().0, Step::hours(6));
        assert_eq!(run.find_step_for_time(at(360)).unwrap().0, Step::hours(6));
    }

    /// The parsers bound the step, so no index gives one like this; one that
    /// got here some other way must not panic a poll or a request.
    #[test]
    fn a_step_past_the_calendar_does_not_panic() {
        let reference_time = DateTime::<Utc>::MAX_UTC - chrono::Duration::hours(7);
        let file = StepFile {
            grib_url: "unused".into(),
            messages: vec![],
            unpublished: Vec::new(),
        };
        let run = ForecastRun {
            reference_time,
            steps: BTreeMap::from([
                (Step::hours(6), file.clone()),
                (Step::minutes(u32::MAX), file),
            ]),
        };
        let six = reference_time + chrono::Duration::hours(6);
        assert_eq!(run.valid_times(), [six, DateTime::<Utc>::MAX_UTC]);
        assert_eq!(run.steps_within(six, six).count(), 1);
        assert_eq!(run.find_step_for_time(six).unwrap().0, Step::hours(6));
        let carried = CarriedSteps::Every(&run);
        assert!(carried.covers(six));
        assert_eq!(carried.nearest(six).unwrap().0, Step::hours(6));
        let mut catalog = Catalog::default();
        catalog.runs.insert(reference_time, run);
        catalog.refresh_metadata();
        assert_eq!(catalog.all_valid_times().first(), Some(&six));
    }

    #[test]
    fn parse_ref_time() {
        let dt = parse_reference_time("20260405", "0000").unwrap();
        assert_eq!(dt.to_rfc3339(), "2026-04-05T00:00:00+00:00");

        let dt = parse_reference_time("20260405", "1200").unwrap();
        assert_eq!(dt.to_rfc3339(), "2026-04-05T12:00:00+00:00");
    }

    #[test]
    fn is_near_surface_cases() {
        let sfc = MessageEntry {
            source_url: None,
            step_kind: crate::wgrib2_index::StepKind::Instant,
            param: "msl".into(),
            levtype: "sfc".into(),
            level: None,
            offset: 0,
            length: Some(1),
            at_most: None,
        };
        assert!(sfc.is_near_surface());

        let hag2 = MessageEntry {
            levtype: "hag".into(),
            level: Some(2),
            ..sfc.clone()
        };
        assert!(hag2.is_near_surface());

        let hag100 = MessageEntry {
            levtype: "hag".into(),
            level: Some(100),
            ..sfc.clone()
        };
        assert!(hag100.is_near_surface());

        let hag500 = MessageEntry {
            levtype: "hag".into(),
            level: Some(500),
            ..sfc.clone()
        };
        assert!(!hag500.is_near_surface());

        let pl850 = MessageEntry {
            levtype: "pl".into(),
            level: Some(850),
            ..sfc.clone()
        };
        assert!(!pl850.is_near_surface());

        let ml1 = MessageEntry {
            levtype: "ml".into(),
            level: Some(1),
            ..sfc.clone()
        };
        assert!(!ml1.is_near_surface());
    }

    #[test]
    fn catalog_eviction() {
        use chrono::Datelike;
        let mut catalog = Catalog::new();
        for day in 1..=5 {
            let dt = parse_reference_time(&format!("202604{day:02}"), "0000").unwrap();
            catalog.runs.insert(
                dt,
                ForecastRun {
                    reference_time: dt,
                    steps: BTreeMap::new(),
                },
            );
        }
        assert_eq!(catalog.runs.len(), 5);
        let days = |catalog: &Catalog| catalog.runs.keys().map(|t| t.day()).collect::<Vec<_>>();
        // While the newest publishes, it is kept on top of the two newest
        // runs that have finished (#1562).
        let evicted_days = |evicted: Vec<ForecastRun>| {
            evicted
                .iter()
                .map(|run| run.reference_time.day())
                .collect::<Vec<_>>()
        };
        assert_eq!(evicted_days(catalog.evict(2, true)), [1, 2]);
        assert_eq!(days(&catalog), [3, 4, 5]);
        // Once it has finished, it is one of them.
        assert_eq!(evicted_days(catalog.evict(2, false)), [3]);
        assert_eq!(days(&catalog), [4, 5]);
        assert!(catalog.evict(2, true).is_empty());
        assert_eq!(days(&catalog), [4, 5], "nothing to keep on top");
    }
}
