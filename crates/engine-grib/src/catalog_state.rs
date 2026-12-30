//! The catalog snapshot (#1559): the index files a GRIB source has read,
//! kept in the server's state store so a restart reads none it already
//! has.
//!
//! A GRIB source builds its catalog from the index sidecars alone, and a
//! restart used to read every one of them again: about 290 GETs per run of
//! a 0.1° IFS collection, for `max_runs` runs and one more. Index files are
//! not rewritten once published, so those reads are wasted, and they are
//! the burst a store throttling GETs (`503 SlowDown`, #1530) refuses: a
//! collection then came up with no runs. With `[server] state_dir` the
//! source snapshots its catalog's index files under `<collection id>.grib`
//! ([`KIND`]; the store, the atomic replace and the write policy are
//! `ds_core::state`'s) and restores them when it is built.
//!
//! **Restore.** The snapshot replaces reads, never listings. The first scan
//! lists the run prefixes as a cold start does, and an index file it lists
//! with the size and last-modified time the snapshot holds for it is taken
//! from the snapshot instead of read. One listed with another size or time
//! was written again and is read; one the store no longer lists is not
//! catalogued, and its entry is dropped with the prefix's listing. Taken
//! and read files are merged in the order a cold start reads them, so the
//! catalog after a restart is the one a cold start builds, without its
//! reads. Entries below a prefix no scan has listed (its LIST failed, or
//! the scan stopped short of it) are kept for [`RESTORED_MEMORY`] after
//! the first scan, and written back into each snapshot until then: a
//! prefix whose LIST failed at boot is still restored when a later poll
//! lists it, and a restart during an outage of the store does not
//! overwrite the snapshot with an empty catalog.
//!
//! **Not in the snapshot**, each rebuilt by the first scan as on a cold
//! start: the index files of runs `max_runs` evicted (`evicted_indexes`,
//! #1567), those of steps outside `time_window` (`passed_over`), those that gave no
//! entries (`refused`), the settled run prefixes and the
//! files a back-off left unread (#1530). The evicted
//! files stay out because a restart is where the catalog is rebuilt from
//! what the store holds: were the runs kept gone from the store, a restart
//! that still skipped the older runs as evicted would serve nothing, where
//! a cold start serves them. They cost reads only where one listed prefix
//! holds more runs than `max_runs` keeps (a fixed-prefix source): a remote
//! run is mostly evicted by a poll that skips its settled prefix, so it is
//! rarely in that memory.
//!
//! **The newest run, once it has finished publishing**, is named by
//! `finished_run` (#1603). A restart then keeps no run on top of `max_runs`
//! for the publishing grace (#1562), and its first scan does not list, nor
//! read, the run below the kept ones, provided the newest run prefix with
//! files still lists that run's files as the snapshot holds them
//! ([`Restored::holds_run`]). Any other listing (a newer run, files written
//! again, the kept runs gone) lists one run more, as a cold start does.
//! Absent while the newest run publishes, and from the snapshots of earlier
//! builds, whose restart reads that run once more.
//!
//! **Format: gzip-compressed JSON**, as the BUFR and CAP snapshots, at
//! gzip's fast level. A header (`format`, `version`, `collection`,
//! `written_at`, and the `source` settings that decide what an index file's
//! entries are: the store, the index format and suffixes, the `parameters`
//! filter), then one entry per index file, sorted by path: its listed size
//! and last-modified time, its run and step in minutes, and its messages after the
//! `parameters` filter, each `[param, levtype, level, offset, length,
//! kind]`; none when the filter dropped them all (#1604), which keeps a
//! restart from reading the file and gives the catalog no step. An offset is `null` where the message starts where the one
//! before it ends, as in every ECMWF and wgrib2 index; `kind` is `null` for
//! an instant. A snapshot whose `format`, `version`, `collection` or
//! `source` does not match, or that is malformed in any way, is rejected
//! whole: the engine logs it at INFO and its first scan reads every index
//! file, as without a snapshot.
//!
//! Measured (`snapshot_size_of_an_ecmwf_run`, `--ignored --nocapture`,
//! release build): three runs of 290 index files of 164 messages each, an
//! ECMWF open-data IFS run's layout (`max_runs = 2` and the run kept while
//! the newest publishes), are 4.9 MB of JSON and 1.2 MB gzipped, 1.4 KB
//! per index file, encoded in 38 ms and decoded in 39 ms. A raw ECMWF
//! index file is 35 KB, 2.8 KB at gzip's default level: the parsed
//! entries are the smaller snapshot, and the raw bytes are not kept in
//! memory to write. The entries decoded are the catalog's own (16.6 MB of
//! `MessageEntry`s for those three runs), moved into the catalog by the
//! first scan rather than copied. The four GFS 0.25° wgrib2 fixtures:
//! 2358 messages, 86 KB of JSON, 21 KB gzipped.

