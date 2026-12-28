//! The state snapshot of a remote collection: what serving its catalogued
//! files needs, kept in the server's state store so a restart serves them
//! before any request to the source has succeeded.
//!
//! A remote collection used to start with nothing: it had to find its files
//! (HEADs or THREDDS catalogs) and read each one's metadata before it
//! served a field. A server that answers those requests 429 Too Many
//! Requests therefore left it without data for as long as the throttling
//! lasted, though it had served until the restart. With `[server]
//! state_dir` the collection writes its layout (variables and grid) and,
//! per open file, its key, version, run, valid times and how each
//! variable's fields are read under `<collection id>.netcdf` ([`KIND`]; the
//! store, the atomic replace and the write policy are `ds_core::state`'s).
//!
//! **Restore.** The engine publishes the snapshot's files as its catalog
//! when it is built, without a request and without a first scan. Its prober
//! starts from the same files and versions
//! (`ds_storage::discovery::TemplateProber::restore`), so the poll loop's
//! first tick checks them as it checks any published run: a file that
//! changed is read again, one that is gone is dropped, and a poll the
//! server refuses leaves the catalog as it is. Files outside the time
//! window, or of leads no longer configured, are dropped at once.
//!
//! **What a restart still reads.** Values are not in the snapshot. Through
//! OPeNDAP a field is one request, as ever, and a restored file is never
//! opened again. By HTTP range the file's metadata, which finding a chunk
//! needs, is not in the snapshot either: a restored file is opened by the
//! first field read from it ([`crate::source::RestoredNc`]) or by the first
//! poll that finds it listed at the same version, whichever comes first,
//! under the ingest id it was restored with.
//!
//! **Not kept.** A local directory's files (read again in milliseconds),
//! skipped files, and a collection on a curvilinear grid, whose node
//! positions are 12 bytes a node: it writes no snapshot and starts as
//! before.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufWriter, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use ds_core::config::{NetcdfAccess, NetcdfConfig};
use ds_core::geo::GeoTransform;
use ds_core::state::{
    collection_key, hours_minutes, StateError, StateStore, StateWriter, WriteOutcome, WritePolicy,
};
use ds_storage::discovery::RestoredFile;
use ds_storage::ObjectVersion;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use netcdf_reader::NcVariable;
use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, Layout, OpenFile};
use crate::dap::{Metadata, Projection};
use crate::ingest::{Dim, FieldRead, FileGrid, Level, Packing, Stored, Variable};
use crate::opendap::DapFile;
use crate::remote::RemoteFile;
use crate::source::{Reader, RestoredNc};
use crate::{decode_budget, next_file_id, Known, NetcdfEngine, Remote, Source};

/// The store key's kind: `<collection id>.netcdf`
/// (`ds_core::state::collection_key`).
pub(crate) const KIND: &str = "netcdf";
const FORMAT: &str = "meteocore/netcdf-catalog";
/// Bump on any non-additive change to this file's types or to the serde
/// form of those it takes from elsewhere (`GeoTransform` with its `Crs`,
/// `ObjectVersion`, [`Stored`], [`Dim`], [`Level`]), and when ingest reads
/// an unchanged file another way: a restored OPeNDAP file is not ingested
/// again.
pub(crate) const VERSION: u32 = 1;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
/// Refuse to inflate a snapshot past this: a corrupt or foreign file must
/// not exhaust memory before it is rejected.
const MAX_INFLATED_BYTES: u64 = 64 << 20;
/// JSON is written through this buffer into the compressor: serde_json
/// writes fragments of a few bytes.
const ENCODE_BUFFER_BYTES: usize = 64 * 1024;

/// A changed catalog at most every [`WritePolicy::WRITE_INTERVAL`] (five
/// minutes), checked after every poll; an unchanged one at least every
/// [`WritePolicy::REFRESH_CAP`] (an hour). `shutdown()` writes it whatever
/// the policy says.
pub(crate) const WRITE_POLICY: WritePolicy = WritePolicy {
    min_interval: WritePolicy::WRITE_INTERVAL,
    refresh_interval: WritePolicy::REFRESH_CAP,
    warn_interval: WritePolicy::WARN_INTERVAL,
};

