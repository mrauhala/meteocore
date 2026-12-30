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
//! Fields on an unstructured grid need its cell centres, which
//! `[grib.files.mesh]` names two files of ([`crate::mesh`]). They are looked
//! for with each run's files; a run whose grid is not loaded yet is not
//! catalogued, and a grid is loaded once however many runs are on it.
//!
//! The catalog is a function of the files found ([`catalog_of`] over
//! [`FileField`]s), built anew by each scan. A run joins it whole. Renders
//! and queries read the catalog, and do not know how a file was found.
//!
//! With `[grib.wis2]` notifications name the files as they are published
//! ([`crate::wis2`]): a run then joins the catalog step by step, each step
//! once all its files are there, and the scans find what was not announced.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use ds_core::config::{GribConfig, GribFilesConfig, GribFilesMesh, GribFilesToken};
use ds_core::error::DataServerError;
use ds_core::resample::UnstructuredGrid;
use ds_storage::discovery::{
    ProbeReport, ProbedFile, Schedule, Settling, TemplateParameter, TemplateProber, TemplateSpec,
    TimeWindow, DEFAULT_MIN_AGE, DEFAULT_RUN_GRACE,
};

use ds_storage::object_store::path::Path;
use ds_storage::FetchBudget;

use crate::catalog::{Catalog, ForecastRun, MessageEntry, StepFile, MAX_MESSAGE_LEN};
use crate::mesh::MeshId;
use crate::metadata::{self, MessageMetadata};
use crate::reader;
use crate::step::Step;
use crate::wgrib2_index::StepKind;
use crate::wis2::Wis2Source;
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
    /// After them come the longitude and the latitude file of `mesh`.
    tokens: Vec<GribFilesToken>,
    mesh: Option<GribFilesMesh>,
    /// The notifications of its files, `[grib.wis2]`.
    wis2: Option<Wis2Source>,
    state: Mutex<State>,
}

struct State {
    prober: TemplateProber,
    /// The level each parameter's messages state, by position in `tokens`,
    /// as a catalog's `levtype` and `level`; `Err` for a parameter that
    /// cannot be served, logged once.
    levels: BTreeMap<usize, Result<(String, Option<u32>), ()>>,
    /// The unstructured grid of each run found, once loaded.
    meshes: BTreeMap<DateTime<Utc>, MeshId>,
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
        let mut parameters: Vec<TemplateParameter> = tokens
            .iter()
            .map(|token| TemplateParameter {
                token: token.token.clone(),
                leads: token.leads.clone(),
            })
            .collect();
        for token in files.mesh.iter().flat_map(|m| [&m.longitude, &m.latitude]) {
            parameters.push(TemplateParameter {
                token: token.clone(),
                leads: files.mesh.iter().map(|mesh| mesh.lead).collect(),
            });
        }
        let run_files: usize = parameters.iter().map(|p| p.leads.len()).sum();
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
            parameters,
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
        let wis2 = config
            .wis2
            .as_ref()
            .map(|wis2| {
                Wis2Source::new(wis2, data_path, base, config.collection_ids(collection_id))
            })
            .transpose()?;
        let source = Self {
            tokens,
            mesh: files.mesh.clone(),
            wis2,
            state: Mutex::new(State {
                prober: TemplateProber::new(spec)?,
                levels: BTreeMap::new(),
                meshes: BTreeMap::new(),
            }),
        };
        Ok((store, source))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn wis2(&self) -> Option<&Wis2Source> {
        self.wis2.as_ref()
    }

