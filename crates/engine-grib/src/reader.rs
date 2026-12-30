//! GRIB message fetch + decode.
//!
//! Uses the `grib` crate to decode GRIB2 messages fetched via byte-range
//! reads from `ds_storage::DataStore`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ds_core::error::DataServerError;
use ds_core::wind::VectorFrame;
use ds_storage::DataStore;
use grib::def::grib2::{template::Template5_200, DataRepresentationTemplate};
use grib::{Grib2SubmessageDecoder, GridDefinitionTemplateValues, GridPointIndex};

use crate::cache::{DecodedGrid, Lattice};
use crate::catalog::{MessageEntry, MAX_MESSAGE_LEN};
use crate::mesh::{MeshId, Meshes};
use crate::message_cache::MessageKey;

/// The most nodes a grid may have, checked from Section 3 before anything
/// is decoded or allocated for it (and before a point read indexes it):
/// 64 million, the source pixels one GeoTIFF map read may cover. The
/// largest grids this engine serves are global 0.1° fields, 3600 × 1801 =
/// 6.5 million nodes ([`crate::cache::LARGEST_GRID_NODES`]); a global
/// 0.05° grid, 7200 × 3601 = 25.9 million, fits as well. A field this large
/// decodes to 256 MB of `f32`. A message over it is undecodable, as one on
/// a grid template this engine does not read is.
pub(crate) const MAX_GRID_NODES: u64 = 64_000_000;

/// The most messages one source remembers as undecodable
/// ([`Undecodable`]): their keys and errors, a few hundred kilobytes.
const MAX_UNDECODABLE: usize = 4096;

/// How long a message whose full decode failed answers that error again
/// before the next read of it decodes it again ([`Undecodable`]): the
/// default GRIB poll interval. A payload replaced in place, as a corrupt or
/// partly written one may be, stays retryable, and one that never decodes
/// is decoded at most once per this time.
pub(crate) const UNDECODABLE_RETRY_AFTER: Duration = Duration::from_secs(600);

/// Messages handed to `grib`'s decoder, by parameter, for tests that a
/// message the checks refuse never reaches it. Each test names its own
/// parameter, so tests running at once count apart, on any thread.
#[cfg(test)]
static DECODER_RUNS: std::sync::LazyLock<Mutex<HashMap<String, usize>>> =
    std::sync::LazyLock::new(Mutex::default);

/// How many messages of `param` were handed to `grib`'s decoder.
#[cfg(test)]
pub(crate) fn decoder_runs(param: &str) -> usize {
    DECODER_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(param)
        .copied()
        .unwrap_or(0)
}

/// The messages of one source whose full decode failed, and the error
/// each gave: for [`UNDECODABLE_RETRY_AFTER`] after a failure, a read of one
/// answers that error again without fetching or decoding the message. The
/// first read after that decodes it again: a success forgets it, another
/// failure renews the time.
///
/// `grib` 0.20.3 ends its libaec stream only after a successful decode, so
/// each failed decode of a CCSDS payload keeps what libaec allocated for
/// it. Remembered, a message that fails costs that once per retry time,
/// not on every read of it.
///
/// Keyed as the message caches are ([`MessageKey`]: path, offset and
/// indexed length): a new run's messages are new keys, and a rebuilt engine
/// starts with none. Holds at most [`MAX_UNDECODABLE`]; past it, an
/// arbitrary one is forgotten for each new one.
#[derive(Default)]
pub(crate) struct Undecodable {
    /// The unstructured grids a message may be on.
    pub(crate) meshes: Meshes,
    failed: Mutex<HashMap<MessageKey, Failure>>,
    /// How far tests have moved this set's clock on.
    #[cfg(test)]
    skew: Mutex<Duration>,
}

/// A failed decode: its error, and when it last failed.
struct Failure {
    reason: Arc<str>,
    at: Instant,
}