/// The settings that decide which files the snapshot's keys name and what
/// was read from them. A snapshot written under others is not used. The
/// window, run hours, leads and `max_runs` are not among them: the restore
/// applies the current ones to the files.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SourceRepr {
    data_path: Option<String>,
    opendap: bool,
    catalog_url: Option<String>,
    prefix_pattern: Option<String>,
    filename_template: Option<String>,
    variables: Option<Vec<String>>,
    member: u64,
}

/// The locations without the credentials their URLs may carry (#1609).
impl std::fmt::Debug for SourceRepr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive, so a new field is shown or redacted on purpose.
        let Self {
            data_path,
            opendap,
            catalog_url,
            prefix_pattern,
            filename_template,
            variables,
            member,
        } = self;
        let shown = |url: &Option<String>| url.as_deref().map(ds_core::redact::url);
        f.debug_struct("SourceRepr")
            .field("data_path", &shown(data_path))
            .field("opendap", opendap)
            .field("catalog_url", &shown(catalog_url))
            .field("prefix_pattern", prefix_pattern)
            .field("filename_template", filename_template)
            .field("variables", variables)
            .field("member", member)
            .finish()
    }
}

impl SourceRepr {
    pub(crate) fn of(config: &NetcdfConfig) -> Self {
        SourceRepr {
            data_path: config.data_path.as_deref().map(str::to_string),
            opendap: config.access() == NetcdfAccess::Opendap,
            catalog_url: config.catalog_url.as_deref().map(str::to_string),
            prefix_pattern: config.prefix_pattern.clone(),
            filename_template: config.filename_template.clone(),
            variables: config.variables.clone(),
            member: config.member as u64,
        }
    }
}

/// The snapshot's writer, with the settings it is written under.
pub(crate) struct Snapshot {
    source: SourceRepr,
    writer: StateWriter,
}

// ---- the file's types ------------------------------------------------------

/// Read first, so a snapshot of another version or collection is named as
/// such even when its body no longer parses.
#[derive(Serialize, Deserialize)]
struct Header {
    format: String,
    version: u32,
    collection: String,
}

#[derive(Serialize)]
struct SnapshotOut<'a> {
    #[serde(flatten)]
    header: Header,
    written_at: DateTime<Utc>,
    source: &'a SourceRepr,
    transform: &'a GeoTransform,
    flipped: bool,
    variables: Vec<VariableRepr>,
    reads: Vec<Vec<ReadRepr>>,
    files: Vec<FileRepr>,
}

#[derive(Deserialize)]
struct SnapshotIn {
    written_at: DateTime<Utc>,
    source: SourceRepr,
    transform: GeoTransform,
    flipped: bool,
    variables: Vec<VariableRepr>,
    reads: Vec<Vec<ReadRepr>>,
    files: Vec<FileRepr>,
}

/// A [`Variable`].
#[derive(Serialize, Deserialize)]
struct VariableRepr {
    name: String,
    title: String,
    units: String,
    standard_name: Option<String>,
    levels: Vec<Level>,
    pressure: Option<Vec<f64>>,
}

/// How one variable is read ([`FieldRead`]), in the layout's variable
/// order. The files of a family are read alike, so each distinct list is
/// written once and a file names it by index.
#[derive(Serialize, Deserialize)]
struct ReadRepr {
    dims: Vec<Dim>,
    stored: Stored,
    unsigned: bool,
    /// Scale, offset and fill values as their bits: a fill may be NaN or
    /// infinite, which JSON has no number for.
    scale: u64,
    offset: u64,
    fill: Vec<u64>,
    chunk_bytes: u64,
    field_bytes: u64,
    levels: Vec<u64>,
    dap: Option<DapRepr>,
}

/// How a variable is asked for through OPeNDAP ([`Projection`]), and its
/// place in the dataset's order, in which replies come.
#[derive(Serialize, Deserialize)]
struct DapRepr {
    path: String,
    leaf: String,
    place: usize,
}

