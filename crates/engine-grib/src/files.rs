//! Sources without index files, `[grib.files]`: one GRIB2 message a file,
//! one file per parameter (and level) and forecast step, on a server that
//! may not be listable. DWD's open data and the MSC Datamart publish this
//! way.
//!
//! `ds_storage::discovery::TemplateProber` finds the files by name; which
//! names there are is configuration. A file's name gives the run, the step
//! and which configured parameter it is. What the message is, its level,
//! unit and statistic, its own header says: one file's header is read per
//! parameter and level, once, before its files are catalogued.
//!
//! The catalog is a function of the files found ([`catalog_of`] over
//! [`FileField`]s), built anew by each scan. A run joins it whole. Renders
//! and queries read the catalog, and do not know how a file was found.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use ds_core::config::{GribConfig, GribFilesConfig, GribFilesToken};
use ds_core::error::DataServerError;
use ds_storage::discovery::{
    ProbedFile, Schedule, Settling, TemplateParameter, TemplateProber, TemplateSpec, TimeWindow,
    DEFAULT_MIN_AGE, DEFAULT_RUN_GRACE,
};

use crate::catalog::{Catalog, ForecastRun, MessageEntry, StepFile};
use crate::metadata::{self, MessageMetadata};
use crate::step::Step;
use crate::wgrib2_index::StepKind;
use crate::GribEngine;

/// The most requests in flight to one HTTP host, over every collection on
/// it; background work holds at most half of them. engine-netcdf's limit.
const HOST_REQUEST_LIMIT: usize = 8;

/// The polls the first scan makes, until a run is published: one finds the
/// sentinels, one the newest runs' files.
const INITIAL_PROBE_ROUNDS: usize = 3;

/// The HEADs a poll may make past one run's files: other runs' sentinels.
const SPARE_HEADS: usize = 64;

/// Code Table 4.5 surface types.
const ISOBARIC: u8 = 100;
const ABOVE_GROUND: u8 = 103;
const HYBRID: u8 = 105;

/// The files of a `[grib.files]` source.
pub(crate) struct FileSource {
    /// In the order of the prober's parameters.
    tokens: Vec<GribFilesToken>,
    state: Mutex<State>,
}

struct State {
    prober: TemplateProber,
    /// The level each parameter's messages state, by position in `tokens`,
    /// as a catalog's `levtype` and `level`; `Err` for a parameter that
    /// cannot be served, logged once.
    levels: BTreeMap<usize, Result<(String, Option<u32>), ()>>,
}

impl FileSource {
    /// The source `files` describes, and its store. No request is made.
    pub(crate) fn new(
        collection_id: &str,
        config: &GribConfig,
        files: &GribFilesConfig,
    ) -> Result<(ds_storage::DataStore, Self), DataServerError> {
        let invalid = |why: String| {
            DataServerError::Config(format!("Collection '{collection_id}': [grib.files] {why}"))
        };
        let data_path = config
            .data_path
            .as_deref()
            .ok_or_else(|| invalid("needs 'data_path'".into()))?;
        let lower = data_path.to_ascii_lowercase();
        let (store, base) = if lower.starts_with("http://") || lower.starts_with("https://") {
            ds_storage::build_http_store_limited(data_path, HOST_REQUEST_LIMIT)?
        } else {
            ds_storage::build_store(data_path)?
        };
        let tokens = files.expanded().map_err(invalid)?;
        let run_files: usize = tokens.iter().map(|token| token.leads.len()).sum();
        let duration = |value: Option<&str>, default| match value {
            Some(value) => ds_core::datetime::parse_iso8601_duration(value),
            None => Ok(default),
        };
        let window = files.run_window.as_deref();
        let window = window.unwrap_or(GribFilesConfig::DEFAULT_RUN_WINDOW);
        let defaults = TemplateSpec::new(
            base.as_ref(),
            files.filename_template.clone(),
            Schedule::Runs {
                run_hours: config.effective_run_hours().to_vec(),
            },
            collection_id,
        );
        let spec = TemplateSpec {
            parameters: tokens
                .iter()
                .map(|token| TemplateParameter {
                    token: token.token.clone(),
                    leads: token.leads.clone(),
                })
                .collect(),
            prefix_pattern: files.prefix_pattern.clone(),
            time_window: Some(TimeWindow::parse(window)?),
            max_seen_slots: config.max_runs,
            max_heads_per_poll: defaults.max_heads_per_poll.max(run_files + SPARE_HEADS),
            settling: Settling::Stable {
                min_age: duration(files.min_age.as_deref(), DEFAULT_MIN_AGE)?,
            },
            run_grace: duration(files.run_grace.as_deref(), DEFAULT_RUN_GRACE)?,
            ..defaults
        };
        let source = Self {
            tokens,
            state: Mutex::new(State {
                prober: TemplateProber::new(spec)?,
                levels: BTreeMap::new(),
            }),
        };
        Ok((store, source))
    }