use std::collections::HashMap;
use std::io::{BufWriter, Read, Write};
use std::time::Instant;

use chrono::{DateTime, Utc};
use ds_core::config::GribConfig;
use ds_core::state::{
    collection_key, hours_minutes, StateError, StateStore, StateWriter, WriteOutcome, WritePolicy,
};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, MessageEntry, StepFile, MAX_MESSAGE_LEN};
use crate::index::{IndexFormat, IndexResult};
use crate::passed_over::PassedOver;
use crate::publication::{Publication, Version};
use crate::step::Step;
use crate::wgrib2_index::StepKind;
use crate::GribEngine;

/// The store key's kind: `<collection id>.grib`
/// (`ds_core::state::collection_key`).
pub(crate) const KIND: &str = "grib";
const FORMAT: &str = "meteocore/grib-catalog";
/// Bump on any non-additive change to this file's types, and when a parser
/// change gives an index file other entries: an unchanged file is taken from
/// the snapshot and never parsed again.
pub(crate) const VERSION: u32 = 6;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
/// Refuse to inflate a snapshot past this: a corrupt or foreign file must
/// not exhaust memory before it is rejected. Three runs of a GFS 0.25°
/// collection, 209 steps of 743 messages each, are about 17 MB of JSON.
const MAX_INFLATED_BYTES: u64 = 256 << 20;
/// JSON is written through this buffer into the compressor: serde_json
/// writes fragments of a few bytes.
const ENCODE_BUFFER_BYTES: usize = 64 * 1024;

/// How long the snapshot's entries no scan has taken are kept after the
/// first scan: the two days of run prefixes a scan lists
/// ([`crate::SCAN_DAYS`]). A remote run prefix leaves the scan window by
/// then, and an outage of the store at boot shorter than this still
/// restores the catalog when it ends.
pub(crate) const RESTORED_MEMORY: chrono::Duration =
    chrono::Duration::days(crate::SCAN_DAYS as i64);

/// The catalog snapshot's write policy: a changed catalog at most every
/// [`WritePolicy::WRITE_INTERVAL`] (five minutes), checked after every
/// poll's scan; an unchanged one rewritten at least every
/// [`WritePolicy::REFRESH_CAP`] (an hour), so the snapshot's `written_at`
/// stays near the server's last poll; failures warned at most every
/// [`WritePolicy::WARN_INTERVAL`]. `shutdown()` writes it whatever the
/// policy says; a crash re-reads at most the index files of the polls
/// since the last write, five minutes of them.
pub(crate) const WRITE_POLICY: WritePolicy = WritePolicy {
    min_interval: WritePolicy::WRITE_INTERVAL,
    refresh_interval: WritePolicy::REFRESH_CAP,
    warn_interval: WritePolicy::WARN_INTERVAL,
};

/// The settings that decide what a listed index file's entries are. A
/// snapshot written under others is not used: its entries could name
/// another store's files, or lack parameters the filter now keeps.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SourceRepr {
    data_path: Option<String>,
    endpoint: Option<String>,
    bucket: Option<String>,
    /// The Azure container's blob service URL and name (#1560). Not its
    /// token endpoint, which names no other files. Absent, as it was before
    /// Azure sources, for any other source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    azure: Option<String>,
    /// The fallback source, named alike (#1560): with one, an index's
    /// version is its size only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback: Option<String>,
    index_format: String,
    index_suffix: String,
    data_suffix: String,
    parameters: Option<Vec<String>>,
}