#[derive(Serialize, Deserialize)]
struct FileRepr {
    key: String,
    version: ObjectVersion,
    /// `RestoredFile::listed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listed: Option<ObjectVersion>,
    run: Option<DateTime<Utc>>,
    times: Vec<DateTime<Utc>>,
    /// Index into the snapshot's `reads`.
    reads: usize,
    /// `DapFile::served`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    served: Option<DateTime<Utc>>,
}

impl VariableRepr {
    fn of(variable: &Variable) -> Self {
        let Variable {
            name,
            title,
            units,
            standard_name,
            levels,
            pressure,
        } = variable;
        Self {
            name: name.to_string(),
            title: title.clone(),
            units: units.clone(),
            standard_name: standard_name.clone(),
            levels: levels.clone(),
            pressure: pressure.clone(),
        }
    }

    fn variable(self) -> Variable {
        Variable {
            name: self.name.into(),
            title: self.title,
            units: self.units,
            standard_name: self.standard_name,
            levels: self.levels,
            pressure: self.pressure,
        }
    }
}

impl ReadRepr {
    fn of(read: &FieldRead, dap: Option<DapRepr>) -> Self {
        let FieldRead {
            name: _, // the layout's
            dims,
            stored,
            unsigned,
            packing,
            chunk_bytes,
            field_bytes,
            levels,
        } = read;
        Self {
            dims: dims.clone(),
            stored: *stored,
            unsigned: *unsigned,
            scale: packing.scale.to_bits(),
            offset: packing.offset.to_bits(),
            fill: packing.fill.iter().map(|v| v.to_bits()).collect(),
            chunk_bytes: *chunk_bytes,
            field_bytes: *field_bytes,
            levels: levels.clone(),
            dap,
        }
    }

    fn read(&self, name: &Arc<str>) -> FieldRead {
        FieldRead {
            name: name.clone(),
            dims: self.dims.clone(),
            stored: self.stored,
            unsigned: self.unsigned,
            packing: Packing {
                scale: f64::from_bits(self.scale),
                offset: f64::from_bits(self.offset),
                fill: self.fill.iter().map(|&bits| f64::from_bits(bits)).collect(),
            },
            chunk_bytes: self.chunk_bytes,
            field_bytes: self.field_bytes,
            levels: self.levels.clone(),
        }
    }
}

// ---- writing ---------------------------------------------------------------

/// The catalogued files, each once, by path.
fn files(catalog: &Catalog) -> BTreeMap<&PathBuf, &Arc<OpenFile>> {
    catalog
        .runs
        .values()
        .flat_map(|run| run.steps.values())
        .map(|step| (&step.file.path, &step.file))
        .collect()
}

/// The snapshot of `catalog`'s files, `listed` holding the versions their
/// THREDDS catalog states where those are not the files' own. Returns the
/// bytes and the number of files; `None` when there is nothing a restart
/// could serve: no file yet, or a curvilinear grid.
pub(crate) fn encode(
    collection: &str,
    source: &SourceRepr,
    catalog: &Catalog,
    listed: &HashMap<String, ObjectVersion>,
    written_at: DateTime<Utc>,
) -> Result<Option<(Vec<u8>, usize)>, String> {
    let Some(layout) = &catalog.layout else {
        return Ok(None);
    };
    let FileGrid::Regular { transform, flipped } = &layout.grid else {
        return Ok(None);
    };
    let mut table: Vec<Vec<ReadRepr>> = Vec::new();
    let mut places: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for (path, file) in files(catalog) {
        let dap = match &file.reader {
            Reader::Dap(dap) => Some(dap),
            _ => None,
        };
        let reads: Vec<ReadRepr> = file
            .reads
            .iter()
            .map(|read| {
                let projection = dap.and_then(|dap| {
                    dap.projections()
                        .enumerate()
                        .find(|(_, (name, _))| *name == &*read.name)
                        .map(|(place, (_, projection))| DapRepr {
                            path: projection.path.clone(),
                            leaf: projection.leaf.clone(),
                            place,
                        })
                });
                ReadRepr::of(read, projection)
            })
            .collect();
        let text = serde_json::to_string(&reads).map_err(|e| e.to_string())?;
        let place = *places.entry(text).or_insert_with(|| {
            table.push(reads);
            table.len() - 1
        });
        let key = path.to_string_lossy().into_owned();
        out.push(FileRepr {
            listed: listed.get(&key).cloned(),
            key,
            version: file.identity.clone(),
            run: file.run,
            times: file.times.clone(),
            reads: place,
            served: dap.and_then(DapFile::served),
        });
    }
    if out.is_empty() {
        return Ok(None);
    }
    let count = out.len();
    let snapshot = SnapshotOut {
        header: Header {
            format: FORMAT.into(),
            version: VERSION,
            collection: collection.into(),
        },
        written_at,
        source,
        transform,
        flipped: *flipped,
        variables: layout.variables.iter().map(VariableRepr::of).collect(),
        reads: table,
        files: out,
    };
    let mut out = BufWriter::with_capacity(
        ENCODE_BUFFER_BYTES,
        GzEncoder::new(Vec::new(), Compression::fast()),
    );
    serde_json::to_writer(&mut out, &snapshot).map_err(|e| e.to_string())?;
    let bytes = out
        .into_inner()
        .map_err(|e| e.to_string())?
        .finish()
        .map_err(|e| e.to_string())?;
    Ok(Some((bytes, count)))
}

