//! ODIM_H5 composite-reflectivity reader.
//!
//! Parses the four pieces of metadata that distinguish an ODIM
//! composite (COMP) file from an arbitrary HDF5 file:
//!
//! - `/what` — `object` (`"COMP"`), `date`/`time` (UTC stamp)
//! - `/where` — `projdef` (PROJ.4 string), `xsize`/`ysize`,
//!   four corner coordinates in WGS84
//! - per-quantity `what` group — `quantity`, `gain`, `offset`, `nodata`
//! - `/dataset1/data1/data` — the raw 2D scaled-integer pixel array
//!
//! Verified producers (and their layout quirks):
//!
//! | Producer | ODIM version | Pixel type | Renders | Notes                                       |
//! |----------|--------------|------------|---------|---------------------------------------------|
//! | DMI      | v2.0         | u8         | yes     | No `/where/xsize`/`ysize`; gain/offset/nodata at root `/what`; quantity as attr on `/dataset1/data1` |
//! | SMHI     | v2.2 (PVOL)  | i16        | yes     | **Signed** scaled integers (gain=0.01, sentinels nodata=-32768/undetect=-32767); 32-bit superblock + single DEFLATE chunks — needed both the `i16` storage variant and the `hdf5-reader` v1-B-tree chunk-key fix (upstream since 0.6.1) |
//! | DWD      | v2.3         | u16        | yes     | Canonical layout; polar stere (lat_0=90, lat_ts=60); 250m grid over Germany; fine gain=0.00293, offset=-64 |
//! | OPERA    | v2.4         | f64        | yes     | Canonical layout; LAEA grid (EPSG:3035-style); already-decoded physical dBZ with `nodata=-9999000`, `undetect=-8888000` |
//!
//! "Canonical" here means the ODIM_H5 v2.4 §7.4 layout —
//! gain/offset/nodata/quantity under `/dataset<n>/data<m>/what`.
//!
//! Not currently exercised (no readily-available ODIM COMP source):
//! - FMI — open-data S3 ships only PVOL HDF5; composites are
//!   published as GeoTIFF, served by engine-geotiff
//! - Per-country OPERA contributions on cloudferro — only PVOL/SCAN
//!
//! The output is an [`OdimComposite`] containing the parsed
//! [`Crs`], a native-coordinate bbox, the timestamp, parameter
//! metadata, and the raw pixel array. The raw → physical-units
//! conversion (`raw * gain + offset`) and nodata/undetect masking
//! happen **at sample time**, not at read time, so a multi-megapixel
//! grid doesn't pay 16 bytes/cell to be carried around as
//! `Vec<Option<f64>>`.
//!
//! Phase 1 narrows the scope further than the format allows:
//! - Single dataset (`/dataset1` only), single data layer (`/data1`)
//! - Five raw pixel types: u8, u16, i16 (SMHI's signed scaled-integer
//!   PVOL), and f32/f64 pre-decoded floats — float storage is downcast
//!   to `f32` in memory (#464)
//! - No quality layers and no `how/*` attributes of a composite. A polar
//!   volume's are read by [`crate::pvol`] (#653)
//!
//! See [[project_odim_engine_plan]] for the full multi-phase plan.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use ds_core::geo::Crs;
use ds_core::model::ValuePrecision;
use ds_storage::bytes::Bytes;
use hdf5_reader::error::{Error as Hdf5Error, Result as Hdf5Result};
use hdf5_reader::storage::DynStorage;
use hdf5_reader::{
    Attribute, Dataset, Datatype, H5Type, Hdf5File, OpenOptions, SliceInfo, SliceInfoElem, Storage,
    StorageBuffer,
};
use ndarray::{Array2, ArrayD};

use crate::proj;

/// An HDF5 [`Storage`] over a whole file's fetched bytes, shared rather than
/// copied (#1261). `Hdf5File::from_bytes` copies the file into a buffer of
/// its own, twice (into a `Vec`, then into an `Arc<[u8]>`): 20–40 MB per
/// polar volume, for a metadata parse or a one-moment decode alike. This
/// storage copies only the ranges the reader asks for, as
/// [`crate::layout::SpanStorage`] does for fetched ranges: hdf5-reader 0.9
/// builds a `StorageBuffer` from an owned `Vec` only. A parse then copies
/// the metadata it reads, and a decode the chunks of the moments it decodes.
pub(crate) struct BytesStorage {
    bytes: Bytes,
    /// Bytes handed to the reader.
    #[cfg(test)]
    pub(crate) served: std::sync::atomic::AtomicU64,
}

impl BytesStorage {
    pub(crate) fn new(bytes: &Bytes) -> Arc<Self> {
        Arc::new(BytesStorage {
            bytes: bytes.clone(),
            #[cfg(test)]
            served: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

impl Storage for BytesStorage {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_range(&self, offset: u64, len: usize) -> Hdf5Result<StorageBuffer> {
        let range = usize::try_from(offset)
            .ok()
            .and_then(|start| Some(start..start.checked_add(len)?))
            .filter(|range| range.end <= self.bytes.len());
        let Some(range) = range else {
            return Err(Hdf5Error::UnexpectedEof {
                offset,
                needed: len as u64,
                available: self.len().saturating_sub(offset),
            });
        };
        #[cfg(test)]
        self.served
            .fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(StorageBuffer::from_vec(self.bytes[range].to_vec()))
    }
}

/// The options every HDF5 open in this crate starts from: no chunk cache
/// (#1316). A file is opened per decode and a decode reads each chunk once,
/// so hdf5-reader's default 64 MiB cache saved nothing and only held a
/// second copy of what was decoded until the file dropped, outside every
/// budget. `clippy.toml` disallows the opens that take the defaults.
pub(crate) fn open_options() -> OpenOptions {
    OpenOptions {
        chunk_cache_bytes: 0,
        ..OpenOptions::default()
    }
}

/// Open the HDF5 file `storage` serves, with [`open_options`].
pub(crate) fn open_storage(storage: DynStorage) -> Result<Hdf5File, ReadError> {
    Hdf5File::from_storage_with_options(storage, open_options())
        .map_err(|e| ReadError::OpenFailed(e.to_string()))
}

/// Open the HDF5 file `bytes` hold without copying it ([`BytesStorage`]).
pub(crate) fn open_bytes(bytes: &Bytes) -> Result<Hdf5File, ReadError> {
    open_storage(BytesStorage::new(bytes))
}

/// Errors from [`read_composite`].
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("failed to open HDF5 file: {0}")]
    OpenFailed(String),
    #[error("missing required ODIM group `{0}`")]
    MissingGroup(String),
    #[error("missing required ODIM attribute `{group}/{name}`")]
    MissingAttribute { group: String, name: String },
    #[error("expected `/what/object=COMP`, got `{0}`")]
    NotComposite(String),
    #[error("invalid date/time `{date} {time}`: {reason}")]
    InvalidTimestamp {
        date: String,
        time: String,
        reason: String,
    },
    #[error("PROJ string parse failed: {0}")]
    ProjParse(#[from] proj::ParseError),
    #[error("dataset `/dataset1/data1/data` has unsupported shape: expected 2D, got {0}D")]
    UnsupportedRank(usize),
    #[error(
        "dataset `/dataset1/data1/data` has unsupported pixel type (supported: u8, u16, i16, f32, f64)"
    )]
    UnsupportedPixelType,
    #[error("dataset read failed: {0}")]
    DatasetRead(String),
    /// A data array whose dataspace is larger than an ODIM grid may be
    /// ([`MAX_GRID_DIM`], [`MAX_GRID_CELLS`], [`MAX_DECODED_BYTES`]),
    /// refused before anything is decoded.
    #[error("grid too large: {0}")]
    GridTooLarge(String),
    #[error("attribute read failed: {0}")]
    AttributeRead(String),
    #[error("polar volume contains no `/datasetN` elevation sweeps")]
    NoSweeps,
    #[error("elevation sweep `{dataset}` contains no `/dataM` moment groups")]
    NoMoments { dataset: String },
}

/// Raw pixel storage. ODIM composites/volumes ship one of:
/// - `u8`  — single-byte reflectivity classes (DMI v2.0)
/// - `u16` — extended dynamic range (some EUMETNET v2.x producers, DWD v2.3)
/// - `i16` — **signed** scaled integers (SMHI PVOL: `gain=0.01`, sentinels
///   `nodata=-32768`/`undetect=-32767` — only representable as signed)
/// - `f32`/`f64` — already-decoded physical values (OPERA v2.4 ACRR/DBZH
///   ships f64)
///
/// **Float datasets are stored as `f32` regardless of the on-disk width**
/// (#464/#393): radar physical values (dBZ, mm, m/s) carry nowhere near 7
/// significant digits, and halving the element size halves the composite /
/// pixel LRU footprint — the OPERA 4400×3800 grid drops 134 → 67 MB, so a
/// 13-frame animation working set fits the default cache instead of
/// thrashing it. Sentinel comparisons account for the rounding (see
/// [`Self::sample_class`]).
///
/// For the integer variants the physical value is `raw * gain + offset`.
/// For the float variant the values are already in physical units, but
/// the gain/offset metadata is still applied for symmetry — typically
/// gain=1, offset=0, so it's a no-op.
#[derive(Debug, Clone)]
pub enum RawPixels {
    U8(Array2<u8>),
    U16(Array2<u16>),
    I16(Array2<i16>),
    F32(Array2<f32>),
}

/// The precision of every EDR range sampled from [`RawPixels`] (#1341):
/// `f32` floats, or 8- and 16-bit raws, whose levels `f32`'s 24-bit
/// significand keeps apart after `gain` and `offset`. Interpolation adds no
/// digits.
pub const VALUE_PRECISION: ValuePrecision = ValuePrecision::F32;

/// Classification of a single sampled radar pixel, distinguishing the two
/// kinds of "no value": clear air vs genuinely unmeasured. Returned by
/// [`RawPixels::sample_class`]; the volume voxel-grid sampler uses it to seal
/// an isosurface against clear air without fabricating across the cone of
/// silence (#360).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PixelClass {
    /// A real physical value (`raw * gain + offset`).
    Value(f64),
    /// In-coverage but below detection — the radar looked and saw nothing
    /// (the ODIM `undetect` sentinel). "Clear air".
    Undetect,
    /// Out-of-range index, the ODIM `nodata` sentinel, or a non-finite raw —
    /// genuinely unmeasured / outside coverage.
    Masked,
}