    /// Run `f` on the prober. Never waits for I/O unless a scan runs, which
    /// the one poll loop calling both rules out.
    pub(crate) fn with_prober<T>(&self, f: impl FnOnce(&mut TemplateProber) -> T) -> T {
        f(&mut self.lock().prober)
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
        let mut state = files.lock();
        let rounds = if self.source.catalog.load().runs.is_empty() {
            INITIAL_PROBE_ROUNDS
        } else {
            1
        };
        for _ in 0..rounds {
            let report = state.prober.poll(&store, now)?;
            self.log_found(&report);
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
        self.publish_files(files, state, &store, now);
        Ok(())
    }

    /// Publish the catalog of the files announced since the last scan
    /// (`[grib.wis2]`), without looking for any.
    pub(crate) fn publish_announced(&self, files: &FileSource, now: DateTime<Utc>) {
        let store = self.source.store.clone().for_background();
        let mut state = files.lock();
        let report = state.prober.publish_announced(now);
        self.log_found(&report);
        self.publish_files(files, state, &store, now);
    }

    fn log_found(&self, report: &ProbeReport) {
        for run in &report.published {
            tracing::info!(
                "Collection '{}': found the {} run",
                self.collection_id,
                ds_core::instances::format_instance_id(*run)
            );
        }
    }

    /// Publish the catalog of the files found, where it differs from the one
    /// served. A run is served once it is whole; one whose files are
    /// announced, from its first whole step on.
    fn publish_files(
        &self,
        files: &FileSource,
        mut guard: MutexGuard<'_, State>,
        store: &ds_storage::DataStore,
        now: DateTime<Utc>,
    ) {
        let state = &mut *guard;
        let previous = self.source.catalog.load_full();
        let mut found = match files.wis2 {
            Some(_) => state.prober.whole_leads(),
            None => state.prober.files(),
        };
        if let Some(mesh) = &files.mesh {
            self.load_meshes(files, mesh, store, &found, state);
            found.retain(|file| {
                file.parameter
                    .is_some_and(|index| index < files.tokens.len())
                    && state.meshes.contains_key(&file.time)
            });
        }
        self.read_levels(files, store, &found, &mut state.levels);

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
        // A run still arriving is kept on top of `max_runs`, so its first
        // steps do not evict the run that covers the rest of the horizon.
        let newest = catalog.runs.last_key_value().map(|(&run, _)| run);
        let arriving = newest.is_some_and(|run| !state.prober.is_published(run));
        if let Some(max_runs) = self.source.config.max_runs {
            catalog.evict(max_runs, arriving);
        }
        catalog.refresh_metadata();
        if catalog.content_version == previous.content_version {
            // Nothing new; a metadata probe that failed is tried again.
            drop(guard);
            self.probe_new_parameters();
            return;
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
        if files.mesh.is_some() {
            // Only now: the catalog replaced may have held runs on them.
            let used = state.meshes.values().copied().collect();
            self.source.undecodable.meshes.retain(&used);
        }
        drop(guard);
        self.probe_new_parameters();
        self.prewarm_new_steps(&previous);
    }

    /// Learn the unstructured grid of each of the newest runs in `found`
    /// from its longitude file's header, and load a grid not held yet from
    /// the run's two files. A run whose files cannot be read, or do not hold
    /// one grid's centres, stays out of `known`, and is tried again.
    fn load_meshes(
        &self,
        files: &FileSource,
        mesh: &GribFilesMesh,
        store: &ds_storage::DataStore,
        found: &[ProbedFile],
        state: &mut State,
    ) {
        let State { prober, meshes, .. } = state;
        let known = meshes;
        // By run: its longitude and latitude files.
        let mut runs: BTreeMap<DateTime<Utc>, [Option<&ProbedFile>; 2]> = BTreeMap::new();
        for file in found {
            let run = runs.entry(file.time).or_default();
            let index = file.parameter.unwrap_or_default();
            if let Some(slot) = index
                .checked_sub(files.tokens.len())
                .and_then(|coordinate| run.get_mut(coordinate))
            {
                *slot = Some(file);
            }
        }
        known.retain(|run, _| runs.contains_key(run));
        let keep = self.source.config.max_runs.unwrap_or(usize::MAX);
        for (&run, coordinates) in runs.iter().rev().take(keep) {
            if known.contains_key(&run) {
                continue;
            }
            let loaded = match coordinates {
                [Some(longitude), Some(latitude)] => self.mesh_of(mesh, store, longitude, latitude),
                // They have yet to be announced.
                _ if !prober.is_published(run) => continue,
                _ => Err(DataServerError::Engine("it has no cell centres".into())),
            };
            match loaded {
                Ok(id) => {
                    known.insert(run, id);
                }
                Err(e) => tracing::warn!(
                    "Collection '{}': the {} run waits for its unstructured grid: {e}",
                    self.collection_id,
                    ds_core::instances::format_instance_id(run)
                ),
            }
        }
    }

    /// The unstructured grid `longitude` and `latitude` hold the cell
    /// centres of, loaded if it is not yet.
    fn mesh_of(
        &self,
        mesh: &GribFilesMesh,
        store: &ds_storage::DataStore,
        longitude: &ProbedFile,
        latitude: &ProbedFile,
    ) -> Result<MeshId, DataServerError> {
        let path = |file: &ProbedFile| Path::from(file.key.as_str());
        let entry = MessageEntry {
            source_url: None,
            param: mesh.longitude.clone(),
            step_kind: StepKind::Instant,
            levtype: "sfc".into(),
            level: None,
            offset: 0,
            length: Some(longitude.version.size),
        };
        let meshes = &self.source.undecodable.meshes;
        let header = metadata::read_header(store, &path(longitude), &entry)?;
        if let Some(id) = header.mesh.filter(|&id| meshes.get(id).is_some()) {
            return Ok(id);
        }
        let started = std::time::Instant::now();
        let read = |file: &ProbedFile, name: &str| {
            if file.version.size > MAX_MESSAGE_LEN {
                return Err(DataServerError::Engine(format!("{name} is too large")));
            }
            let bytes = store.get_with_budget(&path(file), FetchBudget::Background)?;
            reader::decode_cells(&bytes, name)
        };
        let (id, lon) = read(longitude, &mesh.longitude)?;
        let (other, lat) = read(latitude, &mesh.latitude)?;
        if id != other {
            return Err(DataServerError::Engine(
                "its longitudes and latitudes are of two grids".into(),
            ));
        }
        let grid = UnstructuredGrid::new(&lon, &lat, mesh.step).map_err(DataServerError::Engine)?;
        let lattice = grid.lattice();
        tracing::info!(
            "Collection '{}': loaded unstructured grid {id}: {} cells, served on {} x {} nodes, \
             {:.1} MB, in {:.1} s",
            self.collection_id,
            grid.cells(),
            lattice.nx,
            lattice.ny,
            grid.heap_bytes() as f64 / 1e6,
            started.elapsed().as_secs_f64()
        );
        meshes.insert(id, grid);
        Ok(id)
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
            let metadata::Header {
                message,
                length,
                mesh,
            } = match result {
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
            } else if mesh.is_some_and(|id| self.source.undecodable.meshes.get(id).is_none()) {
                Err("it is on an unstructured grid [grib.files.mesh] does not locate".into())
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