// ---- reading ---------------------------------------------------------------

/// A decoded snapshot, checked to be consistent with itself.
pub(crate) struct Decoded {
    written_at: DateTime<Utc>,
    grid: FileGrid,
    variables: Vec<Variable>,
    reads: Vec<Vec<ReadRepr>>,
    files: Vec<FileRepr>,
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
            "written under other source settings (data_path, access, catalog_url, name \
             patterns, variables or member)"
                .into(),
        );
    }
    let variables: Vec<Variable> = snapshot
        .variables
        .into_iter()
        .map(VariableRepr::variable)
        .collect();
    let grid = FileGrid::Regular {
        transform: snapshot.transform,
        flipped: snapshot.flipped,
    };
    let (nx, ny) = grid.size();
    if variables.is_empty() || nx == 0 || ny == 0 {
        return Err("no variable or no grid".into());
    }
    for reads in &snapshot.reads {
        if reads.len() != variables.len() {
            return Err("a file reads another number of variables than the collection's".into());
        }
        for (read, variable) in reads.iter().zip(&variables) {
            let shape = read.read(&variable.name).shape();
            let levels = variable.pressure.as_ref().map_or(0, Vec::len);
            if shape != (ny as usize, nx as usize)
                || read.levels.len() != levels
                || read.dap.is_some() != source.opendap
            {
                return Err(format!(
                    "'{}' is read in a way that does not fit the collection's grid, levels or \
                     access",
                    variable.name
                ));
            }
        }
    }
    let mut keys = HashSet::new();
    for file in &snapshot.files {
        if file.reads >= snapshot.reads.len() || file.times.is_empty() {
            return Err(format!("{}: without reads or times", file.key));
        }
        if !keys.insert(&file.key) {
            return Err(format!("{}: listed twice", file.key));
        }
    }
    Ok(Decoded {
        written_at: snapshot.written_at,
        grid,
        variables,
        reads: snapshot.reads,
        files: snapshot.files,
    })
}

/// What reading a restored OPeNDAP file's fields needs of its metadata: the
/// served variables, in the dataset's order.
fn dap_metadata(variables: &[Variable], reads: &[ReadRepr]) -> Metadata {
    let mut served: Vec<(&DapRepr, &Variable, &ReadRepr)> = reads
        .iter()
        .zip(variables)
        .filter_map(|(read, variable)| Some((read.dap.as_ref()?, variable, read)))
        .collect();
    served.sort_by_key(|(dap, ..)| dap.place);
    Metadata {
        variables: served
            .iter()
            .map(|(_, variable, read)| NcVariable {
                name: variable.name.to_string(),
                dimensions: Vec::new(),
                dtype: read.stored.dtype(),
                attributes: Vec::new(),
                data_offset: 0,
                _data_size: 0,
                is_record_var: false,
                record_size: 0,
            })
            .collect(),
        projections: served
            .iter()
            .map(|(dap, ..)| Projection {
                path: dap.path.clone(),
                leaf: dap.leaf.clone(),
            })
            .collect(),
    }
}