impl RawPixels {
    /// Shape as `(height, width)` — same ordering ndarray uses
    /// internally. The first axis is rows (y), the second is columns
    /// (x), matching HDF5's row-major layout.
    pub fn shape(&self) -> (usize, usize) {
        match self {
            RawPixels::U8(a) => a.dim(),
            RawPixels::U16(a) => a.dim(),
            RawPixels::I16(a) => a.dim(),
            RawPixels::F32(a) => a.dim(),
        }
    }

    /// Read a single pixel at `(row, col)`, returning `None` for the
    /// nodata or undetect sentinels and `Some(physical)` otherwise.
    /// `physical = raw * gain + offset`. Out-of-range indices return
    /// `None`.
    ///
    /// Both `nodata` ("outside coverage") and `undetect` ("radar
    /// looked but saw nothing") are masked here (→ `None`) — neither
    /// renders as a colored pixel. The volume voxel-grid path needs to
    /// tell them apart (to seal an isosurface against clear air without
    /// fabricating across the cone of silence), so it uses
    /// [`Self::sample_class`]; this thin wrapper preserves the
    /// raster/EDR "both masked" behaviour.
    pub fn sample(
        &self,
        row: usize,
        col: usize,
        gain: f64,
        offset: f64,
        nodata: f64,
        undetect: Option<f64>,
    ) -> Option<f64> {
        match self.sample_class(row, col, gain, offset, nodata, undetect) {
            PixelClass::Value(v) => Some(v),
            PixelClass::Undetect | PixelClass::Masked => None,
        }
    }

    /// Read a single pixel at `(row, col)`, **classifying** it as a real
    /// value, clear-air `Undetect` ("the radar looked and saw nothing"), or
    /// `Masked` (out-of-range index, the `nodata` sentinel, or a non-finite
    /// raw — i.e. genuinely unmeasured / outside coverage). `physical =
    /// raw * gain + offset`. The distinction lets a consumer fill clear air
    /// with a finite "no echo" floor while leaving unmeasured cells unknown
    /// (#360).
    pub fn sample_class(
        &self,
        row: usize,
        col: usize,
        gain: f64,
        offset: f64,
        nodata: f64,
        undetect: Option<f64>,
    ) -> PixelClass {
        let raw = match self {
            RawPixels::U8(a) => match a.get((row, col)) {
                Some(v) => *v as f64,
                None => return PixelClass::Masked,
            },
            RawPixels::U16(a) => match a.get((row, col)) {
                Some(v) => *v as f64,
                None => return PixelClass::Masked,
            },
            RawPixels::I16(a) => match a.get((row, col)) {
                Some(v) => *v as f64,
                None => return PixelClass::Masked,
            },
            RawPixels::F32(a) => match a.get((row, col)) {
                Some(v) => *v as f64,
                None => return PixelClass::Masked,
            },
        };
        // Float storage is f32 (#464): the stored raw went through an
        // f64→f32 rounding at decode time, so the declared f64 sentinels
        // must be rounded the same way or a sentinel that isn't exactly
        // representable in f32 would never match its own pixels (and leak
        // as a huge "physical" value). For f32-exact sentinels — every
        // observed producer: OPERA ±9_999_000/±8_888_000, integer codes —
        // this is a no-op. Integer variants widen exactly; no rounding.
        let (nodata, undetect) = match self {
            RawPixels::F32(_) => (nodata as f32 as f64, undetect.map(|u| u as f32 as f64)),
            _ => (nodata, undetect),
        };
        // Exact equality is intentional for nodata/undetect: ODIM
        // producers store integer sentinels (e.g. OPERA's
        // -9_999_000 / -8_888_000) that are bit-exact representable
        // in f64, and writers don't apply any FP arithmetic to them
        // before serialising. An epsilon comparison here would risk
        // either masking legitimate values (false positive) or
        // letting a near-sentinel through (false negative); stick to
        // exact == until a producer is observed shipping non-integer
        // sentinels.
        //
        // NaN-aware: some PVOL producers declare `nodata`/`undetect`
        // as NaN. A NaN raw is masked unconditionally below (a NaN
        // physical value is never meaningful radar data), and `raw ==
        // sentinel` is always false for a NaN sentinel (IEEE-754). So
        // with a NaN `undetect`, the `!u.is_nan()` guard skips the
        // undetect check entirely: a clear-air cell (which stores NaN)
        // is classified `Masked` by the raw-is-NaN guard, never
        // `Undetect`. An acceptable edge — integer undetect codes are
        // the norm; a NaN-undetect producer's clear air just won't
        // seal an isosurface (it stays open, like the cone of silence).
        if raw.is_nan() {
            return PixelClass::Masked;
        }
        if !nodata.is_nan() && raw == nodata {
            return PixelClass::Masked;
        }
        if let Some(u) = undetect {
            if !u.is_nan() && raw == u {
                return PixelClass::Undetect;
            }
        }
        PixelClass::Value(raw * gain + offset)
    }

    /// Approximate heap footprint of the backing array, in bytes — element
    /// count times element size. Byte-weights the engine's lazy-pixel LRU.
    pub fn size_bytes(&self) -> usize {
        let (h, w) = self.shape();
        let elem = match self {
            RawPixels::U8(_) => 1,
            RawPixels::U16(_) => 2,
            RawPixels::I16(_) => 2,
            RawPixels::F32(_) => 4,
        };
        h * w * elem
    }
}

/// The most cells an ODIM grid may have along one axis, in `/where`
/// (`xsize`, `ysize`, a polar sweep's `nrays`, `nbins`) or in its data
/// array's dataspace. The largest real grid, DWD's national composite, has
/// 4 800 rows; OPERA's pan-European one 4 400.
pub(crate) const MAX_GRID_DIM: u64 = 100_000;

/// The most cells one ODIM data array may hold, counted from its dataspace
/// before it is decoded. DWD's national composite holds 21.1 M (4 800 ×
/// 4 400), OPERA's 16.7 M (4 400 × 3 800); the widest polar sweep seen,
/// 0.49 M (360 × 1 355).
pub(crate) const MAX_GRID_CELLS: u64 = 100_000_000;

/// The most bytes a whole read of one ODIM data array may take: its cells
/// times its stored element size, counted from the dataspace and datatype
/// before it is decoded. OPERA's f64 composite takes 133.8 MB, DWD's u16
/// composite 42.2 MB.
pub(crate) const MAX_DECODED_BYTES: u64 = 512 * 1024 * 1024;

