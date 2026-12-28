//! CF-NetCDF gridded forecasts and analyses (#1067), served through WMS,
//! OGC API Maps and Tiles, and OGC API EDR position, area, radius,
//! trajectory and cube queries ([`edr`]).
//!
//! One collection is one file family, such as MEPS's per-lead surface files:
//! every file carries the collection's variables on one grid, its valid
//! times in `time` and its model run in `forecast_reference_time`. The poll
//! loop finds the files, in a local directory or by probing an HTTP server
//! for the names a template gives, or by looking them up in its THREDDS
//! catalogs ([`remote`], [`Finder`]), opens each new file once
//! and keeps its handle while the catalog keeps the file
//! ([`catalog::OpenFile`]); a render reads one 2-D field through the
//! engine-wide field cache ([`field`]) and resamples it with
//! `ds_core::resample::SourceGrid`. A remote file is read in place by HTTP
//! range, never downloaded whole, or through OPeNDAP, one hyperslab per
//! field ([`opendap`], #1264). A family on a CF pressure axis (MEPS's
//! `pl` files) serves its levels as the collection's vertical axis, in hPa,
//! bottom first: one field is one level ([`catalog::Layout::map_level`],
//! [`catalog::Layout::query_levels`]). A variable accumulated since the run
//! start (`<name>_acc` in mm, MEPS's precipitation) also gives `<name>`, its
//! amount per step, differenced from two sampled fields of one run
//! ([`catalog::PerStep`], #1165).

mod arrivals;
mod catalog;
mod catalog_state;
mod dap;
pub mod decode_budget;
mod discover;
mod edr;
mod field;
mod ingest;
mod io;
mod opendap;
mod remote;
#[cfg(test)]
mod scan_tests;
mod source;
#[cfg(test)]
mod test_server;

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_core::config::{NetcdfAccess, NetcdfConfig};
use ds_core::deadline;
use ds_core::error::DataServerError;
use ds_core::geo::GeoTransform;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};
use ds_core::resample::OutputMap;
use ds_core::units::DisplayConversion;
use ds_poll::{FirstTick, Shutdown};
use ds_storage::discovery::{
    CatalogProber, FileService, FilenameMatcher, ProbeReport, ProbedFile, RestoredFile, Schedule,
    Settling, TemplateProber, TemplateSpec, TimeWindow,
};
use ds_storage::DataStore;
use netcdf_reader::DynStorage;

pub use field::{detached_fill_metrics, field_cache_metrics, resize_field_cache};
pub use remote::{
    block_cache_metrics, chunk_cache_metrics, resize_block_cache, resize_chunk_cache,
};

use arrivals::Arrivals;
use catalog::{Catalog, Identity, Layout, OpenFile, Param, Run, RunKey, Selected, Step};
use discover::{Listed, Names};
use ingest::{Inspected, Wanted};
use io::Mode;
use opendap::{DapFile, OpenError};
use remote::{Changes, Host, RemoteFile, Tuning};
use source::Reader;

/// Files one poll opens: new and replaced files, newest first, then
/// retained files to open again. A directory of many files is opened over
/// several polls instead of in one long pass (Critical Rule 9). A remote
/// source's cap is at least one run's leads, so a poll always admits a
/// whole run.
const MAX_OPENS_PER_POLL: usize = 128;

/// Remote files a poll opens at once: each open is a few requests (the
/// 1 MiB first read, then blocks of the chunk indexes), which wait for the
/// host's background share ([`remote::BACKGROUND_SHARE`]) while the others
/// parse metadata (Critical Rule 9).
const REMOTE_OPEN_CONCURRENCY: usize = 8;

/// How long [`NetcdfEngine::new`] spends on a remote source's first scan.
/// Collections are built one after another and the server answers no
/// request until all are, so this bounds what a remote collection adds to
/// boot. Probing the newest run takes two rounds of HEADs and opening its
/// 67 MEPS files about 67 MB: seconds from a server's network, which this
/// leaves room for; over a slow link the poll loop, starting at once,
/// opens the rest.
const INITIAL_SCAN_BUDGET: Duration = Duration::from_secs(15);

/// Prober rounds the first scan of a remote source makes until a run is
/// published: the first finds the newest runs' sentinels, the second HEADs
/// their other leads, which settle at once when old enough.
const INITIAL_PROBE_ROUNDS: usize = 3;

/// Prober rounds of the first poll that answers after a restore, which made
/// no first scan: a run published while the server was down needs two, as
/// in a first scan ([`INITIAL_PROBE_ROUNDS`]).
const RESTORED_PROBE_ROUNDS: usize = 2;

pub struct NetcdfEngine {
    collection_id: Arc<str>,
    source: Source,
    variables: Option<Vec<String>>,
    titles: BTreeMap<String, String>,
    member: u32,
    max_runs: usize,
    max_files: usize,
    poll_interval: Duration,
    /// Serve the per-step amount of each run-start accumulation (#1165).
    derive_per_step: bool,
    catalog: ArcSwap<Catalog>,
    /// What the poll knows about the files; only the poll takes it.
    state: Mutex<PollState>,
    /// Fields this engine decoded (cache fills), for tests and diagnostics.
    decodes: Arc<AtomicU64>,
    /// The open files' estimated heap, summed when a scan ends (#1307).
    open_file_bytes: AtomicU64,
    /// What remote reads found replaced, for the poll and `content_version`.
    changes: Arc<Changes>,
    /// What the collection needs of the field cache (#1309), published by
    /// each scan.
    field_demand: ds_cache::plan::DemandSlot,
    /// The least elastic memory leaves the chunk cache of the collection's
    /// default field (#1314).
    chunk_keep: ds_cache::plan::DemandSlot,
    /// The state snapshot's key in the server's state store and its write
    /// policy ([`catalog_state`]); `None` without `[server] state_dir`, and
    /// for a local directory.
    snapshot: Option<Mutex<catalog_state::Snapshot>>,
    shutdown: Shutdown,
}

/// Where a collection's files are.
enum Source {
    /// A local directory, listed.
    Local { dir: PathBuf, names: Names },
    /// An HTTP server, probed by template (or found in its THREDDS
    /// catalogs) and read by range or through OPeNDAP.
    Remote(Box<Remote>),
}

/// A remote source ([`remote`]).
struct Remote {
    host: Arc<Host>,
    /// `https://thredds.met.no`: the files' URLs are this and their keys.
    origin: String,
    /// How the files are read: by HTTP range, or through OPeNDAP (#1264).
    access: NetcdfAccess,
    finder: Mutex<Finder>,
    tuning: Tuning,
    /// One run's leads: a poll opens at least this many files.
    leads: usize,
    prewarm: Vec<String>,
    /// HEADs this source's discovery has made.
    heads: AtomicU64,
    /// THREDDS catalogs this source's discovery has read.
    catalogs: AtomicU64,
    /// The catalogs' version of each file read by range, as of the last
    /// poll, for the state snapshot ([`RestoredFile::listed`]).
    listed: Mutex<HashMap<String, Identity>>,
}

/// How a remote source's files are found: both name them by template and
/// settle them alike; they differ in what tells whether a file is there.
enum Finder {
    /// A HEAD per file (#1107).
    Template(Box<TemplateProber>),
    /// The THREDDS catalog of its directory (`catalog_url`, #1170), read
    /// through `catalogs`, the catalog host's background share.
    Catalog {
        prober: Box<CatalogProber>,
        catalogs: DataStore,
    },
}

impl Finder {
    fn spec(&self) -> &TemplateSpec {
        match self {
            Finder::Template(prober) => prober.spec(),
            Finder::Catalog { prober, .. } => prober.spec(),
        }
    }

    /// The key of `lead`'s file in the run slot at `time`.
    #[cfg(test)]
    fn key(&self, time: DateTime<Utc>, lead: Option<u32>) -> String {
        match self {
            Finder::Template(prober) => prober.key(time, lead),
            Finder::Catalog { prober, .. } => prober.key(time, lead),
        }
    }

    /// The published files, each with the version a HEAD found.
    fn files(&self) -> Vec<ProbedFile> {
        match self {
            Finder::Template(prober) => prober.files(),
            Finder::Catalog { prober, .. } => prober.files(),
        }
    }

    fn recheck(&mut self, key: &str) -> bool {
        match self {
            Finder::Template(prober) => prober.recheck(key),
            Finder::Catalog { prober, .. } => prober.recheck(key),
        }
    }

    /// Start from the files listed before a restart; returns those listed
    /// now.
    fn restore(&mut self, files: Vec<RestoredFile>, now: DateTime<Utc>) -> Vec<ProbedFile> {
        match self {
            Finder::Template(prober) => prober.restore(files, now),
            Finder::Catalog { prober, .. } => prober.restore(files, now),
        }
    }