// ---- the engine's side -------------------------------------------------------

impl NetcdfEngine {
    /// The writer of the state snapshot in `store`, and whether the
    /// snapshot it held is now the catalog: logged at INFO, or why there is
    /// none to use, never an error.
    pub(crate) fn restore_state(
        &self,
        store: Arc<dyn StateStore>,
        remote: &Remote,
        source: SourceRepr,
    ) -> (Snapshot, bool) {
        let mut snapshot = Snapshot {
            writer: StateWriter::new(
                store,
                collection_key(&self.collection_id, KIND),
                WRITE_POLICY,
            ),
            source,
        };
        let id = &self.collection_id;
        let at = snapshot.writer.describe();
        let started = Instant::now();
        let bytes = match snapshot.writer.load() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                tracing::info!(
                    "Collection '{id}': no NetCDF catalog snapshot at {at}; starting from the \
                     remote files"
                );
                return (snapshot, false);
            }
            Err(e) => {
                tracing::warn!(
                    "Collection '{id}': cannot read NetCDF catalog snapshot {at}: {e}; starting \
                     from the remote files"
                );
                return (snapshot, false);
            }
        };
        let now = Utc::now();
        let restored = decode(&bytes, id, &snapshot.source).and_then(|decoded| {
            let age = (now - decoded.written_at).to_std().unwrap_or_default();
            let held = decoded.files.len();
            match self.install(decoded, remote, now) {
                0 => Err(format!(
                    "none of its {held} file(s) is in the time window with a configured run \
                     hour and lead; written {} ago",
                    hours_minutes(age)
                )),
                files => Ok((files, held, age)),
            }
        });
        match restored {
            Ok((files, held, age)) => {
                tracing::info!(
                    "Collection '{id}': restored the NetCDF catalog snapshot {at}: {files} of \
                     {held} file(s), {} run(s), {} bytes, written {} ago, in {:.1?}; served \
                     now, checked by the first poll",
                    self.catalog.load().runs.len(),
                    bytes.len(),
                    hours_minutes(age),
                    started.elapsed()
                );
                let revision = self.state_revision();
                snapshot.writer.mark_restored(revision, age, Instant::now());
                (snapshot, true)
            }
            Err(reason) => {
                tracing::info!(
                    "Collection '{id}': NetCDF catalog snapshot {at} not used ({reason}); \
                     starting from the remote files, and the next write replaces it"
                );
                (snapshot, false)
            }
        }
    }

    /// Make the files of `decoded` the prober takes the catalog; returns
    /// how many it serves.
    fn install(&self, decoded: Decoded, remote: &Remote, now: DateTime<Utc>) -> usize {
        let Decoded {
            grid,
            variables,
            reads,
            files,
            ..
        } = decoded;
        let given = files
            .iter()
            .map(|file| RestoredFile {
                key: file.key.clone(),
                version: file.version.clone(),
                listed: file.listed.clone(),
            })
            .collect();
        let mut finder = remote.finder.lock().unwrap_or_else(|e| e.into_inner());
        let kept: HashSet<String> = finder
            .restore(given, now)
            .into_iter()
            .map(|file| file.key)
            .collect();
        if kept.is_empty() {
            return 0;
        }
        *remote.listed.lock().unwrap_or_else(|e| e.into_inner()) = finder.listed_versions();
        drop(finder);

        let layout = Layout::new(variables, grid, self.derive_per_step);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for file in files.into_iter().filter(|file| kept.contains(&file.key)) {
            let id = next_file_id();
            let reads = &reads[file.reads];
            let reader = if remote.access == NetcdfAccess::Opendap {
                Reader::Dap(DapFile::restored(
                    remote.host.clone(),
                    &remote.origin,
                    &file.key,
                    file.version.clone(),
                    id,
                    self.changes.clone(),
                    decode_budget::BUDGET.clone(),
                    dap_metadata(&layout.variables, reads),
                    file.served,
                ))
            } else {
                Reader::Restored(RestoredNc::new(Arc::new(RemoteFile::new(
                    remote.host.clone(),
                    &remote.origin,
                    &file.key,
                    file.version.clone(),
                    id,
                    remote.tuning,
                    self.changes.clone(),
                ))))
            };
            let mut open = OpenFile {
                id,
                path: PathBuf::from(file.key),
                identity: file.version,
                run: file.run,
                times: file.times,
                reads: reads
                    .iter()
                    .zip(&layout.variables)
                    .map(|(read, variable)| read.read(&variable.name))
                    .collect(),
                heap_bytes: 0,
                reader,
            };
            open.heap_bytes = open.reader.heap_estimate(0, 0, 0) + open.own_heap_bytes();
            state
                .known
                .insert(open.path.clone(), Known::Open(Arc::new(open)));
        }
        state.layout = Some(Arc::new(layout));
        state.restored = true;
        let keep = self.retained(&mut state);
        self.publish(&mut state, &keep);
        keep.len()
    }

    /// What the write policy compares: moves with the files catalogued
    /// (each ingest has an id of its own) and the content version.
    fn state_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let catalog = self.catalog.load();
        let mut hasher = std::hash::DefaultHasher::new();
        catalog.content_version.hash(&mut hasher);
        for file in files(&catalog).values() {
            file.id.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Write the snapshot when its write policy says so ([`WRITE_POLICY`];
    /// `force` always writes). Called by the poll loop after each poll, on
    /// the poll runtime, and forced by `shutdown()`. It encodes the
    /// published catalog, so a flush never waits for a scan. A catalog with
    /// nothing to restore writes nothing and leaves the snapshot there is.
    /// Never fails the caller.
    ///
    /// Returns what the write policy did; `None` without a state store, for
    /// a local directory, or with nothing to write.
    pub(crate) fn write_state(&self, force: bool) -> Option<WriteOutcome> {
        let Source::Remote(remote) = &self.source else {
            return None;
        };
        let snapshot = self.snapshot.as_ref()?;
        {
            let catalog = self.catalog.load();
            let regular = |layout: &Arc<Layout>| layout.grid.transform().is_some();
            if catalog.runs.is_empty() || !catalog.layout.as_ref().is_some_and(regular) {
                return None;
            }
        }
        let mut snapshot = snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let Snapshot { source, writer } = &mut *snapshot;
        let started = Instant::now();
        let mut count = 0;
        let outcome = writer.write_if_due(self.state_revision(), Instant::now(), force, || {
            let listed = remote
                .listed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let catalog = self.catalog.load_full();
            let (bytes, files) = encode(&self.collection_id, source, &catalog, &listed, Utc::now())
                .and_then(|encoded| encoded.ok_or_else(|| "no file to write".into()))
                .map_err(StateError::Encode)?;
            count = files;
            Ok(bytes)
        });
        let id = &self.collection_id;
        match &outcome {
            WriteOutcome::NotDue => {}
            WriteOutcome::Written { bytes } if force => tracing::info!(
                "Collection '{id}': NetCDF catalog snapshot flushed in {:.1?}: {count} file(s), \
                 {bytes} bytes to {}",
                started.elapsed(),
                writer.describe()
            ),
            WriteOutcome::Written { bytes } => tracing::debug!(
                "Collection '{id}': NetCDF catalog snapshot written in {:.1?}: {count} file(s), \
                 {bytes} bytes to {}",
                started.elapsed(),
                writer.describe()
            ),
            WriteOutcome::Failed { error, warn: true } => tracing::warn!(
                "Collection '{id}': cannot write NetCDF catalog snapshot {}: {error}; the \
                 previous one stays; retrying every {} min, this warning repeats at most \
                 every {} min",
                writer.describe(),
                WRITE_POLICY.min_interval.as_secs() / 60,
                WRITE_POLICY.warn_interval.as_secs() / 60
            ),
            WriteOutcome::Failed { error, warn: false } => tracing::debug!(
                "Collection '{id}': NetCDF catalog snapshot write failed again: {error}"
            ),
        }
        Some(outcome)
    }
}

#[cfg(test)]
pub(crate) mod tests;