    /// The catalog entry of `file`, a file of the parameter at `index`, at
    /// the level its messages state.
    fn entry(&self, index: usize, file: &ProbedFile, level: (String, Option<u32>)) -> MessageEntry {
        MessageEntry {
            source_url: Some(Arc::from(file.key.as_str())),
            param: self.tokens[index].name.clone(),
            step_kind: StepKind::Instant,
            levtype: level.0,
            level: level.1,
            offset: 0,
            length: Some(file.version.size),
        }
    }
}

/// The catalog's level type and level of the surface a message states, as
/// the index parsers name them; `Err` names one that has none.
fn level_of(message: &MessageMetadata) -> Result<(String, Option<u32>), String> {
    let kind = message.first_surface_type;
    let whole = |scale: f64| {
        let value = message.first_surface_value.unwrap_or(f64::NAN) / scale;
        let level = value.round();
        ((value - level).abs() < 1e-6 && (0.0..=f64::from(u32::MAX)).contains(&level))
            .then_some(level as u32)
    };
    let named = match kind {
        1 => "sfc",
        2 => "cloud_base",
        3 => "cloud_top",
        4 => "zero_isotherm",
        5 => "adiabatic_condensation",
        6 => "max_wind",
        7 => "tropopause",
        8 => "top_of_atmosphere",
        10 => "atmosphere",
        101 => "msl",
        // The parameters' levels are integers, pressure in hPa.
        ISOBARIC | ABOVE_GROUND | HYBRID => {
            let (levtype, scale) = match kind {
                ISOBARIC => ("pl", 100.0),
                ABOVE_GROUND => ("hag", 1.0),
                _ => ("ml", 1.0),
            };
            return match whole(scale) {
                Some(level) => Ok((levtype.into(), Some(level))),
                None => Err(format!(
                    "level {:?} of surface type {kind} is not a whole number",
                    message.first_surface_value
                )),
            };
        }
        // A surface of its own: never taken for the ground.
        _ => {
            let value = message.first_surface_value;
            let value = value.map_or_else(String::new, |value| format!(":{value}"));
            return Ok((format!("surface-type-{kind}{value}"), None));
        }
    };
    Ok((named.into(), None))
}

/// One file known to hold one field: what a catalog is built from, however
/// the file was found. The prober names files today; a source told of files
/// another way (a notification naming a URL and its size) gives the same.
pub(crate) struct FileField {
    pub run: DateTime<Utc>,
    pub step: Step,
    /// The whole file: its key as `source_url`, offset 0, its size.
    pub message: MessageEntry,
}

/// The catalog of `fields`, those with a valid time `keep` accepts, one
/// step file per run and step. Its metadata is not computed yet.
pub(crate) fn catalog_of(
    fields: impl IntoIterator<Item = FileField>,
    keep: impl Fn(DateTime<Utc>) -> bool,
) -> Catalog {
    let mut catalog = Catalog::new();
    for FileField { run, step, message } in fields {
        if !keep(step.valid_time(run)) {
            continue;
        }
        let forecast = catalog.runs.entry(run).or_insert_with(|| ForecastRun {
            reference_time: run,
            steps: BTreeMap::new(),
        });
        let file = forecast.steps.entry(step).or_insert_with(|| StepFile {
            grib_url: message.source_url.as_deref().unwrap_or_default().into(),
            messages: Vec::new(),
        });
        file.messages.push(message);
    }
    catalog
}