    /// [`CatalogProber::listed_versions`]; none for a template prober.
    fn listed_versions(&self) -> HashMap<String, Identity> {
        match self {
            Finder::Template(_) => HashMap::new(),
            Finder::Catalog { prober, .. } => prober.listed_versions(),
        }
    }

    fn has_pending_slot(&self) -> bool {
        match self {
            Finder::Template(prober) => prober.has_pending_slot(),
            Finder::Catalog { prober, .. } => prober.has_pending_slot(),
        }
    }

    /// One discovery poll; HEADs go through `files`, the file host's
    /// background share.
    fn poll(&mut self, files: &DataStore, now: DateTime<Utc>) -> Result<ProbeReport, String> {
        match self {
            Finder::Template(prober) => prober.poll(files, now),
            Finder::Catalog { prober, catalogs } => prober.poll(catalogs, files, now),
        }
        .map_err(|e| e.to_string())
    }
}

/// What a remote source has asked of its host
/// ([`NetcdfEngine::remote_traffic`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteTraffic {
    /// HEADs this collection's discovery made.
    pub heads: u64,
    /// THREDDS catalogs this collection's discovery read (`catalog_url`).
    pub catalogs: u64,
    /// GETs of file data made to the host, by every collection on it:
    /// range reads, or OPeNDAP's `.dds`, `.das` and `.dods`.
    pub gets: u64,
    /// Bytes those GETs read.
    pub bytes: u64,
}

/// Opens of one scan that may fail while their host answers 429 before
/// the scan starts no more (#1290): the rest wait for the next poll, the
/// newest run's first. A catch-up after an outage then asks a throttling
/// host for about this many opens and the [`REMOTE_OPEN_CONCURRENCY`] in
/// flight, not for every listed file again each poll.
const MAX_THROTTLED_OPENS: usize = 3;

/// What one scan's opens came to, for its line ([`NetcdfEngine::log_scan`])
/// and its stop ([`MAX_THROTTLED_OPENS`]).
#[derive(Default)]
struct Tally {
    /// Files opened and admitted.
    opened: AtomicUsize,
    /// Opens whose read failed, tried again next poll.
    failed: AtomicUsize,
    /// Those that failed while their host answered 429.
    throttling: AtomicUsize,
    /// The first failure: the file and why.
    first: Mutex<Option<(PathBuf, String)>>,
}

impl Tally {
    fn failed(&self, file: &Listed, reason: &str, throttling: bool) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        if throttling {
            self.throttling.fetch_add(1, Ordering::Relaxed);
        }
        self.first
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| (file.path.clone(), reason.to_string()));
    }

    /// Whether the scan opens no more: [`MAX_THROTTLED_OPENS`] opens failed
    /// while the host throttled.
    fn throttled(&self) -> bool {
        self.throttling.load(Ordering::Relaxed) >= MAX_THROTTLED_OPENS
    }
}

/// The ingested files of one run: each file's newest valid time and path.
type RunFiles<'a> = Vec<(DateTime<Utc>, &'a PathBuf)>;

/// How much one scan may open.
struct Limits {
    opens: usize,
    concurrency: usize,
    /// Stop opening, and fail reads in flight, at this instant.
    until: Option<Instant>,
}

/// What the poll remembers between polls.
struct PollState {
    known: HashMap<PathBuf, Known>,
    layout: Option<Arc<Layout>>,
    content_version: u64,
    /// Whether the mixed runs and run-less files WARN was logged.
    warned_mixed: bool,
    /// Fields prewarmed: (file ingest, variable index, time index).
    prewarmed: HashSet<(u64, usize, u32)>,
    /// Restored from the state snapshot, and no poll has answered since.
    restored: bool,
    /// What a local directory's listings saw arrive (#1564); unused for a
    /// remote source.
    arrivals: Arrivals,
}

/// A listed file as the poll last left it.
enum Known {
    /// Ingested, open, and catalogued if the retention keeps it.
    Open(Arc<OpenFile>),
    /// Ingested once, then closed: outside the runs or files kept. Opened
    /// again if it comes back into them.
    Closed {
        identity: Identity,
        run: Option<DateTime<Utc>>,
        newest: DateTime<Utc>,
    },
    /// Not servable; why was logged when it was found.
    Skipped { identity: Identity },
}

impl Known {
    fn identity(&self) -> &Identity {
        match self {
            Known::Open(file) => &file.identity,
            Known::Closed { identity, .. } | Known::Skipped { identity } => identity,
        }
    }

    /// The run and newest valid time of an ingested file.
    fn place(&self) -> Option<(Option<DateTime<Utc>>, DateTime<Utc>)> {
        match self {
            Known::Open(file) => Some((file.run, *file.times.iter().max()?)),
            Known::Closed { run, newest, .. } => Some((*run, *newest)),
            Known::Skipped { .. } => None,
        }
    }
}

/// A file [`NetcdfEngine::open_inspect`] read, before it is admitted to the
/// collection's layout.
enum Opened {
    Ready(Box<Ready>),
    /// Not servable: remembered and not opened again until it changes.
    Skip(String),
    /// A remote read failed, or the decode budget had no room for a
    /// curvilinear grid's 2-D coordinates (#1174): forgotten, and tried
    /// again next poll.
    Retry(String),
}

struct Ready {
    id: u64,
    reader: Reader,
    inspected: Inspected,
}