/// The `(rows, cols)` of the 2-D data array `ds` at `path`, from its
/// dataspace, refused ([`ReadError::GridTooLarge`]) when an axis, its
/// cells or their bytes at its stored element size exceed what an ODIM
/// grid may be. Read from the metadata alone, before anything is decoded:
/// hdf5-reader allocates a whole read from the dataspace, unwritten chunks
/// included.
pub(crate) fn grid_shape(ds: &Dataset, path: &str) -> Result<(usize, usize), ReadError> {
    let shape = ds.shape();
    let &[rows, cols] = shape else {
        return Err(ReadError::UnsupportedRank(shape.len()));
    };
    let too_large =
        |what: String| ReadError::GridTooLarge(format!("{path}: {rows}x{cols}: {what}"));
    if rows > MAX_GRID_DIM || cols > MAX_GRID_DIM {
        return Err(too_large(format!("an axis exceeds {MAX_GRID_DIM} cells")));
    }
    // At most MAX_GRID_DIM² cells, so neither product overflows.
    let cells = rows * cols;
    if cells > MAX_GRID_CELLS {
        return Err(too_large(format!("{cells} cells exceed {MAX_GRID_CELLS}")));
    }
    // A type that cannot be sized is refused by the decode's type check.
    let bytes = cells * ds.raw_element_size().map_or(1, |size| size as u64);
    if bytes > MAX_DECODED_BYTES {
        return Err(too_large(format!(
            "{bytes} bytes exceed {MAX_DECODED_BYTES}"
        )));
    }
    Ok((rows as usize, cols as usize))
}

/// Decode a 2-D ODIM pixel array into [`RawPixels`], selecting the storage
/// variant from the dataset's **actual** HDF5 datatype rather than probing
/// reader types in fallback order.
///
/// dtype inspection is load-bearing, not stylistic: a signed `i16` moment
/// (SMHI) read as `u16` has every value bit-reinterpreted (the `undetect`
/// sentinel `-32767` becomes `32769`). `hdf5-reader` 0.9 rejects that read
/// with a type mismatch — 0.6 matched on byte size alone and returned the
/// garbage — but a probe-in-fallback-order reader would still depend on the
/// crate's check. Branching on `Datatype` picks the one correct reader.
///
/// Supported ODIM element types: `u8`/`u16`/`i16` scaled integers (physical =
/// `raw * gain + offset`) and `f32`/`f64` pre-decoded physical values — both
/// float widths are stored as [`RawPixels::F32`] (f64 is downcast at decode,
/// #464). Anything else (i8, i32, …) is [`ReadError::UnsupportedPixelType`].
/// `path` only labels error messages.
///
/// The dataspace must be the `rows × cols` the metadata declares and within
/// [`grid_shape`]'s caps, both checked before anything is decoded.
pub(crate) fn read_raw_pixels_2d(
    ds: &Dataset,
    rows: usize,
    cols: usize,
    path: &str,
) -> Result<RawPixels, ReadError> {
    let shape = grid_shape(ds, path)?;
    if shape != (rows, cols) {
        return Err(ReadError::DatasetRead(format!(
            "{path}: array shape {shape:?} doesn't match metadata {rows}x{cols}"
        )));
    }

    macro_rules! read_2d {
        ($t:ty, $variant:ident) => {{
            let arr =
                read_whole::<$t>(ds).map_err(|e| ReadError::DatasetRead(format!("{path}: {e}")))?;
            RawPixels::$variant(into_2d(arr, rows, cols, path)?)
        }};
    }

    // `byte_order` is intentionally wildcarded: the typed reads apply any
    // byte-swapping internally, so the storage variant is fixed by (size, signed)
    // alone. Matching on `signed` is what's load-bearing (the size-only read in
    // hdf5-reader 0.6 would otherwise let a signed array bit-reinterpret as the
    // unsigned reader type).
    let pixels = match ds.dtype() {
        Datatype::FixedPoint {
            size: 1,
            signed: false,
            ..
        } => read_2d!(u8, U8),
        Datatype::FixedPoint {
            size: 2,
            signed: false,
            ..
        } => read_2d!(u16, U16),
        Datatype::FixedPoint {
            size: 2,
            signed: true,
            ..
        } => read_2d!(i16, I16),
        // Native f32 datasets (#393) store directly.
        Datatype::FloatingPoint { size: 4, .. } => read_2d!(f32, F32),
        // f64 datasets (OPERA v2.4) are downcast to f32 storage (#464): radar
        // physical values don't use the extra precision, and halving the
        // element size halves the composite / pixel cache footprint (OPERA
        // 4400×3800: 134 → 67 MB). Sentinel equality survives the rounding —
        // `sample_class` rounds the declared sentinels through f32 the same
        // way.
        Datatype::FloatingPoint { size: 8, .. } => {
            RawPixels::F32(read_f64_as_f32(ds, rows, cols, path)?)
        }
        // `warn!` (not `debug!`): an unsupported dtype means the data won't
        // load at all, which an operator needs to see in production — and the
        // actual dtype is the actionable detail the caller's generic
        // "unsupported pixel type" error lacks. Matches the pre-dispatch
        // probe chain, which also warned when every probe failed.
        dt => {
            tracing::warn!("ODIM unsupported pixel dtype {dt:?} at {path}");
            return Err(ReadError::UnsupportedPixelType);
        }
    };
    Ok(pixels)
}

/// Bytes per cell [`read_raw_pixels_2d`] decodes a dataset of `dtype`
/// into, read from the type alone: 1 for `u8`, 2 for `u16` and `i16`, 4 for
/// `f32` and the `f64` it narrows; 0 for a type it refuses. The PVOL
/// pre-warm floor counts it before anything is decoded (#1309).
pub(crate) fn cell_bytes(dtype: &Datatype) -> u8 {
    match dtype {
        Datatype::FixedPoint {
            size: 1,
            signed: false,
            ..
        } => 1,
        Datatype::FixedPoint { size: 2, .. } => 2,
        Datatype::FloatingPoint { size: 4 | 8, .. } => 4,
        _ => 0,
    }
}

/// The whole of `ds` as `T`. A chunked dataset is read as a full selection,
/// never with `Dataset::read_array` (#1316): on a chunked dataset of up to
/// 32 MiB, `read_array` also copies the dataset's bytes into its handle,
/// which `Hdf5File::dataset` keeps on the open file until the file drops,
/// so a batch decoding a volume's moments in one open held each of them
/// twice. The selection reads the same chunks and copies the same bytes.
/// Contiguous and compact datasets keep no copy and are read as before.
#[allow(clippy::disallowed_methods)] // read_array only where it keeps no copy
fn read_whole<T: H5Type>(ds: &Dataset) -> Hdf5Result<ArrayD<T>> {
    if ds.chunks().is_some() {
        ds.read_slice(&SliceInfo::all(ds.ndim()))
    } else {
        ds.read_array()
    }
}

/// `arr` as the `rows × cols` array the metadata declares.
fn into_2d<T>(
    arr: ArrayD<T>,
    rows: usize,
    cols: usize,
    path: &str,
) -> Result<Array2<T>, ReadError> {
    let a2 = arr
        .into_dimensionality::<ndarray::Ix2>()
        .map_err(|e| ReadError::DatasetRead(format!("{path}: reshape failed: {e}")))?;
    if a2.dim() != (rows, cols) {
        return Err(ReadError::DatasetRead(format!(
            "{path}: array shape {:?} doesn't match metadata {rows}x{cols}",
            a2.dim()
        )));
    }
    Ok(a2)
}

/// An f64 dataset as f32 (#464), each value narrowed `as f32` as the
/// whole-array read did. A chunked one is read one row of chunks at a time
/// (#1316): each chunk is still decompressed once, but the whole dataset
/// never exists at f64. OPERA's 4400 × 3800 composite reads 760-row bands
/// of 23 MB instead of a 134 MB f64 array next to its 67 MB result.
fn read_f64_as_f32(
    ds: &Dataset,
    rows: usize,
    cols: usize,
    path: &str,
) -> Result<Array2<f32>, ReadError> {
    let read_failed = |e: Hdf5Error| ReadError::DatasetRead(format!("{path}: {e}"));
    let band = match ds.chunks().as_deref() {
        Some(&[chunk_rows, _]) => (chunk_rows as usize).max(1),
        _ => {
            let arr = read_whole::<f64>(ds).map_err(read_failed)?;
            return Ok(into_2d(arr, rows, cols, path)?.mapv(|v| v as f32));
        }
    };
    if ds.shape() != [rows as u64, cols as u64] {
        return Err(ReadError::DatasetRead(format!(
            "{path}: array shape {:?} doesn't match metadata {rows}x{cols}",
            ds.shape()
        )));
    }
    let mut values = Vec::new();
    rows.checked_mul(cols)
        .and_then(|len| values.try_reserve_exact(len).ok())
        .ok_or_else(|| ReadError::DatasetRead(format!("{path}: {rows}x{cols} does not fit")))?;
    for start in (0..rows).step_by(band) {
        let end = rows.min(start.saturating_add(band));
        let selection = SliceInfo {
            selections: vec![
                SliceInfoElem::Slice {
                    start: start as u64,
                    end: end as u64,
                    step: 1,
                },
                SliceInfoElem::Slice {
                    start: 0,
                    end: cols as u64,
                    step: 1,
                },
            ],
        };
        let part = ds.read_slice::<f64>(&selection).map_err(read_failed)?;
        values.extend(part.iter().map(|&v| v as f32));
    }
    Array2::from_shape_vec((rows, cols), values)
        .map_err(|e| ReadError::DatasetRead(format!("{path}: reshape failed: {e}")))
}