impl Undecodable {
    /// The error an earlier decode of the message at `key` gave, if one
    /// failed within [`UNDECODABLE_RETRY_AFTER`].
    pub(crate) fn check(&self, key: &MessageKey) -> Result<(), DataServerError> {
        let now = self.now();
        match self
            .failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            Some(failure)
                if now.saturating_duration_since(failure.at) < UNDECODABLE_RETRY_AFTER =>
            {
                Err(DataServerError::Engine(failure.reason.to_string()))
            }
            _ => Ok(()),
        }
    }

    /// `bytes`, the whole message at `key`, decoded as [`decode_message`]
    /// decodes it, unless an earlier decode of it failed within
    /// [`UNDECODABLE_RETRY_AFTER`]: then that error, with no decode. A
    /// decode that fails is remembered, and one that succeeds forgotten.
    pub(crate) fn decode(
        &self,
        key: &MessageKey,
        bytes: &[u8],
        param: &str,
    ) -> Result<DecodedGrid, DataServerError> {
        self.check(key)?;
        let decoded = catching_panics(param, || decode(bytes, param, &self.meshes));
        match &decoded {
            Ok(_) => self.forget(key),
            Err(error) => self.remember(key, param, error),
        }
        decoded
    }

    /// Remember that `key` failed with `error`: a new failure logs a WARN,
    /// a retry that failed again renews the time and logs at debug, so a
    /// message that never decodes warns once.
    fn remember(&self, key: &MessageKey, param: &str, error: &DataServerError) {
        let reason: Arc<str> = match error {
            DataServerError::Engine(reason) => reason.as_str().into(),
            other => other.to_string().into(),
        };
        let at = self.now();
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = failed.get_mut(key) {
            *failure = Failure { reason, at };
            drop(failed);
            tracing::debug!(
                parameter = %param,
                error = %error,
                retry_after_secs = UNDECODABLE_RETRY_AFTER.as_secs(),
                "GRIB2 message still does not decode"
            );
            return;
        }
        if failed.len() >= MAX_UNDECODABLE {
            if let Some(other) = failed.keys().next().cloned() {
                failed.remove(&other);
            }
        }
        failed.insert(key.clone(), Failure { reason, at });
        drop(failed);
        tracing::warn!(
            parameter = %param,
            error = %error,
            retry_after_secs = UNDECODABLE_RETRY_AFTER.as_secs(),
            "GRIB2 message did not decode; reads of it answer this error without decoding it until the retry time"
        );
    }

    /// Forget a failure of `key`: it has now decoded, or the bytes that
    /// failed were a map read-ahead's fill, which leaves the cache
    /// ([`crate::message_cache::MessageCache::decoded`]) so that the next
    /// read fetches the message itself.
    pub(crate) fn forget(&self, key: &MessageKey) {
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if !failed.is_empty() {
            failed.remove(key);
        }
    }

    fn now(&self) -> Instant {
        Instant::now() + self.skew()
    }

    #[cfg(not(test))]
    fn skew(&self) -> Duration {
        Duration::ZERO
    }

    #[cfg(test)]
    fn skew(&self) -> Duration {
        *self.skew.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Move this set's clock on by `by`, for tests of the retry time.
    #[cfg(test)]
    pub(crate) fn advance(&self, by: Duration) {
        *self.skew.lock().unwrap_or_else(|e| e.into_inner()) += by;
    }

    /// How many messages are remembered.
    #[cfg(test)]
    pub(crate) fn remembered(&self) -> usize {
        self.failed.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Fetch and decode a single GRIB message from a data store.
///
/// If `entry.length` is `Some(_)`, a direct byte-range read is performed.
/// If it is `None` (the last record in a wgrib2 index file whose tail length
/// has not been resolved yet), this function issues a HEAD request on the
/// data file, computes the length as `file_size - offset`, and then fetches
/// the bytes. A length over [`MAX_MESSAGE_LEN`] is an error before the GET.
/// An entry that knows the most its file can hold (`at_most`) is read by a
/// range of that length, which the server cuts at the end of the file.
pub fn read_message(
    store: &DataStore,
    path: &ds_storage::object_store::path::Path,
    entry: &MessageEntry,
) -> Result<DecodedGrid, DataServerError> {
    let bytes = fetch_message_bytes(store, path, entry)?;
    decode_message(&bytes, &entry.param)
}

/// Fetch the indexed message range without decoding it. Shared by direct reads
/// and the optional compressed-message cache; metadata probes stay independent.
pub(crate) fn fetch_message_bytes(
    store: &DataStore,
    path: &ds_storage::object_store::path::Path,
    entry: &MessageEntry,
) -> Result<ds_storage::bytes::Bytes, DataServerError> {
    let length = match entry.size_hint() {
        Some(l) => l,
        None => {
            let meta = store.head(path).map_err(|e| {
                e.with_storage_context(format!(
                    "Failed to HEAD {path} for tail-length resolution of {}",
                    entry.param
                ))
            })?;
            let file_size = meta.size;
            if file_size <= entry.offset {
                return Err(DataServerError::Storage(format!(
                    "File {path} size {file_size} <= tail offset {}; \
                     data file may be truncated or mid-upload",
                    entry.offset
                )));
            }
            file_size - entry.offset
        }
    };
    // An indexed length is held to the limit when the index is read; this
    // is the last record's, which only the HEAD gives.
    if length > MAX_MESSAGE_LEN {
        return Err(DataServerError::Storage(format!(
            "GRIB message {} in {path} would be {length} bytes, over the \
             {MAX_MESSAGE_LEN}-byte limit",
            entry.param
        )));
    }

    let range = entry
        .offset
        .checked_add(length)
        .and_then(|end| Some(usize::try_from(entry.offset).ok()?..usize::try_from(end).ok()?))
        .filter(|range| !range.is_empty())
        .ok_or_else(|| {
            DataServerError::Storage(format!("Invalid GRIB message range for {}", entry.param))
        })?;
    // An upstream that kept refusing the read stays `Unavailable`, each
    // API's 503 (#1355).
    let bytes = store.get_range(path, range).map_err(|e| {
        e.with_storage_context(format!(
            "Failed to fetch GRIB message {}/{}",
            entry.param,
            entry.level.map_or("sfc".to_string(), |l| l.to_string()),
        ))
    })?;

    let whole = match entry.at_most.filter(|_| entry.length.is_none()) {
        Some(_) => entry.is_whole(&bytes),
        None => bytes.len() as u64 == length,
    };
    if !whole {
        return Err(DataServerError::Storage(format!(
            "Short GRIB message read for {}: expected {length} bytes, got {}",
            entry.param,
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Decode a GRIB2 message from raw bytes.
///
/// A panic in the `grib` crate, which decodes bytes from the source, is an
/// error for this field, never a failed worker that fails the whole query
/// (#1325). The decode reads only `bytes` and drops all it builds, so
/// nothing a panic interrupts is observed again; the workspace unwinds on
/// panic (no `panic = "abort"` profile). Known panics are checked before
/// the decode runs ([`crate::ccsds::check_sections`], [`check_data_section`]).
pub fn decode_message(bytes: &[u8], param: &str) -> Result<DecodedGrid, DataServerError> {
    catching_panics(param, || decode(bytes, param, &Meshes::default()))
}

/// The cell values of a message on an unstructured grid, in the grid's
/// order, and which grid: what a file of cell centres holds.
pub(crate) fn decode_cells(
    bytes: &[u8],
    param: &str,
) -> Result<(MeshId, Vec<f32>), DataServerError> {
    catching_panics(param, || {
        crate::ccsds::check_sections(bytes).map_err(|reason| invalid_message(param, reason))?;
        let grib2 = grib::from_reader(std::io::Cursor::new(bytes))
            .map_err(|e| invalid_message(param, &e.to_string()))?;
        let (_index, submessage) = grib2
            .iter()
            .next()
            .ok_or_else(|| invalid_message(param, "no submessages"))?;
        let grid_def = submessage.grid_def();
        let mesh = MeshId::of(grid_def)
            .ok_or_else(|| invalid_message(param, "not on an unstructured grid"))?;
        let cells = grid_def.num_points() as usize;
        if cells > ds_core::resample::unstructured::MAX_NODES {
            return Err(invalid_message(param, "more cells than a grid may have"));
        }
        Ok((mesh, unpack(submessage, bytes, None, cells, param)?))
    })
}

fn invalid_message(param: &str, reason: &str) -> DataServerError {
    DataServerError::Engine(format!("Invalid GRIB2 message for {param}: {reason}"))
}

/// `decode`'s result, or an error naming `param` if it panicked.
fn catching_panics<T>(
    param: &str,
    decode: impl FnOnce() -> Result<T, DataServerError> + std::panic::UnwindSafe,
) -> Result<T, DataServerError> {
    std::panic::catch_unwind(decode).unwrap_or_else(|_| {
        tracing::warn!(parameter = %param, "GRIB2 decoder panicked; the message is unreadable");
        Err(DataServerError::Engine(format!(
            "GRIB2 decoder panicked on the message for {param}"
        )))
    })
}

fn decode(bytes: &[u8], param: &str, meshes: &Meshes) -> Result<DecodedGrid, DataServerError> {
    crate::ccsds::check_sections(bytes).map_err(|reason| invalid_message(param, reason))?;
    let grib2 = grib::from_reader(std::io::Cursor::new(bytes)).map_err(|e| {
        DataServerError::Engine(format!("Failed to parse GRIB2 message for {param}: {e}"))
    })?;

    // A single byte-range-fetched message should contain exactly one submessage
    let (_index, submessage) = grib2.iter().next().ok_or_else(|| {
        DataServerError::Engine(format!("GRIB2 message for {param} contains no submessages"))
    })?;

    // Extract originating centre from Section 1 and discipline from Section 0.
    // Both are per-submessage accessors in grib 0.15.
    let centre = submessage.identification().centre_id();
    let discipline = submessage.indicator().discipline;

    // Extract grid definition
    let grid_def = submessage.grid_def();

    let unsupported = |reason: &str| {
        DataServerError::Engine(format!(
            "Invalid or unsupported GRIB2 grid for {param}: {reason}"
        ))
    };
    if let Some(id) = MeshId::of(grid_def) {
        let mesh = meshes
            .get(id)
            .ok_or_else(|| unsupported(&format!("no cell centres of unstructured grid {id}")))?;
        if grid_def.num_points() as usize != mesh.cells() {
            return Err(unsupported("another number of cells than its grid has"));
        }
        let metadata = crate::metadata::MessageMetadata::from_product(
            discipline,
            centre,
            submessage.prod_def(),
        )?;
        let uv_frame = uv_frame(grid_def);
        let cells = unpack(submessage, bytes, None, mesh.cells(), param)?;
        let values = mesh
            .resample(&cells)
            .ok_or_else(|| unsupported("not a field of its grid"))?;
        let lattice = mesh.lattice();
        return Ok(DecodedGrid {
            ni: lattice.nx,
            nj: lattice.ny,
            lon_first: lattice.west,
            lat_first: lattice.north,
            lon_inc: lattice.dx,
            lat_inc: -lattice.dy,
            values: Arc::new(values),
            triple: metadata.triple,
            centre,
            first_surface_type: metadata.first_surface_type,
            first_surface_value: metadata.first_surface_value,
            statistic: metadata.statistic,
            uv_frame,
        });
    }
    let layout = extract_grid_params(grid_def).map_err(|reason| unsupported(&reason))?;
    let expected = layout.ni.checked_mul(layout.nj).ok_or_else(|| {
        DataServerError::Engine(format!("GRIB2 grid dimensions overflow for {param}"))
    })?;
    if u64::from(grid_def.num_points()) != expected as u64 {
        return Err(DataServerError::Engine(format!(
            "GRIB2 grid point count mismatch for {param}"
        )));
    }

    let metadata =
        crate::metadata::MessageMetadata::from_product(discipline, centre, submessage.prod_def())?;
    let uv_frame = layout.uv_frame;
    let (ni, nj) = (layout.ni, layout.nj);
    let (lon_first, lat_first) = (layout.lon_first, layout.lat_first);
    let (lon_inc, lat_inc) = (layout.lon_inc, layout.lat_inc);
    let values = unpack(submessage, bytes, Some(layout), expected, param)?;

    Ok(DecodedGrid {
        ni,
        nj,
        lon_first,
        lat_first,
        lon_inc,
        lat_inc,
        values: Arc::new(values),
        triple: metadata.triple,
        centre: metadata.centre,
        first_surface_type: metadata.first_surface_type,
        first_surface_value: metadata.first_surface_value,
        statistic: metadata.statistic,
        uv_frame,
    })
}

/// The values of `submessage`, a message of `bytes`, on a grid of
/// `expected` nodes: placed by `layout`, rows north to south, or in the
/// order stored without one.
fn unpack<R: grib::Grib2Read>(
    submessage: grib::SubMessage<'_, R>,
    bytes: &[u8],
    layout: Option<GridLayout>,
    expected: usize,
    param: &str,
) -> Result<Vec<f32>, DataServerError> {
    check_data_section(&submessage, bytes, expected).map_err(|reason| {
        DataServerError::Engine(format!("Invalid GRIB2 data section for {param}: {reason}"))
    })?;

    // Decode values using Grib2SubmessageDecoder
    #[cfg(test)]
    {
        *DECODER_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(param.to_owned())
            .or_default() += 1;
    }
    let decoder = Grib2SubmessageDecoder::from(submessage).map_err(|e| {
        DataServerError::Engine(format!("Failed to create decoder for {param}: {e}"))
    })?;
    let mut decoded = decoder.dispatch().map_err(|e| {
        DataServerError::Engine(format!("Failed to decode GRIB2 values for {param}: {e}"))
    })?;

    // Preserve the usual row-major scan's allocation and decode fast path.
    // For other scan modes, place values using the decoder's storage-order
    // index iterator, then normalize both axes to west→east / north→south.
    let layout = layout.filter(|layout| !layout.canonical_scan);
    let values: Vec<f32> = if let Some(layout) = layout {
        let mut values = vec![f32::NAN; expected];
        for (i, j) in layout.indices {
            let value = decoded.next().ok_or_else(|| {
                DataServerError::Engine(format!("Too few GRIB2 values for {param}"))
            })?;
            let col = if layout.reverse_i {
                layout.ni - 1 - i
            } else {
                i
            };
            let row = if layout.reverse_j {
                layout.nj - 1 - j
            } else {
                j
            };
            values[row * layout.ni + col] = value;
        }
        if decoded.next().is_some() {
            return Err(DataServerError::Engine(format!(
                "Too many GRIB2 values for {param}"
            )));
        }
        values
    } else {
        decoded.collect()
    };
    if values.len() != expected {
        return Err(DataServerError::Engine(format!(
            "GRIB2 grid size mismatch for {param}: expected {expected}, got {}",
            values.len()
        )));
    }
    Ok(values)
}

/// What `grib`'s decoder takes on trust in Sections 5 to 7, checked before
/// it runs on a grid of `nodes` nodes, so that what it allocates and hands
/// libaec follows from the grid and the bytes:
/// - Section 5's count of encoded values fills the grid, one per node or
///   per bit the bitmap sets ([`crate::complex::check_encoded_count`]).
///   Decoders size their output by it, and `grib` checks it against the
///   bitmap only after decoding.
/// - CCSDS (template 5.42) coding parameters are ones libaec's decoder
///   takes ([`crate::ccsds::check_coding`]).
/// - Run-length packing (template 5.200) expands to exactly the encoded
///   values ([`check_run_lengths`]).
/// - Complex packing (templates 5.2 and 5.3) has every group it slices in
///   Section 7, which it slices without a bounds check (#1325,
///   [`crate::complex::check_section7`]).
/// - JPEG 2000 (template 5.40) declares an image of exactly the encoded
///   values ([`crate::jpeg2000::check_codestream`]).
///
/// Simple packing reads through a bounded iterator, and PNG is not built
/// in.
fn check_data_section<R>(
    submessage: &grib::SubMessage<'_, R>,
    bytes: &[u8],
    nodes: usize,
) -> Result<(), String> {
    let section5 = submessage.section5().map_err(|e| e.to_string())?;
    let template = &section5.payload.template;
    let values = section5.payload.num_encoded_points as usize;
    let section6 = submessage.6.body;
    match submessage
        .section6()
        .map_err(|e| e.to_string())?
        .payload
        .bitmap_indicator
    {
        255 => crate::complex::check_encoded_count(values, nodes, None)?,
        0 => {
            let bitmap = section6
                .offset
                .checked_add(6)
                .zip(section6.offset.checked_add(section6.size))
                .and_then(|(start, end)| bytes.get(start..end))
                .unwrap_or_default();
            crate::complex::check_encoded_count(values, nodes, Some(bitmap))?
        }
        // Another indicator, which `grib` refuses before it decodes.
        _ => {}
    }
    let section7 = submessage.7.body;
    let payload = section7
        .offset
        .checked_add(5)
        .zip(section7.offset.checked_add(section7.size))
        .and_then(|(start, end)| bytes.get(start..end))
        .ok_or("Section 7 outside the message")?;
    crate::ccsds::check_coding(template)?;
    crate::jpeg2000::check_codestream(template, values, payload)?;
    if let DataRepresentationTemplate::_5_200(template) = template {
        check_run_lengths(template, values, payload)?;
    }
    crate::complex::check_section7(template, values, payload)
}

/// Check what `grib`'s run-length decoder (template 5.200) expands before
/// it runs: it allocates each run whole, and compares the field's length
/// with the encoded values only once every run is expanded. Each value of
/// `bits` below `max_val + 1` is a level, one value; each above is a digit
/// of the run length of the level before it, in base `2^bits - max_val -
/// 1`, least significant first. The runs must expand to exactly `values`,
/// counted without passing it. `grib` computes the base in `u16`, and its
/// bit reader needs at least one bit per value: so 1 to 15 bits, and
/// `max_val` below `2^bits`.
fn check_run_lengths(
    template: &Template5_200,
    values: usize,
    payload: &[u8],
) -> Result<(), String> {
    let bits = u32::from(template.num_bits);
    if !(1..=15).contains(&bits) {
        return Err("run-length values not of 1 to 15 bits".into());
    }
    let level_end = u32::from(template.max_val) + 1;
    let digit_base = (1u32 << bits)
        .checked_sub(level_end)
        .ok_or("run-length maximum level past its bits")?;
    let values = values as u64;
    let (mut expanded, mut leveled, mut weight) = (0u64, false, 1u64);
    for k in 0..8 * payload.len() as u64 / u64::from(bits) {
        let Some(value) = crate::complex::read_bits(payload, k * u64::from(bits), bits) else {
            break;
        };
        if value < level_end {
            expanded += 1;
            leveled = true;
            weight = 1;
        } else if leveled {
            expanded = expanded.saturating_add(u64::from(value - level_end).saturating_mul(weight));
            weight = weight.saturating_mul(u64::from(digit_base));
        } else {
            return Err("a run before any level".into());
        }
        if expanded > values {
            return Err("runs longer than the field".into());
        }
    }
    if expanded != values {
        return Err("runs shorter than the field".into());
    }
    Ok(())
}

struct GridLayout {
    ni: usize,
    nj: usize,
    lon_first: f64,
    lat_first: f64,
    lon_inc: f64,
    lat_inc: f64,
    indices: grib::GridPointIndexIterator,
    reverse_i: bool,
    reverse_j: bool,
    canonical_scan: bool,
    uv_frame: VectorFrame,
}

/// The frame of the grid's vector components: GRIB2 flag table 3.3 bit 5
/// in the resolution-and-component flags. Read for every message, so a later
/// rotated or projected template cannot inherit the earth-relative
/// assumption; [`VectorFrame::Unknown`] for a template this engine cannot
/// read.
///
/// Template 3.101 has no such flag, and an unstructured grid no axes that a
/// component could follow: its u and v can only be the eastward and
/// northward ones, which is what DWD documents for ICON's `U_10M` and
/// `V_10M`.
pub(crate) fn uv_frame(grid_def: &grib::GridDefinition) -> VectorFrame {
    if grid_def.grid_tmpl_num() == crate::mesh::TEMPLATE {
        return VectorFrame::Earth;
    }
    match GridDefinitionTemplateValues::try_from(grid_def) {
        Ok(GridDefinitionTemplateValues::Template0(template)) => {
            VectorFrame::from_grib_flags(template.lat_lon.grid.resolution_and_component_flags.0)
        }
        _ => VectorFrame::Unknown,
    }
}

pub(crate) fn grid_geometry(
    grid_def: &grib::GridDefinition,
) -> Result<crate::metadata::GridGeometry, String> {
    let grid = extract_grid_params(grid_def)?;
    crate::metadata::GridGeometry::new(
        grid.ni,
        grid.nj,
        grid.lon_first,
        grid.lat_first,
        grid.lon_inc,
        grid.lat_inc,
    )
    .ok_or_else(|| "invalid geographic grid bounds".into())
}

/// A Template 3.0 grid's lattice, normalized as a decode normalizes it, and
/// whether its scan is canonical (mode 0: rows north to south, columns west
/// to east), in which packed value `k` is node `k` (#1300).
pub(crate) fn lattice(grid_def: &grib::GridDefinition) -> Result<(Lattice, bool), String> {
    let layout = extract_grid_params(grid_def)?;
    Ok((
        Lattice {
            ni: layout.ni,
            nj: layout.nj,
            lon_first: layout.lon_first,
            lat_first: layout.lat_first,
            lon_inc: layout.lon_inc,
            lat_inc: layout.lat_inc,
        },
        layout.canonical_scan,
    ))
}

/// Normalize the regular-grid geometry to west→east / north→south. The
/// index iterator handles column-major and alternating-row storage.
fn extract_grid_params(grid_def: &grib::GridDefinition) -> Result<GridLayout, String> {
    let GridDefinitionTemplateValues::Template0(template) =
        GridDefinitionTemplateValues::try_from(grid_def).map_err(|e| e.to_string())?
    else {
        return Err("only regular latitude/longitude grids are supported".into());
    };
    let ll = template.lat_lon;
    let grid = &ll.grid;
    if grid.ni == 0 || grid.nj == 0 || grid.ni == u32::MAX || grid.nj == u32::MAX {
        return Err("missing or zero grid dimensions".into());
    }
    if u64::from(grid.ni) * u64::from(grid.nj) > MAX_GRID_NODES {
        return Err(format!(
            "{} × {} nodes, more than the {MAX_GRID_NODES} a grid may have",
            grid.ni, grid.nj
        ));
    }
    // Section 3 angles are whole multiples of `basic / subdivisions` degrees,
    // microdegrees without a basic angle. Convert each with one division by
    // the subdivisions, last: 100 000 / 1e6 is the f64 nearest 0.1, but
    // 100 000 × 1e-6 is one ulp below it, which moved the bbox edges and
    // axes of every area on a 0.1° grid (#1342).
    let (basic, subdivisions) = if grid.initial_production_domain_basic_angle == 0 {
        (1.0, 1e6)
    } else {
        if grid.basic_angle_subdivisions == 0 || grid.basic_angle_subdivisions == u32::MAX {
            return Err("invalid basic-angle subdivisions".into());
        }
        (
            f64::from(grid.initial_production_domain_basic_angle),
            f64::from(grid.basic_angle_subdivisions),
        )
    };
    let degrees = |units: f64| units * basic / subdivisions;
    if ll.i_direction_inc == 0
        || ll.j_direction_inc == 0
        || ll.i_direction_inc == u32::MAX
        || ll.j_direction_inc == u32::MAX
    {
        return Err("missing or zero grid increments".into());
    }
    let ni = grid.ni as usize;
    let nj = grid.nj as usize;
    let (i_inc, j_inc) = (f64::from(ll.i_direction_inc), f64::from(ll.j_direction_inc));
    let reverse_i = !ll.scanning_mode.scans_positively_for_i();
    let reverse_j = ll.scanning_mode.scans_positively_for_j();
    // The western and northern nodes in Section 3 units, whole numbers and
    // so exact in f64, before the one conversion.
    let lon_first = degrees(
        f64::from(grid.first_point_lon)
            - if reverse_i {
                (ni - 1) as f64 * i_inc
            } else {
                0.0
            },
    );
    let lat_first = degrees(
        f64::from(grid.first_point_lat)
            + if reverse_j {
                (nj - 1) as f64 * j_inc
            } else {
                0.0
            },
    );
    let (lon_inc, lat_inc) = (degrees(i_inc), degrees(j_inc));
    Ok(GridLayout {
        ni,
        nj,
        lon_first: ds_core::geo::wrap_lon(lon_first),
        lat_first,
        lon_inc,
        lat_inc: -lat_inc,
        indices: ll.ij().map_err(|e| e.to_string())?,
        reverse_i,
        reverse_j,
        canonical_scan: ll.scanning_mode.0 == 0,
        uv_frame: VectorFrame::from_grib_flags(grid.resolution_and_component_flags.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_all_rectangular_scan_orders() {
        // Same physical grid in every storage order: NW=10, NE=20,
        // SW=30, SE=40. This table is independent of grib's index iterator.
        let cases = [
            (0x00, [10, 20, 30, 40]),
            (0x10, [10, 20, 40, 30]),
            (0x20, [10, 30, 20, 40]),
            (0x30, [10, 30, 40, 20]),
            (0x40, [30, 40, 10, 20]),
            (0x50, [30, 40, 20, 10]),
            (0x60, [30, 10, 40, 20]),
            (0x70, [30, 10, 20, 40]),
            (0x80, [20, 10, 40, 30]),
            (0x90, [20, 10, 30, 40]),
            (0xa0, [20, 40, 10, 30]),
            (0xb0, [20, 40, 30, 10]),
            (0xc0, [40, 30, 20, 10]),
            (0xd0, [40, 30, 10, 20]),
            (0xe0, [40, 20, 30, 10]),
            (0xf0, [40, 20, 10, 30]),
        ];
        for (scan, packed) in cases {
            let bytes = crate::test_support::message(scan, 0.0, packed, 103, 2);
            let grid = decode_message(&bytes, "TMP").unwrap();
            assert_eq!(*grid.values, vec![10.0, 20.0, 30.0, 40.0], "mode {scan:x}");
            assert_eq!(
                (grid.lon_first, grid.lat_first, grid.lon_inc, grid.lat_inc),
                (0.0, 1.0, 1.0, -1.0)
            );
            assert_eq!(grid.bilinear_value(0.5, 0.5), Some(25.0));
        }
    }

    /// #1325: a panic in the decoder fails its field, not the worker that
    /// runs the whole query.
    #[test]
    fn a_decoder_panic_is_an_error_for_its_field() {
        let error =
            catching_panics("TMP", || -> Result<(), _> { panic!("a decoder bug") }).unwrap_err();
        assert!(matches!(error, DataServerError::Engine(_)));
        assert!(error
            .to_string()
            .contains("panicked on the message for TMP"));
        assert_eq!(catching_panics("TMP", || Ok(7)).unwrap(), 7);
    }

    /// `bytes` decoded as `param`: the error's text, and whether `grib`'s
    /// decoder ran.
    fn refusal(bytes: &[u8], param: &str) -> (String, bool) {
        let runs = decoder_runs(param);
        let error = decode_message(bytes, param).unwrap_err().to_string();
        (error, decoder_runs(param) > runs)
    }

    /// A grid of more than `MAX_GRID_NODES` is refused from Section 3,
    /// before anything is decoded or allocated for it: by the full decode,
    /// and by the lattice the point readers and header probes read. A global
    /// 0.05° grid, four times the 0.1° grids served, is within it.
    #[test]
    fn grids_over_the_node_ceiling_are_refused_before_the_decoder() {
        let size = |bytes: &[u8]| {
            let grib2 = grib::from_reader(std::io::Cursor::new(bytes)).unwrap();
            let (_, message) = grib2.iter().next().unwrap();
            lattice(message.grid_def()).map(|(lattice, _)| (lattice.ni, lattice.nj))
        };
        let message = |ni, nj, step| {
            crate::test_support::constant_message(ni, nj, 0, 90_000_000, step, 0, 0.0)
        };
        assert_eq!(size(&message(7200, 3601, 50_000)), Ok((7200, 3601)));

        let over = message(8000, 8001, 10_000);
        const { assert!(8000 * 8001 > MAX_GRID_NODES) };
        let error = size(&over).unwrap_err();
        assert!(error.contains("more than the 64000000"), "{error}");
        let (error, decoded) = refusal(&over, "grid-ceiling");
        assert!(
            error.contains("Invalid or unsupported GRIB2 grid for grid-ceiling: 8000 × 8001 nodes"),
            "{error}"
        );
        assert!(!decoded, "the decoder ran");
    }

    /// Section 5's count of encoded values, which the decoders size their
    /// output by, must fill the grid before one runs: one value per node
    /// without a bitmap, one per bit the bitmap sets with one.
    #[test]
    fn encoded_values_that_do_not_fill_the_grid_are_refused_before_the_decoder() {
        use crate::test_support::{Complex, Value};

        // `message`'s Section 5 starts at 143, its count at octets 6 to 9,
        // and Section 6, the bitmap indicator at its octet 6, at 164.
        let simple = crate::test_support::message(0, 280.0, [1, 2, 3, 4], 103, 2);
        let (s5, s6) = (143, 164);
        assert_eq!((simple[s5 + 4], simple[s6 + 4]), (5, 6));
        let runs = decoder_runs("encoded-count");
        assert_eq!(
            decode_message(&simple, "encoded-count")
                .unwrap()
                .values
                .len(),
            4
        );
        assert_eq!(decoder_runs("encoded-count"), runs + 1);
        for (case, count, indicator, reason) in [
            (
                "one value more than the nodes",
                5u32,
                255u8,
                "differs from the grid",
            ),
            ("one value fewer", 3, 255, "differs from the grid"),
            (
                "the most a count states",
                u32::MAX,
                255,
                "differs from the grid",
            ),
            (
                "a bitmap Section 6 does not hold",
                4,
                0,
                "bitmap shorter than the grid",
            ),
        ] {
            let mut bytes = simple.clone();
            bytes[s5 + 5..s5 + 9].copy_from_slice(&count.to_be_bytes());
            bytes[s6 + 5] = indicator;
            let (error, decoded) = refusal(&bytes, "encoded-count");
            assert!(
                error.contains("Invalid GRIB2 data section for encoded-count")
                    && error.contains(reason),
                "{case}: {error}"
            );
            assert!(!decoded, "{case}: the decoder ran");
        }

        // A bitmap setting every node but each third: one value more than
        // the bits it sets. Template 5.3's Section 5 starts at 143 too.
        let bitmap: Vec<bool> = (0..360 * 181).map(|node| node % 3 != 0).collect();
        let set = bitmap.iter().filter(|&&set| set).count();
        let values: Vec<_> = (0..set).map(|k| Value::Present((k % 50) as i64)).collect();
        let masked = Complex {
            bitmap: Some(bitmap),
            ..Complex::global()
        }
        .message(&values);
        assert_eq!(
            decode_message(&masked, "bitmap-count")
                .unwrap()
                .values
                .len(),
            360 * 181
        );
        let mut bytes = masked.clone();
        bytes[s5 + 5..s5 + 9].copy_from_slice(&(set as u32 + 1).to_be_bytes());
        let (error, decoded) = refusal(&bytes, "bitmap-count");
        assert!(
            error.contains("bitmap does not count the encoded values"),
            "{error}"
        );
        assert!(!decoded, "the decoder ran");
    }

    /// Run-length packing (template 5.200) must expand to exactly the
    /// encoded values, its runs counted before `grib` allocates them, in
    /// values of 1 to 15 bits whose levels fit them.
    #[test]
    fn run_lengths_that_do_not_fill_the_field_are_refused_before_the_decoder() {
        use crate::test_support::run_length_message;

        // 8-bit values, levels 1 to 3: a value of 4 or more is a run-length
        // digit, 4 the base. Level 1, a run of two more, level 3.
        let levels = [10, 20, 30];
        let field = run_length_message(8, 3, &levels, &[1, 6, 3]);
        let runs = decoder_runs("run-length");
        let grid = decode_message(&field, "run-length").unwrap();
        assert_eq!(*grid.values, vec![10.0, 10.0, 10.0, 30.0]);
        assert_eq!(decoder_runs("run-length"), runs + 1);
        for (case, bits, max_val, payload, reason) in [
            (
                "a run past the field",
                8u8,
                3u16,
                &[1u8, 10][..],
                "runs longer than the field",
            ),
            (
                "runs short of the field",
                8,
                3,
                &[1, 2],
                "runs shorter than the field",
            ),
            (
                "a run before any level",
                8,
                3,
                &[6, 1, 2, 3],
                "a run before any level",
            ),
            ("zero-bit values", 0, 0, &[1, 6, 3], "not of 1 to 15 bits"),
            (
                "16-bit values",
                16,
                3,
                &[0, 1, 0, 1, 0, 1, 0, 1],
                "not of 1 to 15 bits",
            ),
            (
                "levels past the bits",
                2,
                4,
                &[0b0101_0101],
                "maximum level past its bits",
            ),
        ] {
            let bytes = run_length_message(bits, max_val, &levels, payload);
            let (error, decoded) = refusal(&bytes, "run-length");
            assert!(
                error.contains("Invalid GRIB2 data section for run-length")
                    && error.contains(reason),
                "{case}: {error}"
            );
            assert!(!decoded, "{case}: the decoder ran");
        }
    }

    /// A message whose decode failed answers that error again without
    /// being decoded, by its key, until `UNDECODABLE_RETRY_AFTER` has
    /// passed: the same bytes at another offset are decoded. After it, the
    /// next read decodes again; a failure renews the time, and a payload
    /// fixed in place decodes and is forgotten. The set holds at most
    /// `MAX_UNDECODABLE` messages.
    #[test]
    fn a_message_that_failed_to_decode_is_retried_after_the_retry_time() {
        // 16-bit values in Section 7's 4 bytes: two of the grid's 4 values.
        let fixed = crate::test_support::message(0, 280.0, [1, 2, 3, 4], 103, 2);
        let mut bytes = fixed.clone();
        bytes[143 + 19] = 16;
        let entry = |offset| MessageEntry {
            source_url: None,
            param: "undecodable".into(),
            levtype: "hag".into(),
            level: Some(2),
            offset,
            length: Some(bytes.len() as u64),
            step_kind: crate::wgrib2_index::StepKind::Instant,
            at_most: None,
        };
        let key = MessageKey::new("f000.grib2", &entry(0));
        let undecodable = Undecodable::default();
        let runs = decoder_runs("undecodable");
        let first = undecodable
            .decode(&key, &bytes, "undecodable")
            .unwrap_err()
            .to_string();
        assert!(
            first.contains("GRIB2 grid size mismatch for undecodable"),
            "{first}"
        );
        assert_eq!(decoder_runs("undecodable"), runs + 1);
        // Within the retry time: the error, no decode, even of the bytes
        // fixed in place.
        undecodable.advance(UNDECODABLE_RETRY_AFTER - Duration::from_secs(1));
        for message in [&bytes, &fixed] {
            let again = undecodable.decode(&key, message, "undecodable");
            assert_eq!(again.unwrap_err().to_string(), first);
        }
        assert_eq!(undecodable.check(&key).unwrap_err().to_string(), first);
        assert_eq!(decoder_runs("undecodable"), runs + 1, "decoded again");

        let elsewhere = MessageKey::new("f000.grib2", &entry(bytes.len() as u64));
        assert!(undecodable.check(&elsewhere).is_ok());
        assert!(undecodable
            .decode(&elsewhere, &bytes, "undecodable")
            .is_err());
        assert_eq!(decoder_runs("undecodable"), runs + 2);

        // After it: one more decode, which fails again and renews the time.
        undecodable.advance(Duration::from_secs(1));
        assert!(undecodable.check(&key).is_ok());
        assert!(undecodable.decode(&key, &bytes, "undecodable").is_err());
        assert_eq!(decoder_runs("undecodable"), runs + 3);
        assert!(undecodable.check(&key).is_err());
        assert!(undecodable.decode(&key, &fixed, "undecodable").is_err());
        assert_eq!(decoder_runs("undecodable"), runs + 3, "decoded again");

        // The payload fixed in place decodes after the time, and is
        // forgotten.
        undecodable.advance(UNDECODABLE_RETRY_AFTER);
        let grid = undecodable.decode(&key, &fixed, "undecodable").unwrap();
        assert_eq!(*grid.values, vec![281.0, 282.0, 283.0, 284.0]);
        assert_eq!(decoder_runs("undecodable"), runs + 4);
        assert!(undecodable.check(&key).is_ok());
        assert_eq!(undecodable.remembered(), 1, "only the other offset");

        let error = DataServerError::Engine("undecodable".into());
        for offset in 0..MAX_UNDECODABLE as u64 + 10 {
            undecodable.remember(&MessageKey::new("f001.grib2", &entry(offset)), "x", &error);
        }
        assert_eq!(undecodable.remembered(), MAX_UNDECODABLE);
    }

    #[test]
    fn basic_angle_is_respected_and_unsupported_scan_flags_rejected() {
        let mut bytes = crate::test_support::message(0, 0.0, [10, 20, 30, 40], 103, 2);
        // Section 3 starts after 16-byte indicator + 21-byte identification.
        let s3 = 37;
        bytes[s3 + 38..s3 + 42].copy_from_slice(&1u32.to_be_bytes());
        bytes[s3 + 42..s3 + 46].copy_from_slice(&1u32.to_be_bytes());
        for offset in [46, 59, 63, 67] {
            bytes[s3 + offset..s3 + offset + 4].copy_from_slice(&1u32.to_be_bytes());
        }
        let grid = decode_message(&bytes, "TMP").unwrap();
        assert_eq!(
            (grid.lon_inc, grid.lat_inc, grid.lat_first),
            (1.0, -1.0, 1.0)
        );
        bytes[s3 + 71] = 1; // unsupported staggered/offset grid flag
        assert!(decode_message(&bytes, "TMP").is_err());
    }

    #[test]
    fn microdegrees_convert_to_the_f64_nearest_each_angle() {
        // #1342: ECMWF's 0.1° global grid as its Section 3 states it, rows
        // north to south and, in scan mode 0x40, south to north from 90°S.
        // 100 000 × 1e-6 made the increment 0.09999999999999999, and the
        // northern row from 90°S 89.99999999999997.
        for (scan, lat_first) in [(0x00, 90_000_000), (0x40, -90_000_000)] {
            let bytes = crate::test_support::constant_message(
                3600,
                1801,
                180_000_000,
                lat_first,
                100_000,
                scan,
                0.0,
            );
            let grib2 = grib::from_reader(std::io::Cursor::new(bytes)).unwrap();
            let (_, message) = grib2.iter().next().unwrap();
            let (lattice, _) = lattice(message.grid_def()).unwrap();
            assert_eq!(
                (
                    lattice.lon_first,
                    lattice.lat_first,
                    lattice.lon_inc,
                    lattice.lat_inc
                ),
                (180.0, 90.0, 0.1, -0.1),
                "scan {scan:#x}"
            );
        }
    }

    #[test]
    fn decode_ecmwf_sample() {
        // This test uses the sample GRIB message downloaded from ECMWF open data:
        // s3://ecmwf-forecasts/20260405/00z/ifs/0p25/oper/20260405000000-0h-oper-fc.grib2
        // bytes 0-572554 (first message: specific humidity at 150 hPa)
        let path = std::path::Path::new("../../testdata/ecmwf/sample-message.grib2");
        if !path.exists() {
            eprintln!("Skipping decode test: sample data not available");
            return;
        }

        let bytes = std::fs::read(path).unwrap();
        let grid = decode_message(&bytes, "q").unwrap();

        // ECMWF IFS 0.25° global grid
        assert_eq!(grid.ni, 1440, "Expected 1440 longitude points");
        assert_eq!(grid.nj, 721, "Expected 721 latitude points");
        assert!(
            (grid.lon_inc - 0.25).abs() < 1e-6,
            "Expected 0.25° lon increment"
        );
        assert!(
            (grid.lat_inc - (-0.25)).abs() < 1e-6,
            "Expected -0.25° lat increment (N→S)"
        );
        assert!(
            (grid.lat_first - 90.0).abs() < 1e-6,
            "Expected first lat = 90°N"
        );
        assert_eq!(grid.values.len(), 1440 * 721);

        // Sanity: values should be physically reasonable for specific humidity at 150 hPa
        // (typically 0 to ~0.001 kg/kg in the stratosphere)
        let non_nan_count = grid.values.iter().filter(|v| !v.is_nan()).count();
        assert!(non_nan_count > 0, "Expected some non-NaN values");

        // Test nearest value extraction
        let helsinki = grid.nearest_value(25.0, 60.0);
        assert!(helsinki.is_some(), "Expected a value at Helsinki");
    }
}