/// A new process-unique ingest id ([`OpenFile::id`]).
fn next_file_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl NetcdfEngine {
    /// Build the engine and scan once, as engine-grib does, so the layers
    /// and their styles exist when the collection is registered. A local
    /// directory is scanned whole; a remote source's first scan is bounded
    /// ([`INITIAL_SCAN_BUDGET`]) to its newest run and the poll loop opens
    /// the rest. A failed scan logs a WARN and the poll retries it.
    pub fn new(collection_id: &str, config: &NetcdfConfig) -> Result<Self, DataServerError> {
        Self::new_with_state(collection_id, config, None)
    }

    /// [`Self::new`], a remote source keeping its discovered files in
    /// `state`, the server's state store, across restarts
    /// ([`catalog_state`]). With a usable snapshot there, the engine serves
    /// its files at once and makes no first scan: the poll loop's first
    /// tick, at once, checks them. A local directory ignores the store.
    pub fn new_with_state(
        collection_id: &str,
        config: &NetcdfConfig,
        state: Option<Arc<dyn ds_core::state::StateStore>>,
    ) -> Result<Self, DataServerError> {
        Self::build(collection_id, config, Tuning::DEFAULT, state)
    }

    /// [`Self::new_with_state`] with a remote source's read sizes.
    fn build(
        collection_id: &str,
        config: &NetcdfConfig,
        tuning: Tuning,
        state: Option<Arc<dyn ds_core::state::StateStore>>,
    ) -> Result<Self, DataServerError> {
        ds_core::config::validate_netcdf(collection_id, config)?;
        let data_path = config.data_path.as_deref().unwrap_or_default();
        let template_error = |e: &dyn std::fmt::Display| {
            DataServerError::Config(format!(
                "Collection '{collection_id}': [netcdf].filename_template: {e}"
            ))
        };
        let source = if config.is_remote() {
            Source::Remote(Box::new(Self::remote(collection_id, config, tuning)?))
        } else {
            let names = match config.filename_template.as_deref() {
                Some(template) => Names::Template(
                    FilenameMatcher::from_template(template).map_err(|e| template_error(&e))?,
                ),
                None => Names::NetcdfSuffix,
            };
            Source::Local {
                dir: PathBuf::from(data_path),
                names,
            }
        };
        // Nonzero and new on every start, so a browser's cached explicit-time
        // images revalidate after a restart that may have replaced files.
        let content_version = chrono::Utc::now().timestamp().max(1) as u64;
        let mut engine = Self {
            collection_id: collection_id.into(),
            source,
            variables: config.variables.clone(),
            titles: config.titles.clone(),
            member: config.member,
            max_runs: config.max_runs,
            max_files: config.max_files,
            poll_interval: Duration::from_secs(config.poll_interval_secs),
            derive_per_step: config.derive_per_step,
            catalog: ArcSwap::from_pointee(Catalog::empty(content_version)),
            state: Mutex::new(PollState {
                known: HashMap::new(),
                layout: None,
                content_version,
                warned_mixed: false,
                prewarmed: HashSet::new(),
                arrivals: Arrivals::default(),
                restored: false,
            }),
            decodes: Arc::new(AtomicU64::new(0)),
            open_file_bytes: AtomicU64::new(0),
            changes: Arc::new(Changes::default()),
            field_demand: ds_cache::plan::DemandSlot::new(
                "netcdf_field_cache",
                ds_cache::plan::Scope::Engine("netcdf"),
                collection_id,
            ),
            chunk_keep: ds_cache::plan::DemandSlot::keep(
                "netcdf_chunk_cache",
                ds_cache::plan::Scope::Engine("netcdf"),
                collection_id,
            ),
            snapshot: None,
            shutdown: Shutdown::new(),
        };
        if let (Some(store), Source::Remote(remote)) = (state, &engine.source) {
            let (snapshot, restored) =
                engine.restore_state(store, remote, catalog_state::SourceRepr::of(config));
            engine.snapshot = Some(Mutex::new(snapshot));
            if restored {
                return Ok(engine);
            }
        }
        if let Err(e) = engine.initial_scan() {
            tracing::warn!(
                "Collection '{collection_id}': initial NetCDF scan failed (will retry on poll): {e}"
            );
        }
        Ok(engine)
    }

    /// The remote source of `config`: the host's stores and a template
    /// prober over MEPS-like run and lead names, its checks answered by
    /// HEADs, or by THREDDS catalogs with a `catalog_url`.
    fn remote(
        collection_id: &str,
        config: &NetcdfConfig,
        tuning: Tuning,
    ) -> Result<Remote, DataServerError> {
        let data_path = config.data_path.as_deref().unwrap_or_default();
        let (host, base) = remote::host(collection_id, data_path)?;
        let duration = |value: Option<&str>, default| match value {
            Some(value) => ds_core::datetime::parse_iso8601_duration(value),
            None => Ok(default),
        };
        let window = config.time_window.as_deref().unwrap_or_default();
        let leads = config.leads.clone().unwrap_or_default();
        let spec = TemplateSpec {
            prefix_pattern: config.prefix_pattern.clone().unwrap_or_default(),
            leads: leads.clone(),
            time_window: Some(TimeWindow::parse(window)?),
            settling: Settling::Stable {
                min_age: duration(
                    config.min_age.as_deref(),
                    ds_storage::discovery::DEFAULT_MIN_AGE,
                )?,
            },
            run_grace: duration(
                config.run_grace.as_deref(),
                ds_storage::discovery::DEFAULT_RUN_GRACE,
            )?,
            ..TemplateSpec::new(
                base.as_ref(),
                config.filename_template.clone().unwrap_or_default(),
                Schedule::Runs {
                    run_hours: config.run_hours.clone().unwrap_or_default(),
                },
                collection_id,
            )
        };
        let finder = match config.catalog_url.as_deref() {
            None => Finder::Template(Box::new(TemplateProber::new(spec)?)),
            Some(catalog_url) => {
                // The catalog host's limit and share: thredds.met.no's
                // catalogs, fileServer and dodsC are one host, one limit.
                let (catalog_host, _) = remote::host(collection_id, catalog_url)?;
                let service = match config.access() {
                    NetcdfAccess::Http => FileService::HttpServer,
                    NetcdfAccess::Opendap => FileService::OpenDap,
                };
                Finder::Catalog {
                    prober: Box::new(
                        CatalogProber::new(spec, catalog_url, data_path)?.with_service(service),
                    ),
                    catalogs: catalog_host.background.clone(),
                }
            }
        };
        if !config.prewarm_variables.is_empty() {
            remote::mark_chunks_prewarmed();
        }
        Ok(Remote {
            host,
            origin: remote::origin(data_path).to_string(),
            access: config.access(),
            finder: Mutex::new(finder),
            tuning,
            leads: leads.len().max(1),
            prewarm: config.prewarm_variables.clone(),
            heads: AtomicU64::new(0),
            catalogs: AtomicU64::new(0),
            listed: Mutex::default(),
        })
    }

    /// Poll until [`Self::shutdown`]. Run on the background poll runtime
    /// (Critical Rule 6): each tick lists or probes the files and opens new
    /// ones. [`Self::new`] has made the first scan: a local one whole, so
    /// the first tick waits a period; a remote one bounded, so the first
    /// tick goes on at once.
    pub async fn poll_loop(&self) {
        let first = match self.source {
            Source::Local { .. } => FirstTick::Skip,
            Source::Remote(_) => FirstTick::Immediate,
        };
        let mut ticker = self.shutdown.ticker(self.poll_interval, first);
        while ticker.tick().await {
            self.poll_once();
            // The state snapshot, on this runtime, rate-limited by its
            // write policy.
            self.write_state(false);
        }
        tracing::info!("[{}] netcdf poll loop shutting down", self.collection_id);
    }

    /// Signal the poll loop to stop and, for a remote source with a state
    /// store, flush the state snapshot ([`catalog_state`]). It writes the
    /// catalog last published and never waits for a scan in progress.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
        self.write_state(true);
    }

    pub fn collection_id(&self) -> &str {
        &self.collection_id
    }

    /// Live `/health` status: ready while discovery works and the catalog
    /// has data.
    pub fn live_health(&self) -> Option<ds_core::health::LiveStatus> {
        use ds_core::health::LiveStatus;
        let catalog = self.catalog.load();
        let Some(polled_at) = catalog.polled_at else {
            return Some(LiveStatus::Degraded {
                reason: "waiting for the first poll",
            });
        };
        let stale_after = chrono::Duration::from_std(self.poll_interval * 5)
            .unwrap_or(chrono::Duration::MAX)
            .max(chrono::Duration::minutes(10));
        Some(if Utc::now() - polled_at > stale_after {
            LiveStatus::Degraded {
                reason: match self.source {
                    Source::Local { .. } => "listing the data directory has failed repeatedly",
                    Source::Remote(_) => "probing the remote files has failed repeatedly",
                },
            }
        } else if catalog.runs.is_empty() {
            LiveStatus::Degraded {
                reason: "no servable NetCDF files found",
            }
        } else {
            LiveStatus::Ready
        })
    }

    /// Age of the newest data, for `/health`'s `data_age_secs`: the newest
    /// run's reference time, or the newest valid time without runs.
    pub fn data_age(&self) -> Option<chrono::Duration> {
        self.newest_time().map(|newest| Utc::now() - newest)
    }

    /// The instant [`Self::data_age`] is measured from; the server times
    /// its arrival for the `collection_expected_delay_seconds` gauge
    /// (#1389).
    pub fn newest_time(&self) -> Option<DateTime<Utc>> {
        let catalog = self.catalog.load();
        match catalog.runs.last_key_value()? {
            (Some(reference_time), _) => Some(*reference_time),
            (None, run) => run.steps.last_key_value().map(|(time, _)| *time),
        }
    }

    /// The spacing of the timeline [`Self::data_age`] is measured on, for
    /// the `collection_expected_interval_seconds` gauge (#1375):
    /// [`ds_core::health::expected_interval`] over the newest runs'
    /// reference times, or the valid times without runs. `None` below two.
    pub fn expected_interval(&self) -> Option<chrono::Duration> {
        let catalog = self.catalog.load();
        match catalog.runs.last_key_value()? {
            (Some(_), _) => ds_core::health::expected_interval(
                catalog
                    .runs
                    .keys()
                    .rev()
                    .map_while(|reference_time| *reference_time),
            ),
            (None, run) => ds_core::health::expected_interval(run.steps.keys().rev().copied()),
        }
    }

    /// Every served valid time, ascending.
    pub fn times(&self) -> Vec<DateTime<Utc>> {
        self.catalog.load().info.times.clone()
    }

    /// The regular grid fields are rendered from, north-up, once a file is
    /// ingested; `None` before, and on a curvilinear grid (#1174), which
    /// has no transform.
    pub fn grid(&self) -> Option<GeoTransform> {
        let catalog = self.catalog.load();
        catalog.layout.as_ref()?.grid.transform().cloned()
    }

    /// What the collection last published as its demand on the field cache
    /// (#1309).
    pub fn field_cache_demand(&self) -> Option<ds_cache::plan::CacheDemand> {
        self.field_demand.get()
    }

    /// What the collection last published as its keep floor on the chunk
    /// cache (#1314).
    pub fn chunk_cache_keep(&self) -> Option<ds_cache::plan::CacheDemand> {
        self.chunk_keep.get()
    }

    /// The estimated heap the catalog's open files hold (#1307): each
    /// file's reader with the metadata it parsed (a model for a
    /// NetCDF-4 file, see `source::HANDLE_BYTES`; walked for OPeNDAP) and
    /// the file's own times and reads. Summed when a scan ends, so a read
    /// is O(1). Request-time lookups add a little to each, as do the
    /// files of a run an older catalog still serves to a request.
    pub fn open_file_bytes(&self) -> u64 {
        self.open_file_bytes.load(Ordering::Relaxed)
    }

    /// Fields this engine has decoded, every cache fill counted once.
    pub fn field_decodes(&self) -> u64 {
        self.decodes.load(Ordering::Relaxed)
    }

    /// The requests a remote source has made and the bytes it has read,
    /// for diagnostics and the live test; `None` for a local directory.
    pub fn remote_traffic(&self) -> Option<RemoteTraffic> {
        match &self.source {
            Source::Local { .. } => None,
            Source::Remote(remote) => Some(RemoteTraffic {
                heads: remote.heads.load(Ordering::Relaxed),
                catalogs: remote.catalogs.load(Ordering::Relaxed),
                gets: remote.host.gets.load(Ordering::Relaxed),
                bytes: remote.host.requests.bytes_read(),
            }),
        }
    }

    /// Find new and replaced files, open them, keep the newest runs (or
    /// files) and publish the catalog; a remote source then prewarms. A
    /// source that cannot be listed or probed keeps the catalog served.
    pub fn poll_once(&self) {
        let started = Instant::now();
        let limits = match &self.source {
            Source::Local { .. } => Limits {
                opens: MAX_OPENS_PER_POLL,
                concurrency: 1,
                until: None,
            },
            Source::Remote(remote) => Limits {
                opens: MAX_OPENS_PER_POLL.max(remote.leads),
                concurrency: REMOTE_OPEN_CONCURRENCY,
                until: None,
            },
        };
        if let Err(e) = self.scan(&limits, 1) {
            tracing::warn!("[{}] NetCDF poll failed: {e}", self.collection_id);
            return;
        }
        if let Source::Remote(remote) = &self.source {
            self.prewarm(remote, started + self.poll_interval);
        }
    }

    /// [`Self::new`]'s scan: a local directory whole; a remote source's
    /// newest published run, within [`INITIAL_SCAN_BUDGET`].
    fn initial_scan(&self) -> Result<(), String> {
        match &self.source {
            Source::Local { .. } => self.scan(
                &Limits {
                    opens: MAX_OPENS_PER_POLL,
                    concurrency: 1,
                    until: None,
                },
                1,
            ),
            Source::Remote(remote) => {
                let limits = Limits {
                    opens: remote.leads,
                    concurrency: REMOTE_OPEN_CONCURRENCY,
                    until: Some(Instant::now() + INITIAL_SCAN_BUDGET),
                };
                self.scan(&limits, INITIAL_PROBE_ROUNDS)
            }
        }
    }

    /// One scan: list the files (a remote source probed up to
    /// `probe_rounds` times, until a run is published), open new and
    /// replaced ones within `limits`, keep the newest runs (or files) and
    /// publish the catalog. `Err` when the files cannot be listed.
    fn scan(&self, limits: &Limits, probe_rounds: usize) -> Result<(), String> {
        // Every remote read of a poll takes the background share.
        let _mode = io::enter(Mode::Background);
        let _deadline = deadline::enter(limits.until);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let listed = match &self.source {
            Source::Local { dir, names } => discover::list(dir, names, &self.collection_id)
                .map_err(|e| format!("cannot list {}: {e}", dir.display()))?,
            Source::Remote(remote) => self.probe(remote, &mut state, probe_rounds, limits)?,
        };
        let present: HashSet<&PathBuf> = listed.iter().map(|l| &l.path).collect();
        state.known.retain(|path, _| present.contains(path));

        let tally = Tally::default();
        let mut opens = limits.opens;
        let mut deferred = 0usize;
        let mut new = Vec::new();
        for file in &listed {
            if state
                .known
                .get(&file.path)
                .is_some_and(|known| *known.identity() == file.identity)
            {
                continue;
            }
            // A file replaced in place keeps its entry, and its old handle
            // keeps drawing, until its new version is opened (`record`):
            // past the cap, a later poll finds it changed again.
            if opens == 0 {
                deferred += 1;
                continue;
            }
            opens -= 1;
            new.push(file.clone());
        }
        deferred += self.open_files(new, &mut state, limits, &tally);

        if matches!(self.source, Source::Local { .. }) {
            Self::observe_arrivals(&mut state, &listed);
        }
        let keep = self.retained(&mut state);
        let mut closed = Vec::new();
        let paths: Vec<PathBuf> = state.known.keys().cloned().collect();
        for path in paths {
            let kept = keep.contains(&path);
            match state.known.get(&path) {
                Some(Known::Open(file)) if !kept => {
                    let closed = Known::Closed {
                        identity: file.identity.clone(),
                        run: file.run,
                        newest: file.times.iter().max().copied().unwrap_or_default(),
                    };
                    state.known.insert(path, closed);
                }
                // Stays `Closed` until it is open again.
                Some(Known::Closed {
                    identity,
                    run,
                    newest,
                }) if kept => closed.push((
                    *run,
                    *newest,
                    Listed {
                        path: path.clone(),
                        identity: identity.clone(),
                        ingest: None,
                    },
                )),
                // Restored from the state snapshot, and listed again at the
                // same version: opened whole, serving meanwhile.
                Some(Known::Open(file)) if file.reader.awaits_open() => closed.push((
                    file.run,
                    file.times.iter().max().copied().unwrap_or_default(),
                    Listed {
                        path: path.clone(),
                        identity: file.identity.clone(),
                        ingest: Some(file.id),
                    },
                )),
                _ => {}
            }
        }
        // The newest run first, each in time order, as new files are.
        closed.sort_by_key(|(run, newest, _)| (Reverse(*run), *newest));
        let mut reopen = Vec::new();
        for (_, _, file) in closed {
            if opens == 0 {
                deferred += 1;
                continue;
            }
            opens -= 1;
            reopen.push(file);
        }
        deferred += self.open_files(reopen, &mut state, limits, &tally);
        self.log_scan(&tally, deferred, past(limits));

        self.publish(&mut state, &keep);
        let catalog = self.catalog.load();
        tracing::debug!(
            "[{}] poll: {} listed, {} runs, {} times",
            self.collection_id,
            listed.len(),
            catalog.runs.len(),
            catalog.info.times.len()
        );
        Ok(())
    }

    /// Publish the catalog of the open files in `keep`, with what it asks
    /// of the shared caches.
    fn publish(&self, state: &mut PollState, keep: &HashSet<PathBuf>) {
        let catalog = self.build_catalog(state, keep);
        let demand = field::field_demand(&catalog);
        match field::chunk_keep(&catalog) {
            Some(keep) => {
                self.chunk_keep.publish(keep);
            }
            None => self.chunk_keep.clear(),
        }
        self.catalog.store(Arc::new(catalog));
        if let Some(demand) = demand {
            // Entered in the plan, so the publish finds its size.
            field::field_cache_metrics();
            if let Some(short) = self.field_demand.publish(demand) {
                tracing::warn!("{short}");
            }
        }
        let open: u64 = state
            .known
            .values()
            .map(|known| match known {
                Known::Open(file) => file.heap_bytes,
                Known::Closed { .. } | Known::Skipped { .. } => 0,
            })
            .sum();
        self.open_file_bytes.store(open, Ordering::Relaxed);
    }

    /// Probe a remote source and list the published files of its newest
    /// `max_runs` runs, the newest first, each run's in lead order: an
    /// older run would be opened only for the retention to close it. The
    /// open files of an older run that serves stay listed until `max_runs`
    /// newer runs serve, so the retention can keep them (#1290).
    /// Files a read found replaced are forgotten and probed again first. A
    /// file the prober withdraws while its run is still in the window and
    /// does not list again was removed, or replaced by a version not
    /// settled yet: its old pixels may be cached, so the content version
    /// moves (a run aging out of the window moves nothing; a new version
    /// listed at once is `record`ed when opened). Up to `rounds` probes,
    /// stopping once a run is published or `limits.until` passes. With a
    /// `catalog_url` the catalogs answer the probes ([`Finder::Catalog`]).
    fn probe(
        &self,
        remote: &Remote,
        state: &mut PollState,
        rounds: usize,
        limits: &Limits,
    ) -> Result<Vec<Listed>, String> {
        let mut prober = remote.finder.lock().unwrap_or_else(|e| e.into_inner());
        for (key, version) in self.changes.take_stale() {
            prober.recheck(&key);
            let path = PathBuf::from(&key);
            if state
                .known
                .get(&path)
                .is_some_and(|known| *known.identity() == version)
            {
                if matches!(state.known.get(&path), Some(Known::Open(_))) {
                    state.content_version += 1;
                }
                state.known.remove(&path);
            }
        }
        let mut withdrawn = Vec::new();
        let rounds = match state.restored {
            true => rounds.max(RESTORED_PROBE_ROUNDS),
            false => rounds.max(1),
        };
        for round in 0..rounds {
            if round > 0 && past(limits) {
                break;
            }
            let now = Utc::now();
            let mut report = prober
                .poll(&remote.host.background, now)
                .map_err(|e| format!("cannot probe {}: {e}", remote.origin))?;
            remote
                .heads
                .fetch_add(report.heads as u64, Ordering::Relaxed);
            remote
                .catalogs
                .fetch_add(report.catalogs as u64, Ordering::Relaxed);
            // The window's start, as the prober takes it: its span back
            // from now, whatever its sign.
            let start = prober.spec().time_window.as_ref().map(|window| {
                let (from, to) = window.to_range(now);
                now - (to - from)
            });
            withdrawn.extend(
                std::mem::take(&mut report.withdrawn)
                    .into_iter()
                    .filter(|file| start.is_none_or(|start| file.time >= start)),
            );
            // Every request failing is the server unreachable: the catalog
            // stays as it was, and `/health` degrades if it lasts.
            if report.unreachable() {
                // A later round after a restore: what the first found stands.
                if round > 0 && state.restored {
                    break;
                }
                return Err(format!(
                    "every one of {} requests to {} failed",
                    report.heads + report.catalogs,
                    remote.origin
                ));
            }
            let more = state.restored && prober.has_pending_slot();
            if (!prober.files().is_empty() && !more) || report.checked == 0 {
                break;
            }
        }
        state.restored = false;
        *remote.listed.lock().unwrap_or_else(|e| e.into_inner()) = prober.listed_versions();
        let mut files = prober.files();
        files.sort_by_key(|file| (Reverse(file.time), file.lead));
        let open = |file: &ProbedFile| {
            matches!(
                state.known.get(std::path::Path::new(&file.key)),
                Some(Known::Open(_))
            )
        };
        let serving: HashSet<DateTime<Utc>> = files
            .iter()
            .filter(|file| open(file))
            .map(|file| file.time)
            .collect();
        // The newest `max_runs` slots are listed whole, to be opened. An
        // older slot that serves keeps its open files listed until
        // `max_runs` newer slots serve (#1290): runs listed but not open
        // yet must not drop the runs that serve meanwhile.
        let (mut slots, mut served) = (0, 0);
        let mut last = None;
        let mut listed = false;
        files.retain(|file| {
            if last != Some(file.time) {
                last = Some(file.time);
                let serves = serving.contains(&file.time);
                listed = slots < self.max_runs || (serves && served < self.max_runs);
                slots += 1;
                served += usize::from(serves);
            }
            listed && (slots <= self.max_runs || open(file))
        });
        for file in withdrawn {
            if files.iter().any(|listed| listed.key == file.key) {
                continue;
            }
            let path = PathBuf::from(&file.key);
            let served = state.known.get(&path).is_some_and(|known| {
                *known.identity() == file.version
                    && matches!(known, Known::Open(_) | Known::Closed { .. })
            });
            if served {
                state.content_version += 1;
                state.known.remove(&path);
            }
        }
        Ok(files
            .into_iter()
            .map(|file| Listed {
                path: PathBuf::from(file.key),
                identity: file.version,
                ingest: None,
            })
            .collect())
    }

    /// Open, inspect and admit `files` in order, up to `limits.concurrency`
    /// at a time once the collection's layout is known; returns how many
    /// were left for the next poll (a failed remote read, the scan's time
    /// limit, or its host throttling: [`MAX_THROTTLED_OPENS`]).
    fn open_files(
        &self,
        files: Vec<Listed>,
        state: &mut PollState,
        limits: &Limits,
        tally: &Tally,
    ) -> usize {
        let mut files = files.into_iter();
        let mut retry = 0;
        // The first servable file sets the layout, and with it which
        // variables the others are read for.
        while state.layout.is_none() && self.variables.is_none() {
            let Some(file) = files.next() else {
                return retry;
            };
            if past(limits) || tally.throttled() {
                return retry + 1 + files.count();
            }
            let opened = self.open_counted(&file, &Wanted::All, tally);
            match self.admit(&file, opened, state, tally) {
                Some(known) => self.record(state, file.path, known),
                None => retry += 1,
            }
        }
        let files: Vec<Listed> = files.collect();
        if files.is_empty() {
            return retry;
        }
        let names: Vec<String> = match (&self.variables, &state.layout) {
            (Some(names), _) => names.clone(),
            (None, Some(layout)) => layout
                .variables
                .iter()
                .map(|v| v.name.to_string())
                .collect(),
            (None, None) => unreachable!("the layout is set when there is no allowlist"),
        };
        let wanted = Wanted::Listed(&names);
        let opened = self.open_parallel(&files, &wanted, limits, tally);
        for (file, opened) in files.into_iter().zip(opened) {
            match opened.and_then(|opened| self.admit(&file, opened, state, tally)) {
                Some(known) => self.record(state, file.path, known),
                None => retry += 1,
            }
        }
        retry
    }

    /// The 429s the source's host has answered: compared before and after
    /// an open, whether it throttled meanwhile. 0 for a local directory.
    fn throttled_answers(&self) -> u64 {
        match &self.source {
            Source::Local { .. } => 0,
            Source::Remote(remote) => ds_storage::throttled_answers(&remote.origin),
        }
    }

    /// [`Self::open_inspect`], a read that failed noted in `tally`, as
    /// throttled when the host answered 429 meanwhile. Opens run together,
    /// so a failure among them may be another's 429: either way the host
    /// was refusing requests.
    fn open_counted(&self, file: &Listed, wanted: &Wanted, tally: &Tally) -> Opened {
        let before = self.throttled_answers();
        let opened = self.open_inspect(file, wanted);
        if let Opened::Retry(reason) = &opened {
            tally.failed(file, reason, self.throttled_answers() > before);
        }
        opened
    }

    /// One line for the scan's opens: how many opened, how many wait for
    /// the next poll, and the reads that failed with the first of them. A
    /// WARN when a read failed, unless the scan's time limit cut it short,
    /// when failed reads are expected.
    fn log_scan(&self, tally: &Tally, left: usize, cut: bool) {
        let failed = tally.failed.load(Ordering::Relaxed);
        if left == 0 && failed == 0 {
            return;
        }
        let opened = tally.opened.load(Ordering::Relaxed);
        let id = &self.collection_id;
        if failed == 0 {
            tracing::info!("[{id}] opened {opened} files this scan, {left} left for the next");
            return;
        }
        let throttled = tally.throttling.load(Ordering::Relaxed);
        let stopped = if tally.throttled() {
            ", so the scan opened no more"
        } else {
            ""
        };
        let (path, reason) = tally
            .first
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default();
        let line = format!(
            "[{id}] opened {opened} files this scan, {left} left for the next: {failed} could \
             not be read now, {throttled} while the host answered 429 Too Many \
             Requests{stopped}; first {}: {reason}",
            path.display()
        );
        if cut {
            tracing::info!("{line}");
        } else {
            tracing::warn!("{line}");
        }
    }

    /// Remember what an open made of `path`. When it takes the place of
    /// another version the catalog held, open or closed (a file replaced
    /// in place), the content version moves now, in the catalog this scan
    /// publishes with the new version: the old one's pixels may be cached.
    fn record(&self, state: &mut PollState, path: PathBuf, known: Known) {
        let identity = known.identity().clone();
        let replaced = match state.known.insert(path.clone(), known) {
            Some(old @ (Known::Open(_) | Known::Closed { .. })) => *old.identity() != identity,
            _ => false,
        };
        if replaced {
            state.content_version += 1;
            tracing::info!(
                "[{}] {} changed, read again",
                self.collection_id,
                path.display()
            );
        }
    }

    /// [`Self::open_inspect`] every file, `limits.concurrency` at a time on
    /// threads of their own (Critical Rule 9), in Background mode. `None`
    /// for a file not started before `limits.until`, or once
    /// [`MAX_THROTTLED_OPENS`] opens failed while the host throttled: the
    /// opens in flight finish, and the rest wait for the next poll.
    fn open_parallel(
        &self,
        files: &[Listed],
        wanted: &Wanted,
        limits: &Limits,
        tally: &Tally,
    ) -> Vec<Option<Opened>> {
        let next = AtomicUsize::new(0);
        let results: Vec<Mutex<Option<Opened>>> = files.iter().map(|_| Mutex::new(None)).collect();
        let work = || {
            let _mode = io::enter(Mode::Background);
            let _deadline = deadline::enter(limits.until);
            while !past(limits) && !tally.throttled() {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(file) = files.get(i) else {
                    break;
                };
                let opened = self.open_counted(file, wanted, tally);
                *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(opened);
            }
        };
        let workers = limits.concurrency.min(files.len());
        if workers <= 1 {
            work();
        } else {
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(work);
                }
            });
        }
        results
            .into_iter()
            .map(|slot| slot.into_inner().unwrap_or_else(|e| e.into_inner()))
            .collect()
    }

    /// Open `file` and read what the catalog needs from it, warming what a
    /// request's read uses. Touches no poll state, so files open in
    /// parallel.
    fn open_inspect(&self, file: &Listed, wanted: &Wanted) -> Opened {
        let id = file.ingest.unwrap_or_else(next_file_id);
        let reader = match &self.source {
            Source::Local { .. } => match ingest::open(&file.path) {
                Ok(reader) => reader,
                Err(e) => return Opened::Skip(e),
            },
            Source::Remote(source) if source.access == NetcdfAccess::Opendap => {
                match DapFile::open(
                    source.host.clone(),
                    &source.origin,
                    &file.path.to_string_lossy(),
                    file.identity.clone(),
                    id,
                    self.changes.clone(),
                    decode_budget::BUDGET.clone(),
                ) {
                    Ok(dap) => Reader::Dap(dap),
                    Err(OpenError::Read(e)) => return Opened::Retry(e.to_string()),
                    // The decode budget is full now: the next poll tries again.
                    Err(OpenError::Busy(e)) => return Opened::Retry(e),
                    Err(OpenError::Format(e)) => return Opened::Skip(e),
                }
            }
            Source::Remote(source) => {
                let remote = Arc::new(RemoteFile::new(
                    source.host.clone(),
                    &source.origin,
                    &file.path.to_string_lossy(),
                    file.identity.clone(),
                    id,
                    source.tuning,
                    self.changes.clone(),
                ));
                if let Err(e) = remote.prefetch() {
                    return Opened::Retry(e.to_string());
                }
                let storage: DynStorage = remote.clone();
                match ingest::open_storage(storage.clone()) {
                    Ok(nc) => Reader::Nc {
                        nc,
                        storage,
                        remote: Some(remote),
                    },
                    Err(e) if remote.read_failed() => return Opened::Retry(e),
                    Err(e) => return Opened::Skip(e),
                }
            }
        };
        let inspected = match ingest::inspect(&reader, wanted, self.member) {
            Ok(inspected) => inspected,
            // The decode budget is full now (#1174): the next poll tries again.
            Err(ingest::Unservable::Busy(e)) => return Opened::Retry(e),
            // A failed remote read is tried again; anything else is the file.
            Err(ingest::Unservable::File(e)) if reader.read_failed() => return Opened::Retry(e),
            Err(ingest::Unservable::File(e)) => return Opened::Skip(e),
        };
        if inspected.times.is_empty() {
            return Opened::Skip("its time axis is empty".into());
        }
        // Warm what a request's read uses: the dataset lookup, and the chunk
        // index walked once without reading a chunk. A contiguous variable
        // or a classic file has no index.
        for field in &inspected.fields {
            if let Err(e) = reader.warm(&field.read.name) {
                tracing::debug!(
                    "[{}] {}: no chunk index for '{}': {e}",
                    self.collection_id,
                    file.path.display(),
                    field.read.name
                );
            }
        }
        Opened::Ready(Box::new(Ready {
            id,
            reader,
            inspected,
        }))
    }

    /// What the poll remembers of `file` once opened: an open file that
    /// fits the collection's layout (setting it when there is none yet), a
    /// skipped one, or `None` to try it again next poll. A failed read is
    /// left to the scan's one line ([`Self::log_scan`]); `tally` counts the
    /// files opened.
    fn admit(
        &self,
        file: &Listed,
        opened: Opened,
        state: &mut PollState,
        tally: &Tally,
    ) -> Option<Known> {
        let skipped = |reason: String| {
            tracing::warn!(
                "[{}] skipping {}: {reason}",
                self.collection_id,
                file.path.display()
            );
            Known::Skipped {
                identity: file.identity.clone(),
            }
        };
        match opened {
            Opened::Retry(reason) => {
                tracing::debug!(
                    "[{}] cannot read {} now (will retry next poll): {reason}",
                    self.collection_id,
                    file.path.display()
                );
                None
            }
            Opened::Skip(reason) => Some(skipped(reason)),
            Opened::Ready(ready) => {
                let Ready {
                    id,
                    reader,
                    inspected,
                } = *ready;
                if let Err(e) = self.fits_layout(&inspected, state) {
                    return Some(skipped(e));
                }
                tally.opened.fetch_add(1, Ordering::Relaxed);
                let chunk_entries = inspected.fields.iter().map(|f| f.chunk_entries).sum();
                let reader_bytes = reader.heap_estimate(
                    inspected.fields.len(),
                    chunk_entries,
                    inspected.coordinates_read,
                );
                let mut file = OpenFile {
                    id,
                    path: file.path.clone(),
                    identity: file.identity.clone(),
                    reader,
                    run: inspected.run,
                    times: inspected.times,
                    reads: inspected.fields.into_iter().map(|f| f.read).collect(),
                    heap_bytes: 0,
                };
                file.heap_bytes = reader_bytes + file.own_heap_bytes();
                Some(Known::Open(Arc::new(file)))
            }
        }
    }

    /// Fetch the prewarm variables' fields of the newest run ahead of
    /// requests, into the compressed-chunk cache, two at a time (the
    /// background share), until `until`. Each field once per ingest.
    fn prewarm(&self, remote: &Remote, until: Instant) {
        if remote.prewarm.is_empty() {
            return;
        }
        let catalog = self.catalog.load_full();
        let (Some(layout), Some((_, run))) = (&catalog.layout, catalog.runs.last_key_value())
        else {
            return;
        };
        let indices: Vec<usize> = remote
            .prewarm
            .iter()
            .filter_map(|name| layout.variables.iter().position(|v| &*v.name == name))
            .collect();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let open: HashSet<u64> = catalog
            .runs
            .values()
            .flat_map(|run| run.steps.values().map(|step| step.file.id))
            .collect();
        state.prewarmed.retain(|(file, ..)| open.contains(file));
        let jobs: Vec<(&Step, usize)> = run
            .steps
            .values()
            .flat_map(|step| indices.iter().map(move |&index| (step, index)))
            .filter(|(step, index)| {
                !state
                    .prewarmed
                    .contains(&(step.file.id, *index, step.index))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        let stop = std::sync::atomic::AtomicBool::new(false);
        let flipped = layout.grid.flipped();
        let work = || {
            let _mode = io::enter(Mode::Background);
            while !stop.load(Ordering::Relaxed) && Instant::now() < until {
                let Some(&(step, index)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                    break;
                };
                // The level a map without ELEVATION draws (the bottom one
                // on a pressure axis): prewarming every level would be
                // 13 MEPS fields per step and variable.
                match field::prewarm(&step.file, index, step.index, 0, flipped) {
                    Ok(_) => done.lock().unwrap_or_else(|e| e.into_inner()).push((
                        step.file.id,
                        index,
                        step.index,
                    )),
                    Err(e) => {
                        // Requests come first: stop at the first failure,
                        // budget or network, and go on next poll.
                        tracing::debug!("[{}] prewarm stopped: {e}", self.collection_id);
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..remote::BACKGROUND_SHARE.min(jobs.len()) {
                scope.spawn(work);
            }
        });
        let done = done.into_inner().unwrap_or_else(|e| e.into_inner());
        tracing::debug!(
            "[{}] prewarmed {} of {} fields",
            self.collection_id,
            done.len(),
            jobs.len()
        );
        state.prewarmed.extend(done);
    }

    /// Check `inspected` against the collection's layout, or make it the
    /// layout when there is none yet.
    fn fits_layout(&self, inspected: &Inspected, state: &mut PollState) -> Result<(), String> {
        let Some(layout) = &state.layout else {
            for (name, reason) in &inspected.skipped {
                tracing::warn!(
                    "[{}] not serving variable '{name}': it {reason}",
                    self.collection_id
                );
            }
            if inspected.fields.is_empty() {
                return Err("has no servable variable".into());
            }
            for field in &inspected.fields {
                let read = &field.read;
                if read.chunk_bytes > read.field_bytes {
                    tracing::warn!(
                        "[{}] variable '{}' is chunked across {} fields: each field read \
                         inflates them all",
                        self.collection_id,
                        read.name,
                        read.chunk_bytes / read.field_bytes.max(1)
                    );
                }
            }
            let (width, height) = inspected.grid.size();
            tracing::info!(
                "[{}] serving {} variables on a {} x {} {} grid{}",
                self.collection_id,
                inspected.fields.len(),
                width,
                height,
                match inspected.grid.transform().map(|t| &t.crs) {
                    None => "curvilinear (2-D latitude/longitude)",
                    Some(ds_core::geo::Crs::Wgs84) => "latitude/longitude",
                    Some(ds_core::geo::Crs::LambertConformalConic { .. }) => {
                        "Lambert conformal conic"
                    }
                    Some(ds_core::geo::Crs::Geostationary { .. }) => "geostationary",
                    Some(ds_core::geo::Crs::Stereographic { lat0, .. })
                        if lat0.abs() < std::f64::consts::FRAC_PI_2 - 1e-10 =>
                    {
                        "stereographic"
                    }
                    Some(ds_core::geo::Crs::Stereographic { .. }) => "polar stereographic",
                    Some(ds_core::geo::Crs::LambertAzimuthalEqualArea { .. }) => {
                        "Lambert azimuthal equal-area"
                    }
                    Some(ds_core::geo::Crs::TransverseMercator { .. }) => "transverse Mercator",
                    Some(_) => "projected",
                },
                if inspected.grid.flipped() {
                    " (rows stored south to north)"
                } else {
                    ""
                }
            );
            let layout = Layout::new(
                inspected
                    .fields
                    .iter()
                    .map(|f| f.variable.clone())
                    .collect(),
                inspected.grid.clone(),
                self.derive_per_step,
            );
            for per_step in &layout.per_step {
                tracing::info!(
                    "[{}] serving '{}', the per-step amount of the run-start accumulation '{}'",
                    self.collection_id,
                    per_step.name,
                    layout.variables[per_step.source].name
                );
            }
            state.layout = Some(Arc::new(layout));
            return Ok(());
        };
        if !layout.grid.same(&inspected.grid) {
            return Err("is on another grid than the collection's".into());
        }
        for (served, field) in layout.variables.iter().zip(&inspected.fields) {
            let found = &field.variable;
            if !served.same_quantity(found) {
                let pressure = |levels: &Option<Vec<f64>>| match levels {
                    Some(levels) => format!(" on {} hPa", ingest::list_levels(levels)),
                    None => String::new(),
                };
                return Err(format!(
                    "variable '{}' has units '{}' at levels {:?}{}, the collection's has '{}' at \
                     {:?}{}",
                    served.name,
                    found.units,
                    found.levels,
                    pressure(&found.pressure),
                    served.units,
                    served.levels,
                    pressure(&served.pressure)
                ));
            }
        }
        Ok(())
    }

    /// Tell the state's [`Arrivals`] what a local directory's scan `listed`
    /// and opened, so [`Self::retained`] knows whether the newest run is
    /// still arriving.
    fn observe_arrivals(state: &mut PollState, listed: &[Listed]) {
        let now = Utc::now();
        state.arrivals.list(listed, now);
        let run_of = |known: &Known| match known {
            Known::Open(file) => file.run,
            Known::Closed { .. } | Known::Skipped { .. } => None,
        };
        let newest = state.known.values().filter_map(run_of).max();
        let paths = state
            .known
            .iter()
            .filter(|(_, known)| run_of(known) == newest)
            .map(|(path, _)| path.as_path());
        state.arrivals.observe(newest, paths, now);
    }

    /// The ingested files the catalog keeps: the newest `max_runs` runs
    /// with an open file, and one more while the newest run of a local
    /// directory is still arriving ([`Arrivals`], #1564), as many of them,
    /// newest first, as `max_files` holds; without runs, the `max_files` files with the newest times. A
    /// run counts once a file of it is open, so a run whose files are all
    /// closed never displaces a run that serves (#1290): one among the
    /// newest `max_runs` is kept after them, in the room they leave, for
    /// its files to be opened again. A directory mixing files with and
    /// without a run keeps the runs.
    fn retained(&self, state: &mut PollState) -> HashSet<PathBuf> {
        // Per run, whether a file of it is open, and each file's newest
        // valid time and path.
        let mut groups: BTreeMap<RunKey, (bool, RunFiles)> = BTreeMap::new();
        for (path, known) in &state.known {
            if let Some((run, newest)) = known.place() {
                let group = groups.entry(run).or_default();
                group.0 |= matches!(known, Known::Open(_));
                group.1.push((newest, path));
            }
        }
        let has_runs = groups.keys().any(Option::is_some);
        if has_runs && groups.remove(&None).is_some() && !state.warned_mixed {
            state.warned_mixed = true;
            tracing::warn!(
                "[{}] the directory mixes files with and without forecast_reference_time; \
                 serving only those with one",
                self.collection_id
            );
        }
        let limit = match has_runs {
            true => self
                .max_runs
                .saturating_add(usize::from(state.arrivals.arriving())),
            false => 1,
        };
        let (mut serving, mut reopening) = (Vec::new(), Vec::new());
        for (newer, (open, files)) in groups.into_values().rev().enumerate() {
            if open && serving.len() < limit {
                serving.push(files);
            } else if !open && newer < limit {
                reopening.push(files);
            }
        }
        serving.extend(reopening);
        self.fill(serving, has_runs)
    }

    /// The files of `runs`, newest run first, as many whole runs as
    /// `max_files` holds; a first run past it alone keeps its earliest
    /// times, or without runs its newest files.
    fn fill(&self, runs: Vec<RunFiles>, has_runs: bool) -> HashSet<PathBuf> {
        let mut keep = HashSet::new();
        for mut files in runs {
            let room = self.max_files - keep.len();
            if room == 0 {
                break;
            }
            if files.len() > room {
                if !keep.is_empty() {
                    break;
                }
                // The newest run alone: its earliest times, or without
                // runs the newest files.
                if has_runs {
                    files.sort();
                } else {
                    files.sort_by(|a, b| b.cmp(a));
                }
                tracing::warn!(
                    "[{}] keeping {room} of {} files: max_files",
                    self.collection_id,
                    files.len()
                );
                files.truncate(room);
            }
            keep.extend(files.into_iter().map(|(_, path)| path.clone()));
        }
        keep
    }

    /// The catalog of the retained open files. A step that has another
    /// step before it than in the catalog served so far (a lead arrived
    /// late, or was removed, inside a run) moves the content version when
    /// the layout serves per-step amounts (#1165): the amount at that step
    /// changes under the same valid time and run, which is all the
    /// rendered caches key it on.
    fn build_catalog(&self, state: &mut PollState, keep: &HashSet<PathBuf>) -> Catalog {
        let mut runs: BTreeMap<RunKey, Run> = BTreeMap::new();
        // Of two files with a step at one valid time in one run, the greater
        // path wins, whatever the listing order.
        let mut files: Vec<&Arc<OpenFile>> = state
            .known
            .iter()
            .filter(|(path, _)| keep.contains(*path))
            .filter_map(|(_, known)| match known {
                Known::Open(file) => Some(file),
                _ => None,
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for file in files {
            let run = runs.entry(file.run).or_insert_with(|| Run {
                reference_time: file.run,
                steps: BTreeMap::new(),
            });
            for (index, &valid) in file.times.iter().enumerate() {
                run.steps.insert(
                    valid,
                    Step {
                        file: file.clone(),
                        index: index as u32,
                    },
                );
            }
        }
        let layout = state.layout.clone();
        if layout
            .as_ref()
            .is_some_and(|layout| !layout.per_step.is_empty())
            && catalog::steps_before_changed(&self.catalog.load().runs, &runs)
        {
            state.content_version += 1;
            tracing::info!(
                "[{}] a step inside a run was added or removed: per-step amounts drawn \
                 before are stale",
                self.collection_id
            );
        }
        let info = catalog::raster_info(layout.as_deref(), &runs, &self.titles);
        let mut catalog = Catalog {
            layout,
            run_times: catalog::run_times(&runs),
            runs,
            info: Arc::new(info),
            descriptions: Arc::default(),
            content_version: state.content_version,
            polled_at: Some(Utc::now()),
        };
        catalog.descriptions = Self::all_descriptions(&catalog);
        catalog
    }

    /// The parameter served as `parameter`, the first variable for `None`.
    fn param(layout: &Layout, parameter: Option<&str>) -> Result<Param, DataServerError> {
        match parameter {
            None => Ok(Param::Stored(0)),
            Some(name) => layout.param(name).ok_or_else(|| {
                DataServerError::InvalidParameter(format!(
                    "Parameter '{name}' is unavailable in this collection"
                ))
            }),
        }
    }

    /// The decoded field of variable `index` at `step`, served level
    /// `level` ([`Layout::map_level`]).
    fn field(
        &self,
        layout: &Layout,
        step: &Step,
        index: usize,
        level: usize,
    ) -> Result<field::Values, DataServerError> {
        field::read(
            &step.file,
            index,
            step.index,
            level,
            layout.grid.flipped(),
            &self.decodes,
        )
    }

    /// The fields `param` is drawn from at the step `selected` names and
    /// level `level`: a variable's own; a per-step amount's (#1165)
    /// accumulation at the step and at the run's step before (`None` at
    /// its first step). Each is read once through the field cache, so the
    /// field one frame reads is the next frame's step before.
    fn fields_of(
        &self,
        layout: &Layout,
        selected: &Selected<'_>,
        param: Param,
        level: usize,
    ) -> Result<(field::Values, Option<field::Values>), DataServerError> {
        let index = layout.source_of(param);
        let values = self.field(layout, selected.step, index, level)?;
        let before = match (param, selected.previous) {
            (Param::PerStep(_), Some(step)) => Some(self.field(layout, step, index, level)?),
            _ => None,
        };
        Ok((values, before))
    }
}

impl ds_poll::PollLoop for NetcdfEngine {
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

/// `param` drawn onto `map` (`size` pixels) from the fields
/// [`NetcdfEngine::fields_of`] read: a variable's field sampled in its
/// served unit, a per-step amount by [`sample_step_amount`].
fn draw(
    map: &OutputMap<'_>,
    size: (u32, u32),
    layout: &Layout,
    param: Param,
    (values, before): (field::Values, Option<field::Values>),
) -> Result<RasterTile, DataServerError> {
    let index = layout.source_of(param);
    match param {
        Param::Stored(_) => sample_display(map, layout, index, &values),
        Param::PerStep(_) => {
            sample_step_amount(map, size, layout, index, &values, before.as_deref())
        }
    }
}

impl MapEngine for NetcdfEngine {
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
        let catalog = self.catalog.load_full();
        let selected = catalog.select(reference_time, time)?;
        let layout = catalog
            .layout
            .as_ref()
            .ok_or_else(DataServerError::no_data_yet)?;
        let param = Self::param(layout, parameter)?;
        let level = layout.map_level(z)?;
        let fields = self.fields_of(layout, &selected, param, level)?;
        let map = layout.source.output_map(bbox, width, height, output_crs);
        draw(&map, (width, height), layout, param, fields)
    }

    /// Every band from the one step `select` picks and the one level
    /// `map_level` picks, sampled from one output→source map: the variables
    /// share the grid.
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
        let catalog = self.catalog.load_full();
        let selected = catalog.select(reference_time, time)?;
        let layout = catalog
            .layout
            .as_ref()
            .ok_or_else(DataServerError::no_data_yet)?;
        let params = parameters
            .iter()
            .map(|&p| Self::param(layout, Some(p)))
            .collect::<Result<Vec<_>, _>>()?;
        let level = layout.map_level(z)?;
        let map = layout.source.output_map(bbox, width, height, output_crs);
        params
            .into_iter()
            .map(|param| {
                let fields = self.fields_of(layout, &selected, param, level)?;
                draw(&map, (width, height), layout, param, fields)
            })
            .collect()
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.raster_info_shared()).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.catalog.load().info.clone()
    }

    /// The valid time `get_raster_tile` draws, through the same
    /// [`Catalog::select`]; a failed selection echoes the request, since
    /// the render then fails and caches nothing.
    fn resolve_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        match self.catalog.load().select(reference_time, time) {
            Ok(selected) => Some(selected.valid),
            Err(_) => time,
        }
    }

    /// A run's own valid times (#337), from the catalog snapshot.
    fn run_times(
        &self,
        _parameter: Option<&str>,
        run: DateTime<Utc>,
    ) -> Option<Arc<[DateTime<Utc>]>> {
        self.catalog.load().run_times.get(&run).cloned()
    }

    /// The run `get_raster_tile` draws from, through the same
    /// [`Catalog::select`], an older run's included when the newest does
    /// not cover the time; a failed selection echoes the request.
    fn resolve_reference_time(
        &self,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        match self.catalog.load().select(reference_time, time) {
            Ok(selected) => selected.reference_time,
            Err(_) => reference_time,
        }
    }

    /// The level `get_raster_tile` draws, through the SAME
    /// [`Layout::map_level`]: the level nearest `z`, else the bottom one
    /// (#1477). Every variable is on the one axis, at every step and run,
    /// so neither the parameter nor the frame changes it. `None` without
    /// an axis, or for a `z` that selects no level; before the first
    /// layout, `z`, whose render fails as it would.
    fn resolve_elevation(
        &self,
        _parameter: Option<&str>,
        z: Option<f64>,
        _time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        let catalog = self.catalog.load();
        let Some(layout) = catalog.layout.as_ref() else {
            return z;
        };
        let vertical = layout.vertical.as_ref()?;
        let level = layout.map_level(z).ok()?;
        vertical.levels.get(level).copied()
    }

    /// Moves when a catalogued file is replaced (#1067 decision 7): found
    /// by a poll, or by a remote read at once. The rendered caches key on
    /// it.
    fn content_version(&self) -> u64 {
        self.catalog.load().content_version + self.changes.bumps()
    }
}

/// The layout's wind facts for `ds_core::wind::DerivedWind` (#897): an `Arc`
/// built once with the layout, so the plan is built once per engine.
impl ds_core::wind::WindSource for NetcdfEngine {
    fn wind_facts(&self) -> Arc<ds_core::wind::WindFacts> {
        self.catalog
            .load()
            .layout
            .as_ref()
            .map_or_else(ds_core::wind::WindFacts::none, |layout| layout.wind.clone())
    }
}

/// Variable `index`'s stored field `values` sampled onto `map` in the unit
/// it is served in (#1209): each value is sampled in `f64` and converted
/// before it is narrowed, as engine-grib's map path converts, so a pixel is
/// what an EDR position query reads there ([`Layout::to_display`]).
fn sample_display(
    map: &OutputMap<'_>,
    layout: &Layout,
    index: usize,
    values: &[f32],
) -> Result<RasterTile, DataServerError> {
    match layout.display[index].filter(DisplayConversion::has_conversion) {
        Some(display) => map.sample_f32_with(values, None, |v| display.convert(v)),
        None => map.sample_f32(values, None),
    }
}

/// A per-step amount (#1165) of the accumulation variable `index` drawn
/// onto `map` (`width` × `height`): at each pixel, `values` (the step's
/// field) and `before` (the run's step before, `None` at its first step)
/// are each sampled where `map` puts the pixel, as [`OutputMap::sample_f32`]
/// samples, converted to the served unit in `f64`, and differenced by
/// [`catalog::step_amount`], before the pixel is narrowed: an EDR position
/// value there is the same number. Two fields sampled, never their
/// difference interpolated. A field of the wrong length is an `Engine`
/// error, as in `sample_f32`; the request deadline is checked per row.
fn sample_step_amount(
    map: &OutputMap<'_>,
    (width, height): (u32, u32),
    layout: &Layout,
    index: usize,
    values: &[f32],
    before: Option<&[f32]>,
) -> Result<RasterTile, DataServerError> {
    let (columns, rows) = layout.source.size();
    let cells = columns as usize * rows as usize;
    if let Some(field) = std::iter::once(values)
        .chain(before)
        .find(|field| field.len() != cells)
    {
        return Err(DataServerError::Engine(format!(
            "field has {} values for a {columns}x{rows} grid",
            field.len(),
        )));
    }
    let sample = |field: &[f32], position| {
        layout
            .source
            .value_at(field, None, position)
            .map(|raw| layout.to_display(index, raw))
    };
    let mut data = Vec::with_capacity(width as usize * height as usize);
    for oy in 0..height {
        deadline::check()?;
        for ox in 0..width {
            let amount = map.position(ox, oy).and_then(|position| {
                catalog::step_amount(
                    sample(values, position),
                    before.map(|before| sample(before, position)),
                )
            });
            data.push(amount.map_or(f32::NAN, |v| v as f32));
        }
    }
    Ok(RasterTile {
        width,
        height,
        values: RasterValues::F32 { data, nodata: None },
    })
}

/// Whether the scan's time limit has passed.
fn past(limits: &Limits) -> bool {
    limits.until.is_some_and(|until| Instant::now() >= until)
}

impl Drop for NetcdfEngine {
    fn drop(&mut self) {
        self.shutdown.shutdown();
    }
}

impl std::fmt::Debug for NetcdfEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let source = match &self.source {
            Source::Local { dir, .. } => dir.display().to_string(),
            Source::Remote(remote) => remote.origin.clone(),
        };
        f.debug_struct("NetcdfEngine")
            .field("collection_id", &self.collection_id)
            .field("source", &source)
            .finish_non_exhaustive()
    }
}