/// A parsed ODIM composite ready for sampling. Carries the raw
/// pixel array plus everything needed to map `(world_x, world_y)`
/// in the native CRS to a pixel index and decode the raw value.
#[derive(Debug, Clone)]
pub struct OdimComposite {
    /// Native projection parsed from `/where/projdef`.
    pub crs: Crs,
    /// The EPSG code the projdef states ([`proj::stated_epsg`]): the
    /// registered ellipsoid with exactly the registered parameters.
    pub crs_epsg: Option<u32>,
    /// Grid width (number of columns).
    pub xsize: u32,
    /// Grid height (number of rows).
    pub ysize: u32,
    /// Native-CRS bbox `[west, south, east, north]` of the grid's
    /// outer pixel boundaries (not pixel centres). For projected
    /// CRSes this is in metres; for `Wgs84` it's in degrees.
    pub bbox: [f64; 4],
    /// WGS84 bounding box `[west, south, east, north]` — the
    /// envelope of the grid in lon/lat, computed by sampling points
    /// along every edge of `bbox` and inverse-projecting them.
    ///
    /// **Not** the file's raw `LL`/`UR` corner attributes: for a
    /// projected grid (LAEA, stereographic, …) the grid is a
    /// quadrilateral that bows in lon/lat, so its true lon/lat
    /// extent is wider than the LL→UR diagonal. OPERA's LAEA grid,
    /// for instance, reaches ~29° further west at its `UL` corner
    /// than at `LL`. Edge sampling captures that: the shared grid extent
    /// every gridded engine takes, `ds_core::geo::grid_extent`.
    ///
    /// A grid crossing the antimeridian has `west > east` (#180).
    pub wgs84_bbox: [f64; 4],
    /// Nominal acquisition time (UTC), parsed from
    /// `/what/date` + `/what/time`.
    pub time: DateTime<Utc>,
    /// Quantity name from `/dataset1/what/quantity` (e.g. `"DBZH"`).
    pub quantity: String,
    /// Linear scale factor: `physical = raw * gain + offset`.
    pub gain: f64,
    /// Linear offset.
    pub offset: f64,
    /// Raw value indicating "no data" / out-of-coverage pixel.
    pub nodata: f64,
    /// Optional raw value indicating "no echo detected" — distinct
    /// from `nodata` (which means the radar didn't look). ODIM v2.4
    /// §7.4.2 makes this mandatory; older producers may omit it.
    pub undetect: Option<f64>,
    /// The raw 2D pixel array, indexed `[row, col]` (i.e.
    /// `[y_from_top, x_from_left]`). Most ODIM producers ship rows
    /// north-to-south; callers must read `/where/UR_lat` >
    /// `/where/LL_lat` and act accordingly. We don't flip here
    /// because flipping a 2000×2000 u16 array is wasteful when
    /// callers can flip indices for free.
    pub pixels: RawPixels,
}

impl OdimComposite {
    /// Approximate heap footprint of the decoded composite, in bytes —
    /// dominated by the raw pixel array. Byte-weights the process-global
    /// composite LRU cache (#212).
    pub fn size_bytes(&self) -> usize {
        self.pixels.size_bytes()
    }
}

/// The WGS84 envelope `[west, south, east, north]` of a native-CRS `bbox`
/// `[west, south, east, north]`: the shared grid extent,
/// [`ds_core::geo::grid_extent`], which every gridded engine takes
/// (#1194). It samples every edge and inverse-projects each point,
/// capturing the bow of a projected grid in lon/lat. Longitude is
/// antimeridian-aware (#180): a grid crossing ±180° reports its narrow
/// extent as `west > east` (the `Bbox` convention), not a near-global
/// `min`/`max` of mixed-sign longitudes, and never a longitude past ±180°.
/// A grid containing a pole spans every longitude and reaches that pole's
/// latitude.
///
/// If every reprojection failed (a pathological CRS), a conservative
/// global extent. Returning the native `bbox` here would be a
/// unit-confusion bug: for a projected CRS it is in metres, and the caller
/// expects WGS84 degrees. `[-180, -90, 180, 90]` is over-broad but at
/// least dimensionally valid. (Unreachable for any real grid —
/// `Crs::Wgs84::inverse` is the identity and projected inverses succeed
/// near the grid.)
fn wgs84_envelope(crs: &Crs, bbox: [f64; 4]) -> [f64; 4] {
    let [w, s, e, n] = ds_core::geo::grid_extent(crs, bbox);
    if s > n {
        return [-180.0, -90.0, 180.0, 90.0];
    }
    [w, s, e, n]
}