/// The locations without the credentials their URLs may carry (#1609).
impl std::fmt::Debug for SourceRepr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            data_path,
            endpoint,
            bucket,
            azure,
            fallback,
            index_format,
            index_suffix,
            data_suffix,
            parameters,
        } = self;
        let shown = |url: &Option<String>| url.as_deref().map(ds_core::redact::url);
        f.debug_struct("SourceRepr")
            .field("data_path", &shown(data_path))
            .field("endpoint", &shown(endpoint))
            .field("bucket", bucket)
            .field("azure", &shown(azure))
            .field("fallback", &shown(fallback))
            .field("index_format", index_format)
            .field("index_suffix", index_suffix)
            .field("data_suffix", data_suffix)
            .field("parameters", parameters)
            .finish()
    }
}

impl SourceRepr {
    pub(crate) fn of(config: &GribConfig, format: IndexFormat) -> Self {
        let (index_suffix, data_suffix) = crate::suffixes(config);
        let container = |azure: &ds_core::config::AzureSourceConfig| {
            format!("{}/{}", azure.blob_endpoint(), azure.container)
        };
        SourceRepr {
            data_path: config.data_path.as_deref().map(str::to_string),
            endpoint: config.endpoint.as_deref().map(str::to_string),
            bucket: config.bucket.clone(),
            azure: config.azure.as_ref().map(container),
            fallback: config.fallback.as_ref().map(|fallback| {
                match (&fallback.azure, &fallback.endpoint, &fallback.bucket) {
                    (Some(azure), _, _) => container(azure),
                    (None, endpoint, bucket) => format!(
                        "{}/{}",
                        endpoint.as_deref().unwrap_or_default(),
                        bucket.as_deref().unwrap_or_default()
                    ),
                }
            }),
            index_format: match format {
                IndexFormat::EcmwfJson => "ecmwf-json",
                IndexFormat::Wgrib2 => "wgrib2",
            }
            .into(),
            index_suffix: index_suffix.into(),
            data_suffix: data_suffix.into(),
            parameters: config.parameters.clone(),
        }
    }
}

/// [`StepKind`] other than an instant, its window in minutes, kept apart so
/// the parser's type is not the file format.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KindRepr {
    Accumulation(u32, u32),
    Average(u32, u32),
    Max(u32, u32),
    Min(u32, u32),
}

impl KindRepr {
    fn of(kind: StepKind) -> Option<Self> {
        match kind {
            StepKind::Instant => None,
            StepKind::Accumulation { start, end } => {
                Some(Self::Accumulation(start.as_minutes(), end.as_minutes()))
            }
            StepKind::Average { start, end } => {
                Some(Self::Average(start.as_minutes(), end.as_minutes()))
            }
            StepKind::MaxOverWindow { start, end } => {
                Some(Self::Max(start.as_minutes(), end.as_minutes()))
            }
            StepKind::MinOverWindow { start, end } => {
                Some(Self::Min(start.as_minutes(), end.as_minutes()))
            }
        }
    }

    fn kind(repr: Option<Self>) -> StepKind {
        let Some(repr) = repr else {
            return StepKind::Instant;
        };
        let (Self::Accumulation(start, end)
        | Self::Average(start, end)
        | Self::Max(start, end)
        | Self::Min(start, end)) = repr;
        let (start, end) = (Step::minutes(start), Step::minutes(end));
        match repr {
            Self::Accumulation(..) => StepKind::Accumulation { start, end },
            Self::Average(..) => StepKind::Average { start, end },
            Self::Max(..) => StepKind::MaxOverWindow { start, end },
            Self::Min(..) => StepKind::MinOverWindow { start, end },
        }
    }
}

// ---- writing ---------------------------------------------------------------

#[derive(Serialize)]
struct SnapshotOut<'a> {
    format: &'static str,
    version: u32,
    collection: &'a str,
    written_at: DateTime<Utc>,
    source: &'a SourceRepr,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_run: Option<DateTime<Utc>>,
    indexes: Vec<IndexOut<'a>>,
}

#[derive(Serialize)]
struct IndexOut<'a> {
    path: &'a str,
    size: u64,
    modified: DateTime<Utc>,
    run: DateTime<Utc>,
    step: u32,
    messages: Vec<MessageOut<'a>>,
}