impl GribEngine {
    /// One scan of a `[grib.files]` source at `now`: probe for files, read
    /// the header of each parameter not seen before, and publish the
    /// catalog of the runs found. A source that cannot be reached keeps the
    /// catalog served.
    pub(crate) fn scan_files(
        &self,
        files: &FileSource,
        now: DateTime<Utc>,
    ) -> Result<(), DataServerError> {
        let store = self.source.store.clone().for_background();
        let previous = self.source.catalog.load_full();
        let mut state = files.state.lock().unwrap_or_else(|e| e.into_inner());
        let rounds = if previous.runs.is_empty() {
            INITIAL_PROBE_ROUNDS
        } else {
            1
        };
        for _ in 0..rounds {
            let report = state.prober.poll(&store, now)?;
            for run in &report.published {
                tracing::info!(
                    "Collection '{}': found the {} run",
                    self.collection_id,
                    ds_core::instances::format_instance_id(*run)
                );
            }
            if report.heads > 0 && report.failed == report.heads {
                return Err(DataServerError::Storage(format!(
                    "none of {} files could be looked up",
                    report.heads
                )));
            }
            if !report.published.is_empty() {
                break;
            }
        }
        let found = state.prober.files();
        self.read_levels(files, &store, &found, &mut state.levels);

        let window = self.source.time_window.as_ref().map(|w| w.to_range(now));
        let fields = found.iter().filter_map(|file| {
            let index = file.parameter?;
            let level = state.levels.get(&index)?.as_ref().ok()?;
            Some(FileField {
                run: file.time,
                step: Step::hours(file.lead?),
                message: files.entry(index, file, level.clone()),
            })
        });
        let mut catalog = catalog_of(fields, |valid| {
            window.is_none_or(|(start, end)| (start..=end).contains(&valid))
        });
        drop(state);
        // The prober publishes a run whole, so none is still publishing.
        if let Some(max_runs) = self.source.config.max_runs {
            catalog.evict(max_runs, false);
        }
        catalog.refresh_metadata();
        if catalog.content_version == previous.content_version {
            // Nothing new; a metadata probe that failed is tried again.
            self.probe_new_parameters();
            return Ok(());
        }
        tracing::info!(
            "Collection '{}': catalog updated: {} runs, {} total steps",
            self.collection_id,
            catalog.runs.len(),
            catalog
                .runs
                .values()
                .map(|run| run.steps.len())
                .sum::<usize>()
        );
        let level_types = self.source.config.level_types.as_deref();
        catalog.refresh_families(level_types.unwrap_or_default());
        self.publish_catalog(catalog);
        self.probe_new_parameters();
        self.prewarm_new_steps(&previous);
        Ok(())
    }

    /// Read one header of each parameter in `found` whose level is not
    /// known, from its newest file. A read that fails is made again by the
    /// next scan; until then the parameter's files are not served.
    fn read_levels(
        &self,
        files: &FileSource,
        store: &ds_storage::DataStore,
        found: &[ProbedFile],
        levels: &mut BTreeMap<usize, Result<(String, Option<u32>), ()>>,
    ) {
        let mut newest: BTreeMap<usize, &ProbedFile> = BTreeMap::new();
        for file in found {
            if let Some(index) = file.parameter.filter(|index| !levels.contains_key(index)) {
                newest.insert(index, file);
            }
        }
        let entries: Vec<(usize, MessageEntry)> = newest
            .iter()
            .map(|(&index, file)| (index, files.entry(index, file, ("sfc".into(), None))))
            .collect();
        let reads: Vec<(&str, &MessageEntry)> = entries
            .iter()
            .map(|(_, entry)| (entry.source_url.as_deref().unwrap_or_default(), entry))
            .collect();
        for ((index, entry), result) in entries.iter().zip(metadata::read_batch(store, &reads)) {
            let url = entry.source_url.as_deref().unwrap_or_default();
            let metadata::Header { message, length } = match result {
                Ok(header) => header,
                Err(e) => {
                    tracing::warn!(
                        "Collection '{}': cannot read the header of `{url}`, '{}' waits for the \
                         next scan: {e}",
                        self.collection_id,
                        entry.param
                    );
                    continue;
                }
            };
            let served = if Some(length) != entry.length {
                Err("the file holds more than one message".into())
            } else {
                level_of(&message)
            };
            // Two entries of one name at one level would shadow each other.
            let served = served.and_then(|level| {
                let same = |(other, known): (&usize, &Result<_, ()>)| {
                    files.tokens[*other].name == entry.param && known.as_ref() == Ok(&level)
                };
                match levels.iter().find(|&(other, known)| same((other, known))) {
                    Some((other, _)) => Err(format!(
                        "'{}' is the same parameter at the same level",
                        files.tokens[*other].token
                    )),
                    None => Ok(level),
                }
            });
            match &served {
                Ok(level) => {
                    let entry = MessageEntry {
                        levtype: level.0.clone(),
                        level: level.1,
                        ..entry.clone()
                    };
                    self.populate_message_metadata(&entry.key(), &message, entry.step_kind);
                }
                Err(why) => tracing::warn!(
                    "Collection '{}': '{}' is not served, from `{url}`: {why}",
                    self.collection_id,
                    entry.param
                ),
            }
            levels.insert(*index, served.map_err(|_| ()));
        }
    }
}