/// Parse an ODIM_H5 composite from its fetched bytes, opened without a
/// copy ([`open_bytes`]). The whole file must fit in memory — typical COMP
/// files are 2–20 MB, which is fine.
pub fn read_composite(bytes: &Bytes) -> Result<OdimComposite, ReadError> {
    let file = open_bytes(bytes)?;

    // Closure-based helpers — `Group` isn't pub-exported by
    // `hdf5-reader 0.1.4` so we can't take a `&Group` by name. Each
    // helper takes a path-prefix used in error messages and an
    // `Attribute` already resolved from the calling site.
    let fetch_attr = |group_path: &str, name: &str| -> Result<Attribute, ReadError> {
        let grp = file
            .group(group_path)
            .map_err(|_| ReadError::MissingGroup(group_path.to_string()))?;
        grp.attribute(name)
            .map_err(|_| ReadError::MissingAttribute {
                group: group_path.to_string(),
                name: name.to_string(),
            })
    };
    let read_string_attr = |group_path: &str, name: &str| -> Result<String, ReadError> {
        let attr = fetch_attr(group_path, name)?;
        attr.read_string()
            .map_err(|e| ReadError::AttributeRead(format!("{group_path}/{name}: {e}")))
    };
    let read_f64_attr = |group_path: &str, name: &str| -> Result<f64, ReadError> {
        let attr = fetch_attr(group_path, name)?;
        attr.read_as_f64()
            .map_err(|e| ReadError::AttributeRead(format!("{group_path}/{name}: {e}")))
    };

    // Conventions: ODIM_H5/V2_0, V2_1, V2_2, V2_3, V2_4 etc. Currently
    // logged for diagnostics only — the structural variations between
    // versions are handled below via per-attribute fallbacks rather
    // than version-gated branches.
    let conventions = read_string_attr("/", "Conventions").ok();
    if let Some(ref c) = conventions {
        tracing::debug!("ODIM file conventions: {}", c);
    }

    // /what — object kind + timestamp.
    let object = read_string_attr("/what", "object")?;
    if object.trim_end_matches('\0').trim() != "COMP" {
        return Err(ReadError::NotComposite(object));
    }
    let date = read_string_attr("/what", "date")?;
    let time_str = read_string_attr("/what", "time")?;
    let time = parse_odim_timestamp(&date, &time_str)?;

    // /where — projection + grid extents. We need the UL corner as
    // the anchor for the native `bbox` (built further down). ODIM
    // v2.4 §6.1.2 makes all four corner pairs mandatory, but some
    // older producers ship only LL+UR for the axis-aligned
    // lon/lat case; for those (`Crs::Wgs84` only) synthesise UL as
    // `(LL_lon, UR_lat)`. On a projected grid that synthesis is
    // wrong — the UL corner's lon/lat differs materially from LL's
    // because the projection bows the parallels — so refuse it and
    // fail loudly rather than anchor the bbox at a corrupt point.
    let projdef = read_string_attr("/where", "projdef")?;
    let crs = proj::parse(&projdef)?;
    let ul_lon = match read_f64_attr("/where", "UL_lon") {
        Ok(v) => v,
        Err(_) if matches!(crs, Crs::Wgs84) => read_f64_attr("/where", "LL_lon")?,
        Err(_) => {
            return Err(ReadError::MissingAttribute {
                group: "/where".into(),
                name: "UL_lon (mandatory on projected grids)".into(),
            });
        }
    };
    let ul_lat = match read_f64_attr("/where", "UL_lat") {
        Ok(v) => v,
        Err(_) if matches!(crs, Crs::Wgs84) => read_f64_attr("/where", "UR_lat")?,
        Err(_) => {
            return Err(ReadError::MissingAttribute {
                group: "/where".into(),
                name: "UL_lat (mandatory on projected grids)".into(),
            });
        }
    };

    // /dataset1/data1/data — its shape, from the dataspace, within what an
    // ODIM grid may be ([`grid_shape`]: checked here, before anything is
    // decoded). We re-open the dataset for the pixel-array read below; the
    // cost is negligible.
    let ds = file
        .dataset("/dataset1/data1/data")
        .map_err(|_| ReadError::MissingGroup("/dataset1/data1/data".into()))?;
    let (rows, cols) = grid_shape(&ds, "/dataset1/data1/data")?;

    // `/where/xsize`/`ysize`, when present (SMHI v2.2 ships them; DMI
    // v2.0 doesn't), must state the data array's shape. The bbox is built
    // from them and the samplers index the array, so a file where they
    // disagree (a transposed array, a negative, NaN or out-of-range size)
    // would draw at a wrong extent: refuse it rather than render it.
    let grid_dim = |name: &str, cells: usize| -> Result<u32, ReadError> {
        match read_f64_attr("/where", name) {
            // `cells` is at most MAX_GRID_DIM, so both conversions are exact.
            Ok(v) if v == cells as f64 => Ok(cells as u32),
            Ok(v) => Err(ReadError::DatasetRead(format!(
                "/where/{name} = {v} doesn't match the data array's {cells}"
            ))),
            Err(_) => Ok(cells as u32),
        }
    };
    let xsize = grid_dim("xsize", cols)?;
    let ysize = grid_dim("ysize", rows)?;

    // Native bbox: build from `/where/xscale` + `/where/yscale` +
    // xsize/ysize (definitional grid dimensions in projected metres,
    // per ODIM v2.4 §6.1.2) anchored at the UL corner projected with
    // our forward function. This is **far more robust** than taking
    // the envelope of all four projected corners:
    //
    //   - Our `Crs::Stereographic` and the producer's projection
    //     may not numerically agree at the edges of the grid even
    //     when both implement the same EPSG formulation on the same
    //     figure (corner attributes rounded to a few decimals, plus
    //     implementation details). The envelope of all four
    //     forward-projected corners thus picks up those errors and
    //     ends up off-axis or off-size; under that bbox most output
    //     samples miss the actual data.
    //
    //   - With xscale/yscale + anchor, the grid width/height is
    //     definitionally correct (= xsize·xscale, ysize·yscale)
    //     regardless of our projection's accuracy. Only the absolute
    //     position is biased — and that bias is invisible to the
    //     sampler because the same forward function projects both
    //     the anchor and per-pixel queries.
    //
    // xscale/yscale are mandatory in ODIM v2.x §6.1.2 for image
    // objects, so this path is reliable across producers.
    //
    // Validate finite + strictly positive: a zero, negative, or NaN
    // scale propagates silently into `src_dx`/`src_dy` in
    // `get_raster_tile`, where it produces an all-transparent tile
    // (every sample maps outside the grid) with no error — a
    // confusing failure mode. Reject at read time instead.
    let read_scale = |name: &str| -> Result<f64, ReadError> {
        let v = read_f64_attr("/where", name)?;
        if v.is_finite() && v > 0.0 {
            Ok(v)
        } else {
            Err(ReadError::DatasetRead(format!(
                "/where/{name} is not a finite positive f64: {v}"
            )))
        }
    };
    let xscale = read_scale("xscale")?;
    let yscale = read_scale("yscale")?;
    let (ul_x, ul_y) = crs.forward(ul_lon, ul_lat);
    let bbox = [
        ul_x,
        ul_y - ysize as f64 * yscale,
        ul_x + xsize as f64 * xscale,
        ul_y,
    ];
    tracing::debug!(
        "ODIM native bbox via UL+scale: {:?} ({}x{} pixels at {}x{} m/px)",
        bbox,
        xsize,
        ysize,
        xscale,
        yscale
    );

    // WGS84 envelope: sample every edge of the native `bbox` and
    // inverse-project. The LL→UR diagonal alone under-reports a
    // projected grid's lon/lat extent (see `wgs84_bbox` docs).
    let wgs84_bbox = wgs84_envelope(&crs, bbox);
    tracing::debug!("ODIM WGS84 envelope: {:?}", wgs84_bbox);

    // gain/offset/nodata/quantity location varies by producer:
    // - Earlier producers:           /dataset1/what/{...}          (some EUMETNET v2.x files)
    // - Canonical (ODIM v2.4 §7.4):  /dataset1/data1/what/{...}    (DWD v2.3, OPERA v2.4)
    // - DMI variant (v2.0):          /what/{gain,offset,nodata}    at the file root,
    //                                with `quantity` as an attribute on /dataset1/data1
    //                                (or `/what/product` as last resort)
    //
    // Order rationale: canonical path (`/dataset1/data1/what`,
    // ODIM v2.4 §7.4) wins over the older `/dataset1/what` form in
    // a hybrid file that ships both — a writer populating the
    // canonical location is the authoritative source, and tolerating
    // the older path is just a backwards-compat fallback.
    let what_paths = ["/dataset1/data1/what", "/dataset1/what", "/what"];
    let read_first_f64 = |name: &str| -> Result<f64, ReadError> {
        for p in &what_paths {
            if let Ok(v) = read_f64_attr(p, name) {
                return Ok(v);
            }
        }
        Err(ReadError::MissingAttribute {
            group: what_paths.join(" | "),
            name: name.to_string(),
        })
    };
    let gain = read_first_f64("gain")?;
    let offset = read_first_f64("offset")?;
    let nodata = read_first_f64("nodata")?;
    let undetect = read_first_f64("undetect").ok();

    // Quantity has one extra fallback (DMI puts it as an attribute on
    // the `/dataset1/data1` data group itself, not in a what subgroup).
    let quantity = read_string_attr("/dataset1/data1/what", "quantity")
        .or_else(|_| read_string_attr("/dataset1/what", "quantity"))
        .or_else(|_| read_string_attr("/dataset1/data1", "quantity"))
        .or_else(|_| read_string_attr("/what", "product"))
        .map_err(|_| ReadError::MissingAttribute {
            group: "/dataset1/data1/what | /dataset1/what | /dataset1/data1 | /what".into(),
            name: "quantity".into(),
        })?;

    // Decode the raw pixel array, selecting the storage type from the
    // dataset's actual HDF5 datatype: u8 (DMI v2.0), u16 (DWD v2.3), i16
    // (SMHI — signed scaled integers), or f64 (OPERA v2.4 — pre-decoded
    // physical values). See [`read_raw_pixels_2d`] for why dtype inspection
    // (not type-probing) is required.
    let pixels = read_raw_pixels_2d(&ds, rows, cols, "/dataset1/data1/data")?;

    Ok(OdimComposite {
        crs,
        xsize,
        ysize,
        bbox,
        wgs84_bbox,
        time,
        quantity,
        gain,
        offset,
        nodata,
        undetect,
        pixels,
        crs_epsg: proj::stated_epsg(&projdef),
    })
}