/// `[param, levtype, level, offset, length, kind]`.
#[derive(Serialize)]
struct MessageOut<'a>(
    &'a str,
    &'a str,
    Option<u32>,
    Option<u64>,
    Option<u64>,
    Option<KindRepr>,
);

impl<'a> IndexOut<'a> {
    fn new(
        path: &'a str,
        (size, modified): Version,
        run: DateTime<Utc>,
        step: Step,
        messages: impl Iterator<Item = &'a MessageEntry>,
    ) -> Self {
        let mut end = None;
        let messages = messages
            .map(|m| {
                // Starts where the one before ends: implied.
                let offset = (end != Some(m.offset)).then_some(m.offset);
                end = m.length.and_then(|length| m.offset.checked_add(length));
                MessageOut(
                    &m.param,
                    &m.levtype,
                    m.level,
                    offset,
                    m.length,
                    KindRepr::of(m.step_kind),
                )
            })
            .collect();
        IndexOut {
            path,
            size,
            modified,
            run,
            step: step.as_minutes(),
            messages,
        }
    }
}

/// The snapshot of `catalog`, whose index files are `known` (each with
/// its version as listed), of the files the `parameters` filter emptied,
/// each without messages (`passed_over`, #1604), and of the `restored`
/// entries no scan has taken yet; `finished_run` is the newest run once it
/// has finished publishing (#1603). Returns the bytes and how many index
/// files they hold.
///
/// An index file's entries are the catalog's messages from its data file
/// (`path` with `index_suffix` replaced by `data_suffix`) at its run and
/// step, in catalog order: one file's messages are one block of its step.
/// A known file whose data file the catalog does not hold is left out.
pub(crate) fn encode(
    collection: &str,
    source: &SourceRepr,
    catalog: &Catalog,
    known: &HashMap<String, Version>,
    passed_over: &PassedOver,
    restored: &Restored,
    (written_at, finished_run): (DateTime<Utc>, Option<DateTime<Utc>>),
) -> Result<(Vec<u8>, usize), String> {
    // Each data file the catalog holds, with its run, step and step file.
    let mut files: HashMap<&str, (DateTime<Utc>, Step, &StepFile)> = HashMap::new();
    for run in catalog.runs.values() {
        for (&step, file) in &run.steps {
            let at = (run.reference_time, step, file);
            files.entry(file.grib_url.as_str()).or_insert(at);
            for message in &file.messages {
                files.entry(file.message_url(message)).or_insert(at);
            }
        }
    }
    let mut indexes = Vec::with_capacity(known.len() + restored.indexes.len());
    for (path, &version) in known {
        let data = path.replace(&source.index_suffix, &source.data_suffix);
        let Some(&(run, step, file)) = files.get(data.as_str()) else {
            continue;
        };
        let messages = file.messages.iter().filter(|m| file.message_url(m) == data);
        indexes.push(IndexOut::new(path, version, run, step, messages));
    }
    for (path, version, run, step) in passed_over.filtered() {
        // Never a known file too: a scan forgets it before reading it again.
        let none = std::iter::empty();
        indexes.push(IndexOut::new(path, version, run, step, none));
    }
    for (path, (version, parsed)) in &restored.indexes {
        // A path both read and restored is never both: taking removes it.
        indexes.push(IndexOut::new(
            path,
            *version,
            parsed.reference_time,
            parsed.step,
            parsed.messages.iter(),
        ));
    }
    // Same state, same bytes.
    indexes.sort_unstable_by(|a, b| a.path.cmp(b.path));
    let count = indexes.len();
    let snapshot = SnapshotOut {
        format: FORMAT,
        version: VERSION,
        collection,
        written_at,
        source,
        finished_run,
        indexes,
    };
    let mut out = BufWriter::with_capacity(
        ENCODE_BUFFER_BYTES,
        GzEncoder::new(Vec::new(), Compression::fast()),
    );
    serde_json::to_writer(&mut out, &snapshot).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    let bytes = out
        .into_inner()
        .map_err(|e| e.to_string())?
        .finish()
        .map_err(|e| e.to_string())?;
    Ok((bytes, count))
}

// ---- reading ---------------------------------------------------------------

/// Read first, so a snapshot of another version or collection is named as
/// such even when its body no longer parses.
#[derive(Deserialize)]
struct Header {
    format: String,
    version: u32,
    collection: String,
}

#[derive(Deserialize)]
struct SnapshotIn {
    written_at: DateTime<Utc>,
    source: SourceRepr,
    #[serde(default)]
    finished_run: Option<DateTime<Utc>>,
    indexes: Vec<IndexIn>,
}

#[derive(Deserialize)]
struct IndexIn {
    path: String,
    size: u64,
    modified: DateTime<Utc>,
    run: DateTime<Utc>,
    step: u32,
    messages: Vec<MessageIn>,
}

#[derive(Deserialize)]
struct MessageIn(
    String,
    String,
    Option<u32>,
    Option<u64>,
    Option<u64>,
    Option<KindRepr>,
);

/// A decoded snapshot.
pub(crate) struct Decoded {
    pub written_at: DateTime<Utc>,
    /// The newest run, if it had finished publishing.
    pub finished_run: Option<DateTime<Utc>>,
    pub restored: Restored,
    /// The runs its index files belong to.
    pub runs: usize,
}

/// Decode a snapshot of `collection` written under `source`; any mismatch
/// or malformed byte rejects it whole, with the reason.
pub(crate) fn decode(
    bytes: &[u8],
    collection: &str,
    source: &SourceRepr,
) -> Result<Decoded, String> {
    if !bytes.starts_with(&GZIP_MAGIC) {
        return Err("not a snapshot: not gzip-compressed".into());
    }
    let mut json = Vec::new();
    GzDecoder::new(bytes)
        .take(MAX_INFLATED_BYTES + 1)
        .read_to_end(&mut json)
        .map_err(|e| format!("not a snapshot: {e}"))?;
    if json.len() as u64 > MAX_INFLATED_BYTES {
        return Err(format!(
            "not a snapshot: inflates past {MAX_INFLATED_BYTES} bytes"
        ));
    }
    let header: Header =
        serde_json::from_slice(&json).map_err(|e| format!("not a snapshot: {e}"))?;
    if header.format != FORMAT {
        return Err(format!("unknown format '{}'", header.format));
    }
    if header.version != VERSION {
        return Err(format!(
            "snapshot version {} (this build reads {VERSION})",
            header.version
        ));
    }
    if header.collection != collection {
        return Err(format!(
            "snapshot of collection '{}', not '{collection}'",
            header.collection
        ));
    }
    let snapshot: SnapshotIn = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
    if snapshot.source != *source {
        return Err(
            "written under other source settings (store, index format or suffixes, \
             parameters)"
                .into(),
        );
    }
    let mut indexes = HashMap::with_capacity(snapshot.indexes.len());
    let mut runs = std::collections::HashSet::new();
    for index in snapshot.indexes {
        let mut end: Option<u64> = None;
        let mut messages = Vec::with_capacity(index.messages.len());
        for MessageIn(param, levtype, level, offset, length, kind) in index.messages {
            let offset = offset.or(end).ok_or_else(|| {
                format!(
                    "{}: an implied offset after a message of unknown length",
                    index.path
                )
            })?;
            // Written before the index parsers held every length to the limit.
            if let Some(length) = length.filter(|&length| length > MAX_MESSAGE_LEN) {
                return Err(format!(
                    "{}: '{param}' is {length} bytes long, over the {MAX_MESSAGE_LEN}-byte limit",
                    index.path
                ));
            }
            end = length.and_then(|length| offset.checked_add(length));
            messages.push(MessageEntry {
                source_url: None,
                param,
                step_kind: KindRepr::kind(kind),
                levtype,
                level,
                offset,
                length,
                at_most: None,
            });
        }
        runs.insert(index.run);
        let parsed = IndexResult {
            reference_time: index.run,
            step: Step::minutes(index.step),
            messages,
        };
        if indexes
            .insert(index.path.clone(), ((index.size, index.modified), parsed))
            .is_some()
        {
            return Err(format!("{}: listed twice", index.path));
        }
    }
    Ok(Decoded {
        written_at: snapshot.written_at,
        finished_run: snapshot.finished_run,
        restored: Restored {
            indexes,
            since: None,
            generation: 0,
        },
        runs: runs.len(),
    })
}