/// Combine ODIM's split `/what/date` (`YYYYMMDD`) and `/what/time`
/// (`HHMMSS`) into a UTC timestamp. ODIM v2.x assumes UTC for both
/// fields — there is no timezone attribute.
fn parse_odim_timestamp(date: &str, time: &str) -> Result<DateTime<Utc>, ReadError> {
    // HDF5 fixed-length string attributes are commonly NUL-padded
    // up to the declared length, so a trailing `\0` is normal and
    // must be stripped before chrono parsing rejects it as
    // "trailing input".
    let date = date.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let time = time.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let parsed_date =
        NaiveDate::parse_from_str(date, "%Y%m%d").map_err(|e| ReadError::InvalidTimestamp {
            date: date.into(),
            time: time.into(),
            reason: format!("date: {e}"),
        })?;
    let parsed_time =
        NaiveTime::parse_from_str(time, "%H%M%S").map_err(|e| ReadError::InvalidTimestamp {
            date: date.into(),
            time: time.into(),
            reason: format!("time: {e}"),
        })?;
    Ok(parsed_date.and_time(parsed_time).and_utc())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `wgs84_envelope` must capture the lon/lat bow of a projected
    /// grid, not the LL→UR corner diagonal — and not even just the
    /// four-corner envelope. Regression for the OPERA LAEA case:
    ///
    /// - the grid's `UL` corner reaches ~39.5° W while `LL` is only
    ///   at ~10.4° W, so an LL→UR diagonal under-reports the west
    ///   edge by ~29°;
    /// - the grid's *top edge* bows to ~73.9° N — ~6° past both the
    ///   `UL` (67.0°) and `UR` (67.6°) corners — so even a
    ///   four-corner envelope under-reports the north edge.
    ///   Per-edge sampling is what catches this.
    ///
    /// Inputs reproduce the real OPERA composite:
    ///   projdef `+proj=laea +lat_0=55 +lon_0=10 +x_0=1950000
    ///            +y_0=-2100000 +ellps=WGS84`
    ///   grid    3800×4400 at 1000 m, UL anchored at the projected
    ///           origin → native bbox `[0, -4.4e6, 3.8e6, 0]` m.
    /// Verified against a live server: envelope ≈
    ///   `[-39.536, 31.746, 57.812, 73.922]`.
    #[test]
    fn wgs84_envelope_captures_laea_trapezoid() {
        let crs = Crs::LambertAzimuthalEqualArea {
            lat0: 55.0_f64.to_radians(),
            lon0: 10.0_f64.to_radians(),
            false_e: 1_950_000.0,
            false_n: -2_100_000.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        };
        let native_bbox = [0.0, -4_400_000.0, 3_800_000.0, 0.0];
        let [w, s, e, n] = wgs84_envelope(&crs, native_bbox);

        assert!(
            w < e && s < n,
            "envelope must be well-formed: {w},{s},{e},{n}"
        );
        // The LL→UR shortcut would report west ≈ -10.4 (LL_lon); the
        // true western reach is the UL corner near -39.5° W.
        assert!(
            (-41.0..-38.0).contains(&w),
            "west should reach the UL corner (~-39.5°), got {w}"
        );
        assert!(
            (56.0..60.0).contains(&e),
            "east should reach the UR corner (~57.8°), got {e}"
        );
        assert!(
            (30.0..33.0).contains(&s),
            "south should sit near the LL/LR edge (~31.7°), got {s}"
        );
        // The corner shortcut (or a four-corner envelope) would
        // report north ≈ 67.6° (UR_lat); edge sampling finds the
        // top edge's ~73.9° bow.
        assert!(
            n > 72.0,
            "north should capture the top-edge bow (~73.9°), got {n}"
        );
    }

    /// For a `Wgs84` (axis-aligned lon/lat) grid the envelope is just
    /// the native bbox — `Crs::Wgs84::inverse` is the identity, so no
    /// distortion is introduced.
    #[test]
    fn wgs84_envelope_is_identity_for_wgs84_grid() {
        let bbox = [10.0, 50.0, 25.0, 60.0];
        let env = wgs84_envelope(&Crs::Wgs84, bbox);
        for (got, want) in env.iter().zip(bbox.iter()) {
            assert!((got - want).abs() < 1e-9, "got {env:?}, want {bbox:?}");
        }
    }

    /// Asserts an envelope matches a PROJ reference to 1e-6°.
    fn assert_envelope(got: [f64; 4], want: [f64; 4]) {
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-6, "got {got:?}, want {want:?}");
        }
    }

    /// A grid clear of the antimeridian keeps the plain edge
    /// `min`/`max` (#180): OPERA's west and east are its UL and UR
    /// corners. Reference: `cs2cs +proj=laea +lat_0=55 +lon_0=10
    /// +x_0=1950000 +y_0=-2100000 +ellps=WGS84 +to +proj=longlat
    /// +ellps=WGS84` of `0 0` (UL) and `3800000 0` (UR).
    #[test]
    fn wgs84_envelope_of_a_normal_grid_spans_its_corners() {
        let crs =
            proj::parse("+proj=laea +lat_0=55 +lon_0=10 +x_0=1950000 +y_0=-2100000 +ellps=WGS84")
                .unwrap();
        let [w, _, e, _] = wgs84_envelope(&crs, [0.0, -4_400_000.0, 3_800_000.0, 0.0]);
        assert!((w - -39.535_786_412_5).abs() < 1e-6, "west {w}");
        assert!((e - 57.811_964_750_1).abs() < 1e-6, "east {e}");
    }

    /// #180: a grid straddling ±180° reports its narrow extent as
    /// `west > east`, never a longitude past 180°. This LAEA grid is
    /// centred on Fiji (`lon_0=178`), so its inverse runs on to
    /// ~181.9°E. Reference: `cs2cs +proj=laea +lat_0=-18 +lon_0=178
    /// +ellps=WGS84 +to +proj=longlat +ellps=WGS84` of the SW corner
    /// (west), the SE corner (east), the bottom-edge midpoint (south)
    /// and the NW corner (north).
    #[test]
    fn wgs84_envelope_of_a_grid_centred_on_the_antimeridian_crosses_it() {
        let crs =
            proj::parse("+proj=laea +lat_0=-18 +lon_0=178 +x_0=0 +y_0=0 +ellps=WGS84").unwrap();
        let env = wgs84_envelope(&crs, [-400_000.0, -400_000.0, 400_000.0, 400_000.0]);
        assert_envelope(
            env,
            [
                174.138_829_357_9,
                -21.613_972_286_2,
                -178.138_829_357_9,
                -14.350_642_887_3,
            ],
        );
    }

    /// #180: a polar-stereographic grid over the Bering Strait, where
    /// the inverse's longitudes wrap at ±180° mid-grid. The plain
    /// `min`/`max` of those mixed-sign longitudes was a near-global
    /// ~-179°..180° box, the wrong way round. Reference: `cs2cs +proj=stere
    /// +lat_0=90 +lon_0=0 +lat_ts=60 +ellps=WGS84 +to +proj=longlat
    /// +ellps=WGS84` of the bottom-right corner (west), bottom-left
    /// corner (east), a top corner (south) and the bottom-edge
    /// midpoint (north).
    #[test]
    fn wgs84_envelope_of_a_grid_with_wrapped_longitudes_crosses_the_antimeridian() {
        let crs = proj::parse("+proj=stere +lat_0=90 +lon_0=0 +lat_ts=60 +ellps=WGS84").unwrap();
        let env = wgs84_envelope(&crs, [-300_000.0, 2_350_000.0, 300_000.0, 2_950_000.0]);
        assert_envelope(
            env,
            [
                172.724_995_042_1,
                62.090_965_712_6,
                -172.724_995_042_1,
                67.724_695_454_7,
            ],
        );
    }

    /// A grid around a pole spans every longitude and reaches the
    /// pole, which no edge sample does (the edges peak at ~85.2°N).
    /// South is a corner: `cs2cs +proj=stere +lat_0=90 +lon_0=0
    /// +lat_ts=60 +ellps=WGS84 +to +proj=longlat +ellps=WGS84` of
    /// `-500000 -500000`.
    #[test]
    fn wgs84_envelope_of_a_grid_around_the_pole_spans_every_longitude() {
        let crs = proj::parse("+proj=stere +lat_0=90 +lon_0=0 +lat_ts=60 +ellps=WGS84").unwrap();
        let env = wgs84_envelope(&crs, [-500_000.0, -500_000.0, 500_000.0, 500_000.0]);
        assert_envelope(env, [-180.0, 83.222_724_961_6, 180.0, 90.0]);
    }

    /// Lon/lat grids: one past 180° is wrapped into a crossing box, a
    /// global one stays global.
    #[test]
    fn wgs84_envelope_of_lon_lat_grids_across_the_antimeridian() {
        assert_eq!(
            wgs84_envelope(&Crs::Wgs84, [170.0, -20.0, 190.0, -10.0]),
            [170.0, -20.0, -170.0, -10.0]
        );
        assert_eq!(
            wgs84_envelope(&Crs::Wgs84, [-180.0, -90.0, 180.0, 90.0]),
            [-180.0, -90.0, 180.0, 90.0]
        );
    }

    /// Date+time parsing accepts the canonical ODIM format.
    #[test]
    fn parses_canonical_odim_timestamp() {
        let ts = parse_odim_timestamp("20250714", "153000").unwrap();
        assert_eq!(ts.to_rfc3339(), "2025-07-14T15:30:00+00:00");
    }

    /// Whitespace around the date/time strings is common in HDF5
    /// fixed-length string attributes (padded to declared length).
    /// The parser must tolerate it.
    #[test]
    fn timestamp_parsing_trims_whitespace() {
        let ts = parse_odim_timestamp(" 20250714 ", " 153000\0").unwrap();
        assert_eq!(ts.to_rfc3339(), "2025-07-14T15:30:00+00:00");
    }

    /// Malformed dates surface as a structured error rather than
    /// silently becoming epoch or a default.
    #[test]
    fn malformed_date_is_an_error() {
        let err = parse_odim_timestamp("2025/07/14", "153000").unwrap_err();
        match err {
            ReadError::InvalidTimestamp { date, .. } => assert_eq!(date, "2025/07/14"),
            other => panic!("expected InvalidTimestamp, got {other:?}"),
        }
    }

    /// `RawPixels::sample` returns `None` for the nodata sentinel
    /// and applies `gain * raw + offset` to every other value. This
    /// is the only place gain/offset are applied — pinning it
    /// catches off-by-one in the conversion order (a common bug).
    #[test]
    fn raw_pixels_sample_applies_gain_offset_and_masks_nodata() {
        let arr = Array2::from_shape_vec((2, 2), vec![0u8, 64, 128, 255]).unwrap();
        let px = RawPixels::U8(arr);

        // Real radar fixture: gain=0.5, offset=-32 → reflectivity
        // class 0 maps to -32 dBZ, class 255 is the nodata sentinel.
        assert_eq!(px.sample(0, 0, 0.5, -32.0, 255.0, None), Some(-32.0));
        assert_eq!(px.sample(0, 1, 0.5, -32.0, 255.0, None), Some(0.0));
        assert_eq!(px.sample(1, 0, 0.5, -32.0, 255.0, None), Some(32.0));
        assert_eq!(px.sample(1, 1, 0.5, -32.0, 255.0, None), None);
    }

    /// The same sample logic must work for u16 grids — different
    /// dtype, same arithmetic.
    #[test]
    fn raw_pixels_sample_handles_u16() {
        let arr = Array2::from_shape_vec((1, 3), vec![0u16, 10_000, 65_535]).unwrap();
        let px = RawPixels::U16(arr);

        assert_eq!(px.sample(0, 0, 0.01, 0.0, 65_535.0, None), Some(0.0));
        assert!((px.sample(0, 1, 0.01, 0.0, 65_535.0, None).unwrap() - 100.0).abs() < 1e-9);
        assert_eq!(px.sample(0, 2, 0.01, 0.0, 65_535.0, None), None);
    }

    /// OPERA v2.4 ships pre-decoded f64 pixels with nodata=-9999000
    /// and undetect=-8888000 — stored as f32 (#464). Both sentinels must
    /// mask to None; real values fall through unchanged (gain=1, offset=0).
    #[test]
    fn raw_pixels_sample_handles_float_with_undetect() {
        let arr =
            Array2::from_shape_vec((1, 4), vec![5.0_f32, 25.0, -9999000.0, -8888000.0]).unwrap();
        let px = RawPixels::F32(arr);

        // OPERA's real config: gain=1, offset=0
        assert_eq!(
            px.sample(0, 0, 1.0, 0.0, -9999000.0, Some(-8888000.0)),
            Some(5.0)
        );
        assert_eq!(
            px.sample(0, 1, 1.0, 0.0, -9999000.0, Some(-8888000.0)),
            Some(25.0)
        );
        assert_eq!(
            px.sample(0, 2, 1.0, 0.0, -9999000.0, Some(-8888000.0)),
            None,
            "nodata sentinel must mask"
        );
        assert_eq!(
            px.sample(0, 3, 1.0, 0.0, -9999000.0, Some(-8888000.0)),
            None,
            "undetect sentinel must mask"
        );
    }

    /// `sample_class` keeps the value/undetect/nodata distinction that `sample`
    /// flattens (#360): a real value, clear-air `Undetect`, and genuinely
    /// unmeasured `Masked` (nodata sentinel + out-of-range index) are separate.
    #[test]
    fn raw_pixels_sample_class_distinguishes_undetect_from_nodata() {
        // [value, value, nodata, undetect]
        let arr =
            Array2::from_shape_vec((1, 4), vec![5.0_f32, 25.0, -9999000.0, -8888000.0]).unwrap();
        let px = RawPixels::F32(arr);
        let nodata = -9999000.0;
        let undetect = Some(-8888000.0);

        assert_eq!(
            px.sample_class(0, 0, 1.0, 0.0, nodata, undetect),
            PixelClass::Value(5.0)
        );
        assert_eq!(
            px.sample_class(0, 2, 1.0, 0.0, nodata, undetect),
            PixelClass::Masked,
            "nodata → Masked (genuinely unmeasured)"
        );
        assert_eq!(
            px.sample_class(0, 3, 1.0, 0.0, nodata, undetect),
            PixelClass::Undetect,
            "undetect → Undetect (clear air)"
        );
        // Out-of-range index is Masked, not Undetect.
        assert_eq!(
            px.sample_class(0, 99, 1.0, 0.0, nodata, undetect),
            PixelClass::Masked
        );
        // A NaN raw is Masked regardless of sentinels.
        let nanpx = RawPixels::F32(Array2::from_shape_vec((1, 1), vec![f32::NAN]).unwrap());
        assert_eq!(
            nanpx.sample_class(0, 0, 1.0, 0.0, nodata, undetect),
            PixelClass::Masked
        );
        // And `sample` still flattens Undetect + Masked to None (unchanged).
        assert_eq!(px.sample(0, 3, 1.0, 0.0, nodata, undetect), None);
        assert_eq!(px.sample(0, 2, 1.0, 0.0, nodata, undetect), None);
    }

    /// f32 storage rounds the pixels at decode time (#464), so a declared
    /// f64 sentinel that is NOT exactly representable in f32 must be rounded
    /// the same way before comparison — otherwise a nodata pixel would leak
    /// through as a huge "physical" value. No observed producer ships such a
    /// sentinel; this pins the guard that makes the downcast safe anyway.
    #[test]
    fn raw_pixels_f32_masks_non_representable_sentinel() {
        // -9_999_000.1 is not f32-exact; on disk the f64 pixel equals the
        // f64 sentinel, and both round to the same f32.
        let sentinel = -9_999_000.1_f64;
        let arr = Array2::from_shape_vec((1, 2), vec![sentinel as f32, 25.0]).unwrap();
        let px = RawPixels::F32(arr);

        assert_eq!(
            px.sample(0, 0, 1.0, 0.0, sentinel, None),
            None,
            "non-f32-exact nodata sentinel must still mask its own pixels"
        );
        assert_eq!(px.sample(0, 1, 1.0, 0.0, sentinel, None), Some(25.0));
    }

    /// #393: a composite stored as float32 decodes into [`RawPixels::F32`]
    /// from its HDF5 type, in rows of north to south, its edge chunks
    /// included. Both sentinels mask: `nodata` is an f64 no f32 holds.
    /// From `testdata/make_odim_f32_composite.py`.
    #[test]
    fn a_float32_composite_decodes_as_stored() {
        const FILE: &[u8] = include_bytes!("../../../testdata/odim-f32-composite.h5");
        let composite = read_composite(&Bytes::from_static(FILE)).unwrap();
        assert_eq!((composite.xsize, composite.ysize), (7, 5));
        assert_eq!(composite.bbox, [20.0, 60.0, 23.5, 62.5]);
        assert_eq!(composite.quantity, "DBZH");
        assert_ne!(f64::from(composite.nodata as f32), composite.nodata);

        let RawPixels::F32(stored) = &composite.pixels else {
            panic!("not float32: {:?}", composite.pixels);
        };
        assert_eq!(stored.dim(), (5, 7));
        let class = |row, col| {
            composite.pixels.sample_class(
                row,
                col,
                composite.gain,
                composite.offset,
                composite.nodata,
                composite.undetect,
            )
        };
        for row in 0..5 {
            for col in 0..7 {
                let expected = match (row, col) {
                    (0, 0) => PixelClass::Masked,
                    (4, 6) => PixelClass::Undetect,
                    _ => PixelClass::Value(f64::from((row * 7 + col) as f32 * 0.3 - 10.0)),
                };
                assert_eq!(class(row, col), expected, "row {row}, column {col}");
            }
        }
    }

    /// The decode before #1316: `read_array`, f64 narrowed afterwards.
    #[allow(clippy::disallowed_methods)]
    fn read_array_pixels(file: &Hdf5File, path: &str) -> RawPixels {
        let ds = file.dataset(path).unwrap();
        fn two_d<T>(arr: ArrayD<T>) -> Array2<T> {
            arr.into_dimensionality().unwrap()
        }
        match ds.dtype() {
            Datatype::FixedPoint {
                size: 1,
                signed: false,
                ..
            } => RawPixels::U8(two_d(ds.read_array().unwrap())),
            Datatype::FixedPoint {
                size: 2,
                signed: false,
                ..
            } => RawPixels::U16(two_d(ds.read_array().unwrap())),
            Datatype::FixedPoint {
                size: 2,
                signed: true,
                ..
            } => RawPixels::I16(two_d(ds.read_array().unwrap())),
            Datatype::FloatingPoint { size: 4, .. } => {
                RawPixels::F32(two_d(ds.read_array().unwrap()))
            }
            Datatype::FloatingPoint { size: 8, .. } => {
                RawPixels::F32(two_d(ds.read_array::<f64>().unwrap()).mapv(|v| v as f32))
            }
            dt => panic!("{path}: {dt:?}"),
        }
    }

    /// #1316: composites and volume batches decode bit for bit as
    /// `read_array` did, f64 OPERA bands and edge chunks included: the
    /// committed composites (DMI's, and the float32 one of #393, both
    /// chunked) and volume (contiguous), and the first file of each uncommitted radar fixture directory when present.
    #[test]
    fn decodes_as_read_array_did() {
        use crate::layout::tests::same_pixels;
        use crate::pvol::{read_moments_pixels, read_polar_volume};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata");
        let first_h5 = |dir: &str| {
            let mut paths: Vec<_> = std::fs::read_dir(root.join(dir))
                .ok()?
                .filter_map(|e| Some(e.ok()?.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "h5"))
                .collect();
            paths.sort();
            paths.into_iter().next()
        };
        let read = |path: std::path::PathBuf| Bytes::from(std::fs::read(path).unwrap());

        let mut composites = vec![
            root.join("odim-dmi-fixture.h5"),
            root.join("odim-f32-composite.h5"),
        ];
        composites.extend(
            ["radar-opera", "radar-dwd", "radar-dmi", "radar-smhi"]
                .into_iter()
                .filter_map(first_h5),
        );
        for path in composites {
            let bytes = read(path.clone());
            let decoded = read_composite(&bytes).unwrap().pixels;
            let before = read_array_pixels(&open_bytes(&bytes).unwrap(), "/dataset1/data1/data");
            assert!(same_pixels(&decoded, &before), "{path:?}");
        }

        let mut volumes = vec![root.join("pvol-cold-batch.h5")];
        volumes.extend(
            ["radar-fmi-pvol", "radar-smhi-pvol", "radar-dmi-pvol"]
                .into_iter()
                .filter_map(first_h5),
        );
        for path in volumes {
            let bytes = read(path.clone());
            let volume = read_polar_volume(&bytes).unwrap();
            let requests: Vec<_> = volume
                .sweeps
                .iter()
                .flat_map(|s| {
                    s.moments
                        .iter()
                        .map(move |m| (m.dataset_path.as_str(), s.nrays, s.nbins))
                })
                .collect();
            let decoded = read_moments_pixels(&bytes, requests.iter().copied()).unwrap();
            assert_eq!(decoded.len(), requests.len(), "{path:?}");
            let file = open_bytes(&bytes).unwrap();
            for (moment, px) in &decoded {
                let before = read_array_pixels(&file, moment);
                assert!(same_pixels(px, &before), "{path:?}: {moment}");
            }
        }
    }

    /// `bytes` with every occurrence of `from` replaced by `to`, of the
    /// same length: how many there were.
    pub(crate) fn replace_all(bytes: &mut [u8], from: &[u8], to: &[u8]) -> usize {
        assert_eq!(from.len(), to.len());
        let mut count = 0;
        let mut at = 0;
        while let Some(i) = bytes[at..].windows(from.len()).position(|w| w == from) {
            bytes[at + i..at + i + to.len()].copy_from_slice(to);
            at += i + to.len();
            count += 1;
        }
        count
    }

    /// The little-endian `u64` pair a dataspace stores a 2-D shape as.
    pub(crate) fn dims(rows: u64, cols: u64) -> Vec<u8> {
        [rows.to_le_bytes(), cols.to_le_bytes()].concat()
    }

    /// The DMI composite fixture with its data array's dataspace declaring
    /// `rows × cols` cells instead of 1 728 × 1 984; the chunks it stores
    /// are unchanged.
    fn comp_declaring(rows: u64, cols: u64) -> Vec<u8> {
        let mut bytes = crate::layout::tests::COMP.to_vec();
        assert_eq!(
            replace_all(&mut bytes, &dims(1728, 1984), &dims(rows, cols)),
            1
        );
        bytes
    }

    /// A dataspace larger than an ODIM grid may be is refused from the
    /// metadata, before anything is decoded: an axis past `MAX_GRID_DIM`,
    /// more cells than `MAX_GRID_CELLS`, and more bytes at its stored
    /// element size than `MAX_DECODED_BYTES` (an 8-byte type, as OPERA's
    /// f64, at 90 M cells). Both a composite's read and the decode a polar
    /// moment goes through refuse it.
    #[test]
    fn a_dataspace_past_the_grid_caps_is_refused_before_its_decode() {
        // The data array's u8 type, made an 8-byte one.
        const U8: &[u8] = &[0x10, 0, 0, 0, 1, 0, 0, 0, 0, 0, 8, 0];
        const U64: &[u8] = &[0x10, 0, 0, 0, 8, 0, 0, 0, 0, 0, 64, 0];
        let wide = |rows, cols| {
            let mut bytes = comp_declaring(rows, cols);
            assert_eq!(replace_all(&mut bytes, U8, U64), 1);
            bytes
        };
        for (bytes, rows, cols) in [
            (comp_declaring(MAX_GRID_DIM + 1, 1), MAX_GRID_DIM + 1, 1_u64),
            (comp_declaring(1, 1 << 40), 1, 1 << 40),
            (comp_declaring(20_000, 20_000), 20_000, 20_000),
            (wide(10_000, 9_000), 10_000, 9_000),
        ] {
            let bytes = Bytes::from(bytes);
            let refused = |result: Result<RawPixels, ReadError>| match result {
                Err(ReadError::GridTooLarge(_)) => {}
                Err(e) => panic!("{rows}x{cols}: {e}"),
                Ok(_) => panic!("{rows}x{cols}: decoded"),
            };
            refused(read_composite(&bytes).map(|composite| composite.pixels));
            let path = crate::layout::tests::COMP_DATA;
            refused(crate::pvol::read_moment_pixels(
                &bytes,
                path,
                rows as usize,
                cols as usize,
            ));
        }
        // The fixture as it is reads.
        assert!(read_composite(&Bytes::from_static(crate::layout::tests::COMP)).is_ok());
    }

    /// `/where/xsize` and `ysize` must state the data array's shape: the
    /// fixture, which has none, with two of its unused corner attributes
    /// renamed to them. Values other than 1 984 × 1 728 are refused before
    /// the decode; those read as the shape.
    #[test]
    fn where_sizes_must_match_the_data_array() {
        let comp = crate::layout::tests::COMP;
        let where_attr = |name: &str| {
            open_bytes(&Bytes::from_static(comp))
                .unwrap()
                .group("/where")
                .unwrap()
                .attribute(name)
                .unwrap()
                .read_as_f64()
                .unwrap()
        };
        let (lr_lon, lr_lat) = (where_attr("LR_lon"), where_attr("LR_lat"));
        let sized = |xsize: f64, ysize: f64| {
            let mut bytes = comp.to_vec();
            for (from, to, old, new) in [
                (b"LR_lon\0", b"xsize\0\0", lr_lon, xsize),
                (b"LR_lat\0", b"ysize\0\0", lr_lat, ysize),
            ] {
                assert_eq!(replace_all(&mut bytes, from, to), 1);
                // The value follows the name within its attribute message.
                let at = bytes.windows(to.len()).position(|w| w == to).unwrap();
                let message = &mut bytes[at..at + 64];
                assert_eq!(
                    replace_all(message, &old.to_le_bytes(), &new.to_le_bytes()),
                    1
                );
            }
            read_composite(&Bytes::from(bytes))
        };
        let composite = sized(1984.0, 1728.0).unwrap();
        assert_eq!((composite.xsize, composite.ysize), (1984, 1728));
        for (xsize, ysize) in [(lr_lon, lr_lat), (1728.0, 1984.0), (1984.0, f64::NAN)] {
            assert!(
                matches!(sized(xsize, ysize), Err(ReadError::DatasetRead(_))),
                "{xsize} x {ysize}"
            );
        }
    }
}