// ---- restored entries ------------------------------------------------------

/// The snapshot's index files no scan has taken yet, each with its version
/// as listed when it was read and its entries after the `parameters`
/// filter.
#[derive(Default)]
pub(crate) struct Restored {
    indexes: HashMap<String, (Version, IndexResult)>,
    /// When the first scan after the restore ran, by the engine's clock;
    /// `None` before it.
    since: Option<DateTime<Utc>>,
    /// Moves whenever `indexes` changes, which the next snapshot writes.
    generation: u64,
}

impl Restored {
    /// The entries of the index file at `path`, listed at `version`, when
    /// the snapshot holds them at that version. Either way the snapshot's
    /// entry is gone: a file written again is read, and its new entries
    /// are the catalog's.
    pub(crate) fn take(&mut self, path: &str, version: Version) -> Option<IndexResult> {
        let (held, parsed) = self.indexes.remove(path)?;
        self.generation += 1;
        (held == version).then_some(parsed)
    }

    /// Whether the files `listed` in one run prefix are those the snapshot
    /// holds of `run`: at least one of them, and none held at another
    /// version.
    pub(crate) fn holds_run(&self, run: DateTime<Utc>, listed: &HashMap<String, Version>) -> bool {
        let mut found = false;
        for (path, version) in listed {
            let Some((held, parsed)) = self.indexes.get(path) else {
                continue;
            };
            if held != version {
                return false;
            }
            found |= parsed.reference_time == run;
        }
        found
    }

    /// Forget the entries below a prefix `listed` in full: a scan offered
    /// every file it listed there, so one not taken is gone from the store
    /// or written again (and read).
    pub(crate) fn forget_below(&mut self, listed: &[ds_storage::object_store::path::Path]) {
        if self.indexes.is_empty() || listed.is_empty() {
            return;
        }
        let before = self.indexes.len();
        self.indexes.retain(|path, _| {
            let path = ds_storage::object_store::path::Path::from(path.as_str());
            !listed.iter().any(|prefix| path.prefix_matches(prefix))
        });
        if self.indexes.len() != before {
            self.generation += 1;
        }
    }

    /// Forget the entries no scan has taken once [`RESTORED_MEMORY`] has
    /// passed since the first scan, which a scan at `now` may be.
    pub(crate) fn expire(&mut self, now: DateTime<Utc>) {
        if self.indexes.is_empty() {
            return;
        }
        let since = *self.since.get_or_insert(now);
        if now - since >= RESTORED_MEMORY {
            self.indexes = HashMap::new();
            self.generation += 1;
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.indexes.len()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

// ---- the engine's side -------------------------------------------------------

impl GribEngine {
    /// The state writer of the catalog snapshot in `store`, with the
    /// snapshot it holds restored into the source (#1559): logged at INFO
    /// with its size, its age and how long it took, or why there is none to
    /// use (no snapshot, a corrupt one, another version or other source
    /// settings), never an error. The first scan then reads only the index
    /// files the snapshot does not hold as listed.
    pub(crate) fn restore_state(&self, store: std::sync::Arc<dyn StateStore>) -> StateWriter {
        let writer = StateWriter::new(
            store,
            collection_key(&self.collection_id, KIND),
            WRITE_POLICY,
        );
        let id = &self.collection_id;
        let at = writer.describe();
        let started = Instant::now();
        let bytes = match writer.load() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                tracing::info!(
                    "Collection '{id}': no GRIB catalog snapshot at {at}; the first scan \
                     reads every index file"
                );
                return writer;
            }
            Err(e) => {
                tracing::warn!(
                    "Collection '{id}': cannot read GRIB catalog snapshot {at}: {e}; the \
                     first scan reads every index file"
                );
                return writer;
            }
        };
        let source = SourceRepr::of(&self.source.config, self.source.index_format);
        match decode(&bytes, id, &source) {
            Ok(decoded) => {
                let age = (Utc::now() - decoded.written_at)
                    .to_std()
                    .unwrap_or_default();
                tracing::info!(
                    "Collection '{id}': restored the GRIB catalog snapshot {at}: {} index \
                     file(s) of {} run(s), {} bytes, written {} ago, decoded in {:.1?}; \
                     the first scan reads only index files it lists changed or new",
                    decoded.restored.len(),
                    decoded.runs,
                    bytes.len(),
                    hours_minutes(age),
                    started.elapsed()
                );
                *self
                    .source
                    .restored
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = decoded.restored;
                *self
                    .source
                    .publication
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Publication::restored(decoded.finished_run);
            }
            Err(reason) => tracing::info!(
                "Collection '{id}': GRIB catalog snapshot {at} not used ({reason}); the \
                 first scan reads every index file, and the next write replaces it"
            ),
        }
        writer
    }

    /// What the catalog snapshot's write policy compares: moves when the
    /// catalog does (its content fingerprint, which covers every message
    /// and data file), the files the filter emptied or the restored entries
    /// do, or the newest run finishes publishing.
    fn state_revision(&self, finished_run: Option<DateTime<Utc>>) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        self.source.catalog.load().content_version.hash(&mut hasher);
        self.source
            .restored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation()
            .hash(&mut hasher);
        self.source
            .passed_over
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation()
            .hash(&mut hasher);
        finished_run.hash(&mut hasher);
        hasher.finish()
    }

    /// Write the catalog snapshot when its write policy says so
    /// ([`WRITE_POLICY`]; `force` always writes). Called by the poll loop
    /// after each scan, on the poll runtime, and forced by `shutdown()`,
    /// the shutdown flush, logged at INFO with its duration and size. The
    /// encode reads the published catalog and the index files known, each
    /// under its lock for the encode only, so a flush never waits for a
    /// scan: one in progress may have files known that the published
    /// catalog lacks (left out) or the reverse (read again at a restart).
    /// Never fails the caller: a failed write keeps the previous snapshot
    /// and is logged, as a WARN at most every
    /// [`WritePolicy::WARN_INTERVAL`].
    ///
    /// Returns what the write policy did, `None` without a state store.
    pub(crate) fn write_state(&self, force: bool) -> Option<WriteOutcome> {
        let writer = self.source.state.as_ref()?;
        let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
        let started = Instant::now();
        let mut indexes = 0;
        let finished_run = self
            .source
            .publication
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished_run();
        let revision = self.state_revision(finished_run);
        let outcome = writer.write_if_due(revision, Instant::now(), force, || {
            let catalog = self.source.catalog.load_full();
            let known = self
                .source
                .known_indexes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let restored = self
                .source
                .restored
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let passed_over = self
                .source
                .passed_over
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let source = SourceRepr::of(&self.source.config, self.source.index_format);
            let (bytes, count) = encode(
                &self.collection_id,
                &source,
                &catalog,
                &known,
                &passed_over,
                &restored,
                (Utc::now(), finished_run),
            )
            .map_err(StateError::Encode)?;
            indexes = count;
            Ok(bytes)
        });
        let id = &self.collection_id;
        match &outcome {
            WriteOutcome::NotDue => {}
            WriteOutcome::Written { bytes } if force => tracing::info!(
                "Collection '{id}': GRIB catalog snapshot flushed in {:.1?}: {indexes} index \
                 file(s), {bytes} bytes to {}",
                started.elapsed(),
                writer.describe()
            ),
            WriteOutcome::Written { bytes } => tracing::debug!(
                "Collection '{id}': GRIB catalog snapshot written in {:.1?}: {indexes} index \
                 file(s), {bytes} bytes to {}",
                started.elapsed(),
                writer.describe()
            ),
            WriteOutcome::Failed { error, warn: true } => tracing::warn!(
                "Collection '{id}': cannot write GRIB catalog snapshot {}: {error}; the \
                 previous one stays; retrying every {} min, this warning repeats at most \
                 every {} min",
                writer.describe(),
                WRITE_POLICY.min_interval.as_secs() / 60,
                WRITE_POLICY.warn_interval.as_secs() / 60
            ),
            WriteOutcome::Failed { error, warn: false } => tracing::debug!(
                "Collection '{id}': GRIB catalog snapshot write failed again: {error}"
            ),
        }
        Some(outcome)
    }
}

#[cfg(test)]
mod tests;
