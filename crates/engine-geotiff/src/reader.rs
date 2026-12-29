use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

use bytes::Bytes;
use ds_core::error::DataServerError;
use ds_core::model::ValuePrecision;
use ds_core::redact::SourceUrl;
use ds_storage::{RangeAnswer, RangeRefusal};
use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;

use crate::decode_budget::{Permit, BUDGET};
use crate::local_file::LocalFileReader;
use ds_core::geo::{Crs, Ellipsoid, GeoTransform, WGS84_A};

/// Bridge async to sync for standalone functions.
/// Uses `block_in_place` when inside a tokio runtime, or creates a temporary runtime otherwise.
fn block_on_async<F, T>(future: F) -> T
where
    F: std::future::Future<Output = T>,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(future)),
        Err(_) => {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(future)
        }
    }
}

// Security limits. The first two bound source files, not requests: both are
// checked when a file's header is parsed, so an oversized file is rejected
// rather than served.
/// Per-side cap of a GeoTIFF's native grid, in pixels.
const MAX_RASTER_DIMENSION: u32 = 100_000;
/// Cap on one decoded source tile in bytes (tile width × height × bands ×
/// bytes/sample), rechecked before every decode, and on the tiff decoder's
/// buffers. A cold local decode reserves its tile plus this intermediate cap
/// from `decode_budget::BUDGET`.
const MAX_DECODED_TILE_BYTES: usize = 64 * 1024 * 1024; // 64 MB
const MAX_IFD_LEVELS: usize = 256;

/// The NewSubfileType bit (TIFF 6.0, tag 254) of an IFD that holds a
/// transparency mask for another image of the file.
const SUBFILE_MASK: u32 = 4;

/// Compute tile index with overflow protection.
fn safe_tile_index(
    tile_row: u32,
    tiles_across: u32,
    tile_col: u32,
) -> Result<u32, DataServerError> {
    let index = (tile_row as u64)
        .checked_mul(tiles_across as u64)
        .and_then(|v| v.checked_add(tile_col as u64))
        .ok_or_else(|| DataServerError::Engine("Tile index overflow".into()))?;
    if index > u32::MAX as u64 {
        return Err(DataServerError::Engine("Tile index overflow".into()));
    }
    Ok(index as u32)
}

/// The first chunk of the band at `band_index` in a level of `across` ×
/// `down` tiles: 0 unless the bands are in planes of their own. `None` past
/// `usize`.
pub(crate) fn plane_start(
    planar: bool,
    across: u32,
    down: u32,
    band_index: usize,
) -> Option<usize> {
    if !planar {
        return Some(0);
    }
    (across as usize)
        .checked_mul(down as usize)?
        .checked_mul(band_index)
}

/// Whether the current IFD stores each band in a plane of its own
/// (`PlanarConfiguration` 2).
fn is_planar(decoder: &mut DecoderWrapper) -> bool {
    read_tag_u32(decoder, Tag::PlanarConfiguration) == Some(2)
}

/// Size of the initial header read for COG range reads (512 KB).
/// Must be large enough to contain ALL IFDs (full-res + overviews) and their
/// tile offset/byte count arrays. 64 KB was insufficient for files with
/// multiple overview levels, causing overview tile offsets to be truncated.
pub(crate) const HEADER_READ_SIZE: usize = 512 * 1024;

/// TIFF compression methods we support for manual decompression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TiffCompression {
    None,
    Deflate,
    Lzw,
}

/// Sample data type from BitsPerSample + SampleFormat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleType {
    U8,
    U16,
    I16,
    F32,
    F64,
}

impl SampleType {
    /// The type a `BitsPerSample` and `SampleFormat` pair names, `None` for
    /// one the engine does not decode.
    fn from_tags(bits_per_sample: u16, sample_format: u32) -> Option<Self> {
        match (bits_per_sample, sample_format) {
            (8, 1) => Some(SampleType::U8),
            (16, 1) => Some(SampleType::U16),
            (16, 2) => Some(SampleType::I16),
            (32, 3) => Some(SampleType::F32),
            (64, 3) => Some(SampleType::F64),
            _ => None,
        }
    }

    fn bytes_per_sample(self) -> usize {
        match self {
            SampleType::U8 => 1,
            SampleType::U16 | SampleType::I16 => 2,
            SampleType::F32 => 4,
            SampleType::F64 => 8,
        }
    }
}

/// Tile layout info extracted from the IFD for range-read-based tile access.
#[derive(Debug, Clone)]
pub struct RemoteTileInfo {
    pub tile_offsets: Vec<u64>,
    pub tile_byte_counts: Vec<u64>,
    pub compression: TiffCompression,
    pub sample_type: SampleType,
    pub predictor: u16,
    /// Whether the samples are big-endian (`MM`), as the whole file is.
    pub big_endian: bool,
    pub tile_width: u32,
    pub tile_height: u32,
    /// Process-unique id of the header read this layout came from
    /// ([`RemoteTileInfo::next_generation`]). The compressed and decoded
    /// tile caches key a remote tile on it next to the object path, so an
    /// object republished under its path, whose header the scan then reads
    /// again, never meets the tiles cached from the bytes it replaced
    /// (#1055). Clones share it.
    pub generation: u64,
}

/// Source of [`RemoteTileInfo::generation`]; never reused within a process.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

impl RemoteTileInfo {
    /// A new [`RemoteTileInfo::generation`], for a layout just read from a
    /// header.
    pub fn next_generation() -> u64 {
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
    }
}

/// What a [`Decoder`] reads: bytes held in memory (a downloaded payload or
/// a remote header), or a local file by position
/// ([`crate::local_file`]), never through a memory mapping.
enum TiffBytes {
    Heap(Cursor<Bytes>),
    File(BufReader<LocalFileReader>),
}

impl TiffBytes {
    fn heap(bytes: Bytes) -> Self {
        Self::Heap(Cursor::new(bytes))
    }

    fn file(file: Arc<File>, len: u64) -> Self {
        Self::File(BufReader::with_capacity(
            crate::local_file::READ_BUFFER_BYTES,
            LocalFileReader::new(file, len),
        ))
    }
}

impl Read for TiffBytes {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Heap(bytes) => bytes.read(buf),
            Self::File(file) => file.read(buf),
        }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        match self {
            Self::Heap(bytes) => bytes.read_exact(buf),
            Self::File(file) => file.read_exact(buf),
        }
    }
}

impl Seek for TiffBytes {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::Heap(bytes) => bytes.seek(to),
            Self::File(file) => file.seek(to),
        }
    }
}

/// A local file opened once, on its first decoder open (in practice the
/// catalog scan), with the identity of the bytes it was opened on. Shared
/// across clones of `DataSource::LocalFile`, so every render of a catalog
/// entry reads the one handle.
type LocalHandle = Arc<OnceLock<Result<(Arc<File>, crate::decoded_cache::FileIdentity), String>>>;

/// What tile reads learned about a remote object after the scan catalogued
/// it (#1074): whether the store refused one of its ranges for good. Clones
/// of a [`DataSource`] share it, as every clone of its catalog entry shares
/// the source, so the engine sees what any read found. A STAC stub holds
/// one too, for the header read of its metadata load (#1119).
#[derive(Debug, Clone, Default)]
pub struct ObjectHealth(Arc<HealthState>);

#[derive(Debug, Default)]
struct HealthState {
    /// The refusal that showed the object gone: a 404, or a range past its
    /// end. Set once; a gone object is never read again.
    gone: OnceLock<RangeRefusal>,
    /// Whether the engine has taken `gone` ([`ObjectHealth::take_gone`]).
    reported: AtomicBool,
    /// 401/403 refusals since the engine last took the count.
    forbidden: AtomicU64,
}

impl ObjectHealth {
    /// The refusal that showed the object gone, once a read found it gone.
    pub(crate) fn gone(&self) -> Option<RangeRefusal> {
        self.0.gone.get().copied()
    }

    /// Record a refusal a range read met. A 404 or a range past the end
    /// means the object is gone; a 401/403 says nothing about the object, so
    /// it is only counted, for the engine's warning.
    pub(crate) fn refused(&self, refusal: RangeRefusal) {
        match refusal {
            RangeRefusal::Forbidden => {
                self.0.forbidden.fetch_add(1, Ordering::Relaxed);
            }
            gone => {
                let _ = self.0.gone.set(gone);
            }
        }
    }

    /// The refusal that showed the object gone, for the first caller only,
    /// so the engine acts on it once.
    pub(crate) fn take_gone(&self) -> Option<RangeRefusal> {
        let gone = self.gone()?;
        (!self.0.reported.swap(true, Ordering::AcqRel)).then_some(gone)
    }

    /// The 401/403 refusals since the last call.
    pub(crate) fn take_forbidden(&self) -> u64 {
        self.0.forbidden.swap(0, Ordering::Relaxed)
    }
}

/// Data source for reading GeoTIFF data.
#[derive(Debug, Clone)]
pub enum DataSource {
    /// Local filesystem path. The file is opened lazily on first decoder
    /// open (which in practice is the catalog scan) and the handle kept for
    /// the lifetime of this entry: every later render reads that handle by
    /// position, with no per-request `File::open` of the path (#204). It is
    /// never memory-mapped ([`crate::local_file`]).
    LocalFile { path: PathBuf, handle: LocalHandle },
    /// In-memory bytes (downloaded from S3/HTTP). Used as fallback.
    InMemory(Bytes),
    /// Remote file accessed via byte-range reads. Only IFD metadata is cached;
    /// tile data is fetched on demand.
    Remote {
        store: ds_storage::DataStore,
        path: ds_storage::object_store::path::Path,
        tile_info: RemoteTileInfo,
        health: ObjectHealth,
    },
    /// Remote file accessed via raw HTTP range reads (reqwest).
    /// Used for STAC assets where object_store URL-encodes path components.
    HttpDirect {
        url: SourceUrl,
        http: Arc<reqwest::Client>,
        tile_info: RemoteTileInfo,
        health: ObjectHealth,
    },
}

impl DataSource {
    /// An object-store COG read by byte range.
    pub fn remote(
        store: ds_storage::DataStore,
        path: ds_storage::object_store::path::Path,
        tile_info: RemoteTileInfo,
    ) -> Self {
        DataSource::Remote {
            store,
            path,
            tile_info,
            health: ObjectHealth::default(),
        }
    }

    /// A COG at a URL read by direct HTTP range requests.
    pub fn http(url: String, http: Arc<reqwest::Client>, tile_info: RemoteTileInfo) -> Self {
        DataSource::HttpDirect {
            url: url.into(),
            http,
            tile_info,
            health: ObjectHealth::default(),
        }
    }

    /// Whether its tiles are byte ranges of an object-store object, each
    /// read a round trip through a `DataStore`, whose host limits and 429
    /// back-off bound its reads (#1495): not decoded in process from a
    /// local file or bytes held in memory, nor read by direct HTTP.
    pub(crate) fn reads_from_object_store(&self) -> bool {
        matches!(self, DataSource::Remote { .. })
    }

    /// What tile reads learned about a remote object (#1074); `None` for a
    /// local or in-memory source, which has no range to refuse.
    pub(crate) fn health(&self) -> Option<&ObjectHealth> {
        match self {
            DataSource::Remote { health, .. } | DataSource::HttpDirect { health, .. } => {
                Some(health)
            }
            DataSource::LocalFile { .. } | DataSource::InMemory(_) => None,
        }
    }

    pub fn from_path(path: &Path) -> Self {
        DataSource::LocalFile {
            path: path.to_path_buf(),
            handle: Arc::new(OnceLock::new()),
        }
    }

    pub fn from_bytes(data: impl Into<Bytes>) -> Self {
        DataSource::InMemory(data.into())
    }

    /// Open a local file lazily and cache the result (success or error) for
    /// the lifetime of this `DataSource`. A cached error means this
    /// `DataSource` won't retry — but the next catalog scan rebuilds a fresh
    /// `DataSource` when the file is new or its size has changed, so the
    /// recovery window for a transient failure (`EMFILE`, NFS hiccup, …) is
    /// at most one `poll_interval_secs`. Files that fail to open on the
    /// initial scan are skipped by the scan loop with a warning rather than
    /// poisoning the catalog.
    ///
    /// The handle is read by position, never mapped
    /// ([`crate::local_file`]): a file rewritten in place after the scan
    /// fails or tears that request's reads until the next scan reads it
    /// again, as a replace by rename never does. A deleted or renamed-over
    /// file keeps serving the bytes catalogued through the open handle.
    fn open_local(
        path: &Path,
        cache: &OnceLock<Result<(Arc<File>, crate::decoded_cache::FileIdentity), String>>,
    ) -> Result<(Arc<File>, crate::decoded_cache::FileIdentity), DataServerError> {
        let cached = cache.get_or_init(|| {
            let file =
                File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
            // Content identity for the decoded-chunk cache (#463), read from
            // the SAME handle every read goes through — it describes the
            // bytes the decoder will see, not whatever inode later sits at
            // this path.
            let identity = crate::decoded_cache::FileIdentity::from_metadata(
                &file
                    .metadata()
                    .map_err(|e| format!("Cannot stat {}: {e}", path.display()))?,
            );
            Ok((Arc::new(file), identity))
        });
        match cached {
            Ok((file, identity)) => Ok((Arc::clone(file), *identity)),
            Err(msg) => Err(DataServerError::Engine(msg.clone())),
        }
    }

    /// Open a decoder for this data source (LocalFile and InMemory only).
    fn open_decoder(&self) -> Result<DecoderWrapper, DataServerError> {
        match self {
            DataSource::LocalFile { path, handle } => {
                let (file, identity) = Self::open_local(path, handle)?;
                Ok(DecoderWrapper(
                    Decoder::new(TiffBytes::file(file, identity.size))
                        .map_err(|e| {
                            decoder_read_error(self, e, |e| {
                                format!("Invalid TIFF {}: {e}", path.display())
                            })
                        })?
                        .with_limits(decode_limits()),
                ))
            }
            DataSource::InMemory(bytes) => Ok(DecoderWrapper(
                Decoder::new(TiffBytes::heap(bytes.clone()))
                    .map_err(|e| DataServerError::Engine(format!("Invalid TIFF (in-memory): {e}")))?
                    .with_limits(decode_limits()),
            )),
            DataSource::Remote { .. } | DataSource::HttpDirect { .. } => {
                Err(DataServerError::Engine(
                    "Cannot open decoder for remote source; use range reads".into(),
                ))
            }
        }
    }

    fn display_name(&self) -> String {
        match self {
            DataSource::LocalFile { path, .. } => path.display().to_string(),
            DataSource::InMemory(_) => "<in-memory>".to_string(),
            DataSource::Remote { path, .. } => format!("<remote:{}>", path),
            DataSource::HttpDirect { url, .. } => format!("<http:{}>", ds_core::redact::url(url)),
        }
    }

    /// Scope for the process-global decoded-chunk cache (#463) on the local
    /// decoder path: local files have a stable path + content identity
    /// (captured when the file was opened). `InMemory` fallbacks decode
    /// uncached (no stable identity); remote reads key by their engine's
    /// tile-cache namespace instead (`remote_scope`, #468).
    fn decoded_cache_scope(
        &self,
    ) -> Result<Option<crate::decoded_cache::FileScope>, DataServerError> {
        match self {
            DataSource::LocalFile { path, handle } => {
                let (_, identity) = Self::open_local(path, handle)?;
                Ok(Some(crate::decoded_cache::FileScope::new(
                    path.to_string_lossy().as_ref(),
                    identity,
                )))
            }
            _ => Ok(None),
        }
    }
}

fn decode_limits() -> tiff::decoder::Limits {
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = MAX_DECODED_TILE_BYTES;
    limits.intermediate_buffer_size = MAX_DECODED_TILE_BYTES;
    limits
}

/// One remote source tile, ready for the window copy: the engine's band as
/// native samples, padded to the full tile width, shared with the
/// decoded-chunk cache (#468). `chunk` is `None` for an all-nodata tile: an
/// empty tile, or bytes that arrived but do not decode. A fetch that fails
/// is never one (#1051). A decode keeps its reservation until parallel tile
/// assembly drops the tile, not merely until decompression returns; a
/// decoded-cache hit holds none, like a local hit.
struct RemoteTile {
    chunk: Option<Arc<DecodingResult>>,
    _permit: Option<Permit>,
}

impl RemoteTile {
    const NODATA: RemoteTile = RemoteTile {
        chunk: None,
        _permit: None,
    };
}

/// How one remote tile read failed. The class, never the message, decides
/// what [`read_remote_chunk_with_retry`] does with it (#1051).
#[derive(Debug)]
enum TileReadError {
    /// The encoded bytes did not arrive: a storage or transport error, or a
    /// short body. Retried; one that still fails fails the read, so no
    /// cache keeps a gap in its place: with `Unavailable` when the store's
    /// last answer was a 429, 502, 503 or 504 (#1523), else with
    /// `ResourceExhausted`.
    Fetch(DataServerError),
    /// The bytes arrived but do not decode. A retry would decode the same
    /// bytes, which the compressed cache already holds, so the tile is a
    /// nodata gap and is not retried.
    Decode(DataServerError),
    /// Decode admission, the request deadline, or an invalid tile layout:
    /// fails the read at once, never retried. Admission and the deadline
    /// fail the request in every API; an invalid layout (`Engine`) fails a
    /// map render, but on EDR it is the #858 unreadable-file null.
    Fatal(DataServerError),
    /// The store refused the range for good (#1074): the object is gone
    /// (404), shorter than the range (416), or forbidden (401/403). A retry
    /// would meet the same answer, so it is not retried: a gone object's
    /// tile is nodata, a forbidden one fails the read. The object's
    /// [`ObjectHealth`] holds the refusal for the engine.
    Refused(RangeRefusal),
}

impl TileReadError {
    /// A failed range read. Admission and the deadline keep their own class;
    /// everything else is a fetch failure.
    fn fetch(e: DataServerError) -> Self {
        match e {
            DataServerError::ResourceExhausted | DataServerError::DeadlineExceeded => {
                Self::Fatal(e)
            }
            e => Self::Fetch(e),
        }
    }
}

/// A range fetch's error is classed by [`TileReadError::fetch`].
impl From<DataServerError> for TileReadError {
    fn from(e: DataServerError) -> Self {
        Self::fetch(e)
    }
}

/// One encoded range of a remote object, through what reads learned about
/// it (#1074). Once a read found the object gone, no further I/O. A refusal
/// is recorded in `health` and is [`TileReadError::Refused`]; any other
/// failure is classed by [`TileReadError::fetch`].
fn fetch_tile_range(
    health: &ObjectHealth,
    read: impl FnOnce() -> Result<RangeAnswer, DataServerError>,
) -> Result<Bytes, TileReadError> {
    if let Some(gone) = health.gone() {
        return Err(TileReadError::Refused(gone));
    }
    match read()? {
        RangeAnswer::Read(bytes) => Ok(bytes),
        RangeAnswer::Refused(refusal) => {
            health.refused(refusal);
            Err(TileReadError::Refused(refusal))
        }
    }
}

/// Context for a failed object-store range read. The deadline and admission
/// pass through unchanged, so a retry loop still stops on them, and an
/// unavailable store stays `Unavailable` (#1355, #1523).
fn range_read_error(e: DataServerError) -> DataServerError {
    match e {
        DataServerError::ResourceExhausted | DataServerError::DeadlineExceeded => e,
        e => e.with_storage_context("Failed to read tile range"),
    }
}

/// `(raw, reservation)`: the decompressed size of one tile (all bands), and
/// the decode reservation for that buffer plus the one-band native output.
fn remote_decode_size(
    info: &RemoteTileInfo,
    samples_per_pixel: u32,
) -> Result<(usize, usize), DataServerError> {
    let pixels = (info.tile_width as usize).checked_mul(info.tile_height as usize);
    let raw = pixels
        .and_then(|n| n.checked_mul(samples_per_pixel as usize))
        .and_then(|n| n.checked_mul(info.sample_type.bytes_per_sample()));
    let bytes = raw.filter(|&n| n <= MAX_DECODED_TILE_BYTES).and_then(|n| {
        pixels?
            .checked_mul(info.sample_type.bytes_per_sample())?
            .checked_add(n + 1)
    });
    match (raw, bytes) {
        (Some(raw), Some(bytes)) => Ok((raw, bytes)),
        _ => Err(DataServerError::Engine(
            "Decoded tile exceeds size limit".into(),
        )),
    }
}

/// Validate attacker-controlled encoded byte counts before admission or I/O.
/// The encoded input coexists with decompressed and boxed output buffers.
/// `(raw, reservation, offset, encoded length)`; the poll-cycle pre-warm
/// (#1004) plans its reads through it too.
pub(crate) fn remote_chunk_layout(
    info: &RemoteTileInfo,
    samples: u32,
    index: usize,
) -> Result<(usize, usize, usize, usize), DataServerError> {
    let error = || DataServerError::Engine("Invalid or oversized encoded tile range".into());
    let offset =
        usize::try_from(*info.tile_offsets.get(index).ok_or_else(error)?).map_err(|_| error())?;
    let count = usize::try_from(*info.tile_byte_counts.get(index).ok_or_else(error)?)
        .map_err(|_| error())?;
    if count > MAX_DECODED_TILE_BYTES {
        return Err(error());
    }
    offset.checked_add(count).ok_or_else(error)?;
    let (raw, decoded) = remote_decode_size(info, samples)?;
    let total = decoded.checked_add(count).ok_or_else(error)?;
    Ok((raw, total, offset, count))
}

/// Open the decoder for `source` on first use and seek it to `ifd_index`.
/// Lazy so a read fully served by the decoded-chunk cache skips the IFD
/// parse entirely.
fn ensure_decoder<'a>(
    source: &DataSource,
    ifd_index: u16,
    slot: &'a mut Option<DecoderWrapper>,
) -> Result<&'a mut DecoderWrapper, DataServerError> {
    if slot.is_none() {
        let mut decoder = source.open_decoder()?;
        if ifd_index > 0 {
            decoder.seek_to_image(ifd_index as usize).map_err(|e| {
                decoder_read_error(source, e, |e| {
                    format!("Failed to seek to overview IFD {ifd_index}: {e}")
                })
            })?;
        }
        *slot = Some(decoder);
    }
    Ok(slot.as_mut().expect("decoder was just initialised"))
}

/// The error for a failed decoder read of `source`. A read past the current
/// end of a local file shortened since the scan opened it is a failed read
/// (root CLAUDE.md, a `MapEngine` failed read): `ResourceExhausted`, a 503
/// in every API, with the detail logged, until the next poll reads the
/// file again. Any other is `Engine`, as `context` describes it: a file
/// whose bytes do not decode, or whose offsets point past its own end.
fn decoder_read_error(
    source: &DataSource,
    error: tiff::TiffError,
    context: impl FnOnce(&tiff::TiffError) -> String,
) -> DataServerError {
    if let (DataSource::LocalFile { path, .. }, tiff::TiffError::IoError(io)) = (source, &error) {
        if crate::local_file::is_shortened(io) {
            crate::local_file::warn_shortened(path, io);
            return DataServerError::ResourceExhausted;
        }
    }
    DataServerError::Engine(context(&error))
}

/// Read one decoded chunk for the local/in-memory path, memoized in the
/// process-global decoded-chunk cache (#463) when `scope` is `Some` (local
/// files). The decoder is opened lazily, only when a decode actually runs.
fn read_chunk_cached(
    source: &DataSource,
    scope: &Option<crate::decoded_cache::FileScope>,
    ifd_index: u16,
    chunk_index: u32,
    decoder: &mut Option<DecoderWrapper>,
) -> Result<Arc<DecodingResult>, DataServerError> {
    let decode = |decoder: &mut Option<DecoderWrapper>| {
        let decoder = ensure_decoder(source, ifd_index, decoder)?;
        let size = decoder
            .0
            .image_chunk_buffer_layout(chunk_index)
            .map_err(|e| DataServerError::Engine(format!("Invalid chunk layout: {e}")))?
            .len;
        if size > MAX_DECODED_TILE_BYTES {
            return Err(DataServerError::Engine(
                "Decoded tile exceeds size limit".into(),
            ));
        }
        // The decoder's intermediate buffer is separately capped at 64 MiB.
        // Cached native chunks subsequently belong to the decoded-cache budget.
        let _permit = BUDGET.reserve((size + MAX_DECODED_TILE_BYTES) as u64)?;
        decoder
            .read_chunk(chunk_index)
            .map_err(|e| decoder_read_error(source, e, |e| format!("Failed to read tile: {e}")))
    };
    match scope {
        Some(scope) => {
            crate::decoded_cache::get_or_decode(scope, ifd_index, chunk_index, || decode(decoder))
        }
        None => decode(decoder).map(Arc::new),
    }
}

/// Newtype over the unified `Decoder<TiffBytes>` so existing call sites in
/// this file don't need to thread the reader type around.
struct DecoderWrapper(Decoder<TiffBytes>);

impl DecoderWrapper {
    fn dimensions(&mut self) -> Result<(u32, u32), DataServerError> {
        self.0
            .dimensions()
            .map_err(|e| DataServerError::Engine(format!("{e}")))
    }

    #[allow(dead_code)]
    fn colortype(&mut self) -> Result<tiff::ColorType, DataServerError> {
        self.0
            .colortype()
            .map_err(|e| DataServerError::Engine(format!("{e}")))
    }

    fn get_tag(&mut self, tag: Tag) -> Result<tiff::decoder::ifd::Value, tiff::TiffError> {
        self.0.get_tag(tag)
    }

    fn read_chunk(&mut self, idx: u32) -> Result<DecodingResult, tiff::TiffError> {
        self.0.read_chunk(idx)
    }

    fn seek_to_image(&mut self, index: usize) -> Result<(), tiff::TiffError> {
        self.0.seek_to_image(index)
    }

    fn more_images(&self) -> bool {
        self.0.more_images()
    }
}

/// Metadata for a single overview level in a COG.
#[derive(Debug, Clone)]
pub struct OverviewLevel {
    /// IFD index in the TIFF file (0 = full resolution, 1+ = overviews).
    pub ifd_index: usize,
    pub width: u32,
    pub height: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub tiles_across: u32,
    pub tiles_down: u32,
    /// Whether the level stores its bands in planes of their own
    /// ([`TiffMetadata::planar`]): an overview may differ from its image.
    pub planar: bool,
    /// Tile info for remote byte-range reads (None for local sources).
    pub tile_info: Option<RemoteTileInfo>,
}

/// What [`TiffMetadata::from_http_header_read`] found in a STAC asset's
/// header range (#1025, #1119).
#[derive(Debug)]
pub enum HttpHeaderRead {
    /// A COG header: the metadata and the tile layout to read by range.
    Cog(Box<(TiffMetadata, RemoteTileInfo)>),
    /// The bytes arrived but are not a COG header this reader handles, or
    /// the object is empty: only a full download can serve it.
    NotCog,
    /// The origin answered the whole object (200), ignoring `Range`: only a
    /// full download can serve it.
    RangeIgnored,
    /// The origin refused the range for good, typed as tile reads type it
    /// (#1074): 404, 401/403, 416 or an object shorter than the range.
    Refused(RangeRefusal),
}

/// Parsed metadata from a GeoTIFF file's IFD headers.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TiffMetadata {
    pub width: u32,
    pub height: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub tiles_across: u32,
    pub tiles_down: u32,
    pub samples_per_pixel: u32,
    /// Whether each band has its tiles to itself, all of band 1's before
    /// band 2's (`PlanarConfiguration` 2, GDAL `INTERLEAVE=BAND`), rather
    /// than every tile interleaving the bands of each pixel.
    pub planar: bool,
    pub geo_transform: GeoTransform,
    /// The EPSG code of the projected CRS the file states in its
    /// `ProjectedCSTypeGeoKey`, `None` for a user-defined or geographic
    /// CRS. Reported as the native grid's authority (#1237), never derived
    /// from the projection parameters.
    pub epsg: Option<u32>,
    pub nodata: Option<f64>,
    pub scale: Option<f64>,
    pub offset: Option<f64>,
    /// The samples' type (`BitsPerSample`, `SampleFormat`), `None` for one
    /// the engine does not decode.
    pub sample_type: Option<SampleType>,
    /// COG overview levels, sorted by decreasing resolution (largest first).
    /// Empty if the file has no overviews.
    pub overviews: Vec<OverviewLevel>,
}

impl TiffMetadata {
    /// Parse metadata from any data source.
    pub fn from_source(source: &DataSource) -> Result<Self, DataServerError> {
        let mut decoder = source.open_decoder()?;
        Self::from_decoder_wrapper(&mut decoder, source.display_name())
    }

    /// Read BitsPerSample from decoder, defaulting to 8 if missing.
    fn bits_per_sample_from_decoder(decoder: &mut DecoderWrapper) -> u32 {
        read_tag_u32(decoder, Tag::BitsPerSample).unwrap_or(8)
    }

    fn from_decoder_wrapper(
        decoder: &mut DecoderWrapper,
        source_name: String,
    ) -> Result<Self, DataServerError> {
        let (width, height) = decoder
            .dimensions()
            .map_err(|e| DataServerError::Engine(format!("Cannot read dimensions: {e}")))?;

        if width > MAX_RASTER_DIMENSION || height > MAX_RASTER_DIMENSION {
            return Err(DataServerError::Engine(format!(
                "Raster dimensions {}x{} exceed maximum {}",
                width, height, MAX_RASTER_DIMENSION
            )));
        }

        let tile_width = read_tag_u32(decoder, Tag::TileWidth)
            .ok_or_else(|| DataServerError::Engine(format!(
                "{source_name}: Not a tiled TIFF (TileWidth missing). \
                 Convert to tiled COG with: gdal_translate -co TILED=YES -co COMPRESS=DEFLATE input.tif output.tif"
            )))?;
        let tile_height = read_tag_u32(decoder, Tag::TileLength)
            .ok_or_else(|| DataServerError::Engine(format!(
                "{source_name}: Not a tiled TIFF (TileLength missing). \
                 Convert to tiled COG with: gdal_translate -co TILED=YES -co COMPRESS=DEFLATE input.tif output.tif"
            )))?;

        if tile_width == 0 || tile_height == 0 {
            return Err(DataServerError::Engine(format!(
                "{source_name}: Invalid tile dimensions {}x{} (must be > 0)",
                tile_width, tile_height
            )));
        }

        let tiles_across = width.div_ceil(tile_width);
        let tiles_down = height.div_ceil(tile_height);
        let samples_per_pixel = read_tag_u32(decoder, Tag::SamplesPerPixel).unwrap_or(1);
        let planar = is_planar(decoder);

        // Security: check decoded tile size using actual sample size and band count.
        // samples_per_pixel could be large in multi-band files, so we use
        // the real value rather than assuming worst-case 8 bytes/sample.
        let bps = Self::bits_per_sample_from_decoder(decoder);
        let sample_format = read_tag_u32(decoder, Tag::SampleFormat).unwrap_or(1);
        let sample_type = u16::try_from(bps)
            .ok()
            .and_then(|bits| SampleType::from_tags(bits, sample_format));
        let bytes_per_sample = (bps as usize).div_ceil(8);
        let decoded_tile_bytes = (tile_width as usize)
            .checked_mul(tile_height as usize)
            .and_then(|v| v.checked_mul(bytes_per_sample))
            .and_then(|v| {
                v.checked_mul(if planar {
                    1
                } else {
                    samples_per_pixel as usize
                })
            })
            .ok_or_else(|| {
                DataServerError::Engine(format!(
                    "Decoded tile size overflow ({}x{} px, {} bands, {} bytes/sample)",
                    tile_width, tile_height, samples_per_pixel, bytes_per_sample
                ))
            })?;
        if decoded_tile_bytes > MAX_DECODED_TILE_BYTES {
            return Err(DataServerError::Engine(format!(
                "Decoded tile size {} bytes ({}x{} px, {} bands, {} bytes/sample) exceeds maximum {}",
                decoded_tile_bytes, tile_width, tile_height, samples_per_pixel, bytes_per_sample,
                MAX_DECODED_TILE_BYTES
            )));
        }

        let (geo_transform, epsg) = parse_geo_transform(decoder, width, height)?;
        let nodata = parse_nodata(decoder);
        let (scale, offset) = parse_scale_offset(decoder);

        // Discover COG overview levels by traversing the IFD chain
        let mut overviews = Vec::new();
        let mut ifd_index = 1;
        while decoder.more_images() {
            if ifd_index > MAX_IFD_LEVELS {
                tracing::warn!(
                    "{source_name}: IFD chain exceeds {MAX_IFD_LEVELS} levels, stopping traversal"
                );
                break;
            }
            if decoder.seek_to_image(ifd_index).is_err() {
                break;
            }
            if let Ok((ov_width, ov_height)) = decoder.dimensions() {
                // A transparency mask (bit 4 of NewSubfileType) is no image:
                // a COG with an internal mask holds one per overview, of the
                // same size, after the image's.
                let is_mask =
                    read_tag_u32(decoder, Tag::NewSubfileType).unwrap_or(0) & SUBFILE_MASK != 0;
                // Overview must be smaller than full resolution
                if !is_mask && ov_width < width && ov_height < height {
                    if let (Some(ov_tw), Some(ov_th)) = (
                        read_tag_u32(decoder, Tag::TileWidth),
                        read_tag_u32(decoder, Tag::TileLength),
                    ) {
                        let ov_tile_info = extract_tile_info_at_level(decoder, ov_tw, ov_th);
                        let planar = is_planar(decoder);
                        overviews.push(OverviewLevel {
                            ifd_index,
                            width: ov_width,
                            height: ov_height,
                            tile_width: ov_tw,
                            tile_height: ov_th,
                            tiles_across: ov_width.div_ceil(ov_tw),
                            tiles_down: ov_height.div_ceil(ov_th),
                            planar,
                            tile_info: ov_tile_info,
                        });
                    }
                }
            }
            ifd_index += 1;
        }
        // Sort overviews by decreasing resolution (largest first)
        overviews.sort_by(|a, b| {
            (b.width as u64 * b.height as u64).cmp(&(a.width as u64 * a.height as u64))
        });

        if !overviews.is_empty() {
            tracing::debug!(
                "{source_name}: found {} overview levels: {}",
                overviews.len(),
                overviews
                    .iter()
                    .map(|o| format!("{}x{}", o.width, o.height))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        // Seek back to IFD 0 for subsequent reads
        let _ = decoder.seek_to_image(0);

        Ok(TiffMetadata {
            width,
            height,
            tile_width,
            tile_height,
            tiles_across,
            tiles_down,
            samples_per_pixel,
            planar,
            geo_transform,
            nodata,
            scale,
            offset,
            sample_type,
            overviews,
            epsg,
        })
    }

    /// Parse metadata from a partial header read (COG range read) of one
    /// object: what the remote scan does for each new file, in batches
    /// (`catalog::read_new_files`, #1042).
    ///
    /// Reads the first `HEADER_READ_SIZE` bytes from the remote file and
    /// parses the IFD. Also extracts tile offsets, byte counts, compression,
    /// and sample type for on-demand tile reading.
    ///
    /// The two failures mean different things (#1003):
    /// - `Err`: the range read itself failed: a timeout, a body cut short,
    ///   an object gone since the listing. That says nothing about the
    ///   file's layout, and a full download would go to the same storage,
    ///   so the caller retries the header read later.
    /// - `Ok(None)`: the bytes arrived but are not a COG header this reader
    ///   handles: the IFD lies past the first `HEADER_READ_SIZE` bytes, the
    ///   compression is unsupported, or the object is empty. The caller
    ///   falls back to a full download.
    #[cfg(test)]
    pub fn from_header_read(
        store: &ds_storage::DataStore,
        path: &ds_storage::object_store::path::Path,
        file_size: u64,
    ) -> Result<Option<(Self, RemoteTileInfo)>, DataServerError> {
        let Some(range) = Self::header_range(file_size) else {
            return Ok(None);
        };
        // Only the poll scan reads headers before cataloguing, so a stalled
        // attempt may retry under the background budget (#1011).
        let header_bytes =
            store.get_range_with_budget(path, range, ds_storage::FetchBudget::Background)?;
        Ok(Self::from_header_bytes(header_bytes, path))
    }

    /// The range a header read asks for: the first `HEADER_READ_SIZE`
    /// bytes, or the whole of a smaller object. `None` for an empty object,
    /// which holds no COG header.
    pub(crate) fn header_range(file_size: u64) -> Option<std::ops::Range<usize>> {
        let read_size = HEADER_READ_SIZE.min(file_size as usize);
        (read_size > 0).then_some(0..read_size)
    }

    /// Parse the bytes a read of [`Self::header_range`] returned for the
    /// object at `path`: `None` when they are not a COG header this reader
    /// handles, which the scan downloads whole (#1003).
    pub(crate) fn from_header_bytes(
        header_bytes: Bytes,
        path: &ds_storage::object_store::path::Path,
    ) -> Option<(Self, RemoteTileInfo)> {
        Self::parse_header(header_bytes, format!("<remote:{}>", path))
    }

    /// Parse the metadata and tile layout from the first bytes of a COG, or
    /// `None` when they are not a COG header this reader handles.
    fn parse_header(header_bytes: Bytes, source_name: String) -> Option<(Self, RemoteTileInfo)> {
        let mut decoder = DecoderWrapper(Decoder::new(TiffBytes::heap(header_bytes)).ok()?);
        let metadata = Self::from_decoder_wrapper(&mut decoder, source_name).ok()?;
        let tile_info = extract_tile_info(&mut decoder, &metadata)?;
        Some((metadata, tile_info))
    }

    /// Read and parse the header of a STAC asset by one range request of
    /// [`Self::header_range`] through a raw reqwest client: object_store
    /// URL-encodes path components, which breaks servers like Ceph RGW.
    ///
    /// Async so the poll-cycle STAC preload (#90) can run several reads
    /// concurrently; the request-path loader bridges it with one `block_on`.
    ///
    /// As on the object-store scan (#1003), a read that fails is not a
    /// header that does not parse (#1025). `Err` is a failed read: no
    /// answer, a status that is neither a refusal nor a success (a 429,
    /// 502, 503 or 504 `Unavailable`, [`http_status_error`]), a body cut
    /// short. The caller fails this load, since a full download would go to
    /// the same storage. Only [`HttpHeaderRead::NotCog`] and
    /// [`HttpHeaderRead::RangeIgnored`] take the full-download fallback. A
    /// refusal is typed as a tile read types it ([`http_range_refusal`],
    /// #1074), so the loader can drop an item whose asset is gone (#1119).
    pub async fn from_http_header_read(
        http: &reqwest::Client,
        url: &str,
        file_size: u64,
    ) -> Result<HttpHeaderRead, DataServerError> {
        let Some(range) = Self::header_range(file_size) else {
            return Ok(HttpHeaderRead::NotCog);
        };
        let resp = http
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes=0-{}", range.end - 1))
            .send()
            .await
            .map_err(|e| {
                DataServerError::Engine(format!(
                    "HTTP header read failed: {}",
                    ds_core::redact::error_chain(&e.without_url())
                ))
            })?;
        if let Some(refusal) = http_range_refusal(&resp, &range) {
            return Ok(HttpHeaderRead::Refused(refusal));
        }
        match resp.status() {
            reqwest::StatusCode::PARTIAL_CONTENT => {}
            // The whole object instead of the range.
            reqwest::StatusCode::OK => return Ok(HttpHeaderRead::RangeIgnored),
            status => return Err(http_status_error("HTTP header read", status)),
        }
        let header_bytes = read_range_body(resp, range.len()).await?;
        if header_bytes.len() != range.len() {
            return Err(DataServerError::Engine(format!(
                "HTTP header read cut short: requested {} bytes, got {}",
                range.len(),
                header_bytes.len()
            )));
        }
        Ok(
            match Self::parse_header(
                header_bytes,
                format!("<http:{}>", ds_core::redact::url(url)),
            ) {
                Some(header) => HttpHeaderRead::Cog(Box::new(header)),
                None => HttpHeaderRead::NotCog,
            },
        )
    }

    /// The precision of the values read from this file (#1341): `f32`
    /// for float32 samples, to which scale, offset and interpolation add no
    /// digits; `f64` for the rest, as a float64 sample holds more and an
    /// integer's unpacked type is not stated.
    pub fn value_precision(&self) -> ValuePrecision {
        if self.sample_type == Some(SampleType::F32) {
            ValuePrecision::F32
        } else {
            ValuePrecision::F64
        }
    }

    /// Apply scale/offset to convert raw value to physical value.
    fn to_physical(&self, raw: f64) -> f64 {
        match (self.scale, self.offset) {
            (Some(s), Some(o)) => raw * s + o,
            (Some(s), None) => raw * s,
            (None, Some(o)) => raw + o,
            (None, None) => raw,
        }
    }

    /// Whether `value`, a physical value this file gave, is its raw
    /// `undetect` ("no echo", #1437). `undetect` takes the arithmetic a
    /// sample took, rounded first to float32 where the samples are, so equal
    /// raws compare equal.
    pub(crate) fn is_undetect(&self, value: f64, undetect: Option<f64>) -> bool {
        undetect.is_some_and(|raw| {
            let raw = if self.sample_type == Some(SampleType::F32) {
                f64::from(raw as f32)
            } else {
                raw
            };
            value == self.to_physical(raw)
        })
    }

    /// Check if a raw value is nodata (before scale/offset).
    ///
    /// GDAL_NODATA is text, parsed to f64, and need not be the exact value of
    /// the sample it names. Float32 samples compare with it rounded to
    /// float32, whatever its magnitude: `-3.4028235e+38`, the lowest float32,
    /// is a whole number as an f64 but not that float32's value. Other
    /// samples compare exactly with a whole number and within float32
    /// precision with a fraction.
    fn is_nodata_raw(&self, raw: f64) -> bool {
        let Some(nd) = self.nodata else {
            return false;
        };
        let exact = nd == nd.trunc() && nd.is_finite();
        if exact && self.sample_type != Some(SampleType::F32) {
            return raw == nd;
        }
        (raw as f32) == (nd as f32)
    }

    /// Select the overview level to read for the given bbox and output size.
    ///
    /// Compares how many source pixels the bbox covers at each level against the
    /// output dimensions and picks the coarsest level that still covers the
    /// output without upscaling (least data to decode). If no overview is large
    /// enough — the output exceeds the biggest overview but is still below full
    /// resolution — the biggest overview is used anyway provided the implied
    /// (nearest-neighbour) upscale stays within `MIN_OVERVIEW_FRACTION`; beyond
    /// that the output is at/near native resolution and `None` is returned so the
    /// caller reads full resolution. Also returns `None` when the bbox misses the
    /// raster or full resolution already fits the output.
    ///
    /// Each level's pixels are `GeoTransform::bbox_to_pixels`' window of the
    /// bbox. A map render counts the windows it reads in the raster's own
    /// frame instead ([`Self::select_overview_by`], #1540).
    #[cfg(test)]
    pub fn select_overview(
        &self,
        bbox_west: f64,
        bbox_south: f64,
        bbox_east: f64,
        bbox_north: f64,
        output_width: u32,
        output_height: u32,
    ) -> Option<&OverviewLevel> {
        self.select_overview_by(output_width, output_height, |gt| {
            gt.bbox_to_pixels(bbox_west, bbox_south, bbox_east, bbox_north)
                .map(|(c0, r0, c1, r1)| (c1 - c0, r1 - r0))
        })
    }

    /// [`Self::select_overview`] with each level's source pixels counted by
    /// `pixels`: the `(columns, rows)` a read of that level's transform
    /// takes, `None` when it takes none. A map render counts the windows it
    /// reads in the raster's own longitude frame (`map_read::MapRead`,
    /// #1540), two of them across the raster's seam.
    pub(crate) fn select_overview_by(
        &self,
        output_width: u32,
        output_height: u32,
        pixels: impl Fn(&GeoTransform) -> Option<(u32, u32)>,
    ) -> Option<&OverviewLevel> {
        if self.overviews.is_empty() {
            return None;
        }

        // Check how many full-res pixels the bbox covers; none: it misses.
        let (full_cols, full_rows) = pixels(&self.geo_transform)?;

        // If full resolution already fits the output, no need for overviews
        if full_cols <= output_width && full_rows <= output_height {
            return None;
        }

        // Pass 1 — strict never-upscale. Pick the coarsest overview that still
        // has at least as many source pixels as the output (least data read, no
        // upscaling). Overviews are sorted largest-first and both axes shrink
        // monotonically across levels, so the qualifying levels are a prefix:
        // once an axis falls short, every coarser level falls short too, so we
        // can stop. This leaves every output an overview *can* satisfy selected
        // exactly as before — no change to mid-zoom selection.
        let mut best: Option<&OverviewLevel> = None;
        for ov in &self.overviews {
            let ov_gt = self.overview_geo_transform(ov);
            match pixels(&ov_gt) {
                Some((cols, rows)) if cols >= output_width && rows >= output_height => {
                    best = Some(ov);
                }
                // Stop at the first level that doesn't qualify. Overviews are
                // visited finest-first and both reasons to fall here are monotone
                // in that direction: a level with too few source pixels is only
                // followed by coarser (even smaller) levels, and a level whose
                // bbox maps to < 1 pixel is only followed by coarser (even more
                // sub-pixel) levels — so no later level can qualify either.
                _ => break,
            }
        }
        if best.is_some() {
            return best;
        }

        // Pass 2 — bounded upscale at the cliff. The output is larger than the
        // biggest overview but (per the early return above) smaller than full
        // resolution. A strict never-upscale rule falls straight through to the
        // full-resolution IFD here — and on the production FMI composite (base
        // 4963×7316, biggest overview 2481 px) a 2650-px-wide retina GetMap then
        // decoded the entire 36 MP base (measured ~770 ms) instead of the 9 MP
        // overview (~350 ms), for what is only a 1.07× upscale. Live, render
        // jumped from 348 ms at 2481 px to 653 ms at 2550 px.
        //
        // So accept the biggest overview as long as the implied upscale stays
        // within MIN_OVERVIEW_FRACTION (the resample is nearest-neighbour, so an
        // upscale is blocky pixel replication — bounded to keep it tolerable).
        // Beyond that bound the output is at/near native resolution, where full
        // resolution is genuinely the better source, so return None and let the
        // caller read it. This confines full-resolution decodes to ~native-res
        // requests instead of every retina viewport just above an overview.
        const MIN_OVERVIEW_FRACTION: f64 = 0.5; // accept up to a 2× nearest-neighbour upscale
        let largest = self.overviews.first()?;
        let (cols, rows) = pixels(&self.overview_geo_transform(largest))?;
        let min_cols = (output_width as f64 * MIN_OVERVIEW_FRACTION).ceil() as u32;
        let min_rows = (output_height as f64 * MIN_OVERVIEW_FRACTION).ceil() as u32;
        if cols >= min_cols && rows >= min_rows {
            Some(largest)
        } else {
            None
        }
    }

    /// Build a GeoTransform for an overview level.
    ///
    /// The overview covers the same geographic extent as the full resolution,
    /// but with larger pixels.
    pub fn overview_geo_transform(&self, overview: &OverviewLevel) -> GeoTransform {
        let x_scale = self.width as f64 / overview.width as f64;
        let y_scale = self.height as f64 / overview.height as f64;
        GeoTransform {
            origin_x: self.geo_transform.origin_x,
            origin_y: self.geo_transform.origin_y,
            pixel_width: self.geo_transform.pixel_width * x_scale,
            pixel_height: self.geo_transform.pixel_height * y_scale,
            width: overview.width,
            height: overview.height,
            crs: self.geo_transform.crs.clone(),
        }
    }

    /// Whether the file has the band at the 0-based `band_index` (#34).
    /// Indexing a sample past the pixel's own would read the next pixel's.
    pub(crate) fn has_band(&self, band_index: usize) -> bool {
        band_index < self.samples_per_pixel as usize
    }

    /// Samples a chunk holds per pixel: every band's, or in separate planes
    /// one band's.
    pub(crate) fn chunk_samples(&self) -> u32 {
        if self.planar {
            1
        } else {
            self.samples_per_pixel
        }
    }

    /// `(samples per pixel, the band's place among them)` in a chunk with
    /// the band at `band_index` ([`band_chunk`]).
    fn chunk_layout(&self, band_index: usize) -> (usize, usize) {
        if self.planar {
            (1, 0)
        } else {
            (self.samples_per_pixel as usize, band_index)
        }
    }

    /// The chunk holding the band at `band_index` of tile (`tile_row`,
    /// `tile_col`): in separate planes, the tile of that band's own plane.
    fn band_chunk(
        &self,
        tile_row: u32,
        tile_col: u32,
        band_index: usize,
    ) -> Result<u32, DataServerError> {
        let tile = safe_tile_index(tile_row, self.tiles_across, tile_col)?;
        let first = plane_start(self.planar, self.tiles_across, self.tiles_down, band_index);
        first
            .and_then(|first| u32::try_from(first).ok()?.checked_add(tile))
            .ok_or_else(|| DataServerError::Engine("Tile index overflow".into()))
    }

    /// Apply config overrides for nodata, scale, and offset.
    /// Config values take precedence over file-embedded values.
    pub fn apply_overrides(
        &mut self,
        nodata: Option<f64>,
        scale: Option<f64>,
        offset: Option<f64>,
    ) {
        if let Some(nd) = nodata {
            self.nodata = Some(nd);
        }
        if let Some(s) = scale {
            self.scale = Some(s);
        }
        if let Some(o) = offset {
            self.offset = Some(o);
        }
    }
}

/// Map one raw sample to the output value: `None` for nodata/NaN, else the
/// physical (scale/offset-applied) value. The nodata comparison is against
/// the RAW (pre-scale) value, matching the old full-tile decode.
#[inline]
fn raw_sample_to_value(raw: f64, metadata: &TiffMetadata) -> Option<f64> {
    if raw.is_nan() || metadata.is_nodata_raw(raw) {
        None
    } else {
        Some(metadata.to_physical(raw))
    }
}

/// Read the raw sample at interleaved index `sample_idx` from a decoded
/// native chunk. `None` if the index is out of bounds (clipped edge tile).
/// Errs on sample types the engine doesn't support (same set the old
/// full-tile decode accepted: U8/U16/I16/F32/F64).
fn raw_sample_at(
    chunk: &DecodingResult,
    sample_idx: usize,
) -> Result<Option<f64>, DataServerError> {
    let raw = match chunk {
        DecodingResult::U8(data) => data.get(sample_idx).map(|&v| v as f64),
        DecodingResult::U16(data) => data.get(sample_idx).map(|&v| v as f64),
        DecodingResult::I16(data) => data.get(sample_idx).map(|&v| v as f64),
        DecodingResult::F32(data) => data.get(sample_idx).map(|&v| v as f64),
        DecodingResult::F64(data) => data.get(sample_idx).copied(),
        _ => return Err(DataServerError::Engine("Unsupported data type".into())),
    };
    Ok(raw)
}

/// Extract tile layout info from a decoder for remote range-read access.
fn extract_tile_info(
    decoder: &mut DecoderWrapper,
    metadata: &TiffMetadata,
) -> Option<RemoteTileInfo> {
    let tile_offsets = extract_u64_list(&decoder.get_tag(Tag::TileOffsets).ok()?)?;
    let tile_byte_counts = extract_u64_list(&decoder.get_tag(Tag::TileByteCounts).ok()?)?;

    if tile_offsets.is_empty() || tile_offsets.len() != tile_byte_counts.len() {
        return None;
    }

    let compression_code = read_tag_u32(decoder, Tag::Compression).unwrap_or(1);
    let compression = match compression_code {
        1 => TiffCompression::None,
        5 => TiffCompression::Lzw,
        8 | 32946 => TiffCompression::Deflate,
        _ => return None, // unsupported compression — caller falls back to full download
    };

    let bits_per_sample = read_tag_u32(decoder, Tag::BitsPerSample).unwrap_or(8) as u16;
    let sample_format = read_tag_u32(decoder, Tag::SampleFormat).unwrap_or(1);
    // An unsupported sample type: the caller falls back to a full download.
    let sample_type = SampleType::from_tags(bits_per_sample, sample_format)?;

    let predictor = read_tag_u32(decoder, Tag::Predictor).unwrap_or(1) as u16;
    if predictor > 2 {
        return None; // floating point prediction not supported
    }

    Some(RemoteTileInfo {
        tile_offsets,
        tile_byte_counts,
        compression,
        sample_type,
        predictor,
        big_endian: decoder.0.byte_order() == tiff::tags::ByteOrder::BigEndian,
        tile_width: metadata.tile_width,
        tile_height: metadata.tile_height,
        generation: RemoteTileInfo::next_generation(),
    })
}

/// Extract tile info from the currently-selected IFD (for overview levels).
fn extract_tile_info_at_level(
    decoder: &mut DecoderWrapper,
    tile_width: u32,
    tile_height: u32,
) -> Option<RemoteTileInfo> {
    let tile_offsets = extract_u64_list(&decoder.get_tag(Tag::TileOffsets).ok()?)?;
    let tile_byte_counts = extract_u64_list(&decoder.get_tag(Tag::TileByteCounts).ok()?)?;

    if tile_offsets.is_empty() || tile_offsets.len() != tile_byte_counts.len() {
        return None;
    }

    let compression_code = read_tag_u32(decoder, Tag::Compression).unwrap_or(1);
    let compression = match compression_code {
        1 => TiffCompression::None,
        5 => TiffCompression::Lzw,
        8 | 32946 => TiffCompression::Deflate,
        _ => return None,
    };

    let bits_per_sample = read_tag_u32(decoder, Tag::BitsPerSample).unwrap_or(8) as u16;
    let sample_format = read_tag_u32(decoder, Tag::SampleFormat).unwrap_or(1);
    let sample_type = SampleType::from_tags(bits_per_sample, sample_format)?;

    let predictor = read_tag_u32(decoder, Tag::Predictor).unwrap_or(1) as u16;
    if predictor > 2 {
        return None;
    }

    Some(RemoteTileInfo {
        tile_offsets,
        tile_byte_counts,
        compression,
        sample_type,
        predictor,
        big_endian: decoder.0.byte_order() == tiff::tags::ByteOrder::BigEndian,
        tile_width,
        tile_height,
        generation: RemoteTileInfo::next_generation(),
    })
}

/// Extract a Vec<u64> from a TIFF IFD Value (for TileOffsets/TileByteCounts).
fn extract_u64_list(value: &tiff::decoder::ifd::Value) -> Option<Vec<u64>> {
    match value {
        tiff::decoder::ifd::Value::List(items) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    tiff::decoder::ifd::Value::Unsigned(v) => result.push(*v as u64),
                    tiff::decoder::ifd::Value::UnsignedBig(v) => result.push(*v),
                    tiff::decoder::ifd::Value::Short(v) => result.push(*v as u64),
                    _ => return None,
                }
            }
            Some(result)
        }
        tiff::decoder::ifd::Value::Unsigned(v) => Some(vec![*v as u64]),
        tiff::decoder::ifd::Value::UnsignedBig(v) => Some(vec![*v]),
        _ => None,
    }
}

/// Decompress raw tile bytes based on compression type.
/// Enforces MAX_DECODED_TILE_BYTES to prevent decompression bombs.
fn decompress_tile(
    compressed: &[u8],
    compression: TiffCompression,
    expected: usize,
) -> Result<Vec<u8>, DataServerError> {
    if expected > MAX_DECODED_TILE_BYTES {
        return Err(DataServerError::Engine(
            "Decoded tile exceeds size limit".into(),
        ));
    }
    let mut output = vec![0; expected + 1];
    let written = match compression {
        TiffCompression::None => {
            if compressed.len() != expected {
                return Err(DataServerError::Engine(
                    "Invalid uncompressed tile length".into(),
                ));
            }
            output[..expected].copy_from_slice(compressed);
            expected
        }
        TiffCompression::Deflate => {
            use std::io::Read;
            let mut decoder = flate2::read::ZlibDecoder::new(compressed);
            let mut written = 0;
            while written < output.len() {
                let n = decoder.read(&mut output[written..]).map_err(|e| {
                    DataServerError::Engine(format!("Deflate decompression failed: {e}"))
                })?;
                if n == 0 {
                    break;
                }
                written += n;
            }
            written
        }
        TiffCompression::Lzw => {
            let mut decoder =
                weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
            let (mut input, mut written) = (0, 0);
            loop {
                let result = decoder.decode_bytes(&compressed[input..], &mut output[written..]);
                input += result.consumed_in;
                written += result.consumed_out;
                let status = result.status.map_err(|e| {
                    DataServerError::Engine(format!("LZW decompression failed: {e}"))
                })?;
                if matches!(status, weezl::LzwStatus::Done) || written == output.len() {
                    break;
                }
                if result.consumed_in == 0 && result.consumed_out == 0 {
                    return Err(DataServerError::Engine("Truncated LZW tile".into()));
                }
            }
            written
        }
    };
    if written != expected {
        return Err(DataServerError::Engine(
            "Decoded tile length does not match metadata".into(),
        ));
    }
    output.truncate(written);
    Ok(output)
}

/// Undo horizontal differencing (TIFF predictor 2) in little-endian tile
/// rows: each sample was stored less the same band's sample of the pixel
/// before it, as an integer of the sample's own width, float samples too
/// (libtiff's `horAcc8` to `horAcc64`).
fn undo_horizontal_predictor(
    data: &mut [u8],
    tile_width: u32,
    samples_per_pixel: usize,
    bytes_per_sample: usize,
) {
    /// Add to each `N`-byte sample of `row` the one `step` bytes before it.
    fn accumulate<const N: usize>(
        row: &mut [u8],
        step: usize,
        add: fn([u8; N], [u8; N]) -> [u8; N],
    ) {
        for at in (step..=row.len().saturating_sub(N)).step_by(N) {
            let sample = |at: usize| row[at..at + N].try_into().expect("N bytes");
            let sum = add(sample(at), sample(at - step));
            row[at..at + N].copy_from_slice(&sum);
        }
    }
    macro_rules! wrapping {
        ($int:ty) => {
            |a, b| {
                <$int>::from_le_bytes(a)
                    .wrapping_add(<$int>::from_le_bytes(b))
                    .to_le_bytes()
            }
        };
    }
    let step = samples_per_pixel * bytes_per_sample;
    for row in data.chunks_mut((tile_width as usize * step).max(1)) {
        match bytes_per_sample {
            1 => accumulate::<1>(row, step, wrapping!(u8)),
            2 => accumulate::<2>(row, step, wrapping!(u16)),
            4 => accumulate::<4>(row, step, wrapping!(u32)),
            _ => accumulate::<8>(row, step, wrapping!(u64)),
        }
    }
}

/// Extract one band of a raw (decompressed, predictor-undone) little-endian
/// tile into a native one-band chunk. Nodata mapping and scale/offset are
/// left to the window copy, so the cached chunk serves any window (#468).
fn decode_raw_band(
    raw: &[u8],
    sample_type: SampleType,
    samples_per_pixel: usize,
    band_index: usize,
) -> Result<DecodingResult, DataServerError> {
    let bps = sample_type.bytes_per_sample();
    let sample_stride = bps * samples_per_pixel; // bytes per pixel (all bands)
    let band_byte_offset = band_index * bps;

    // Validate buffer is large enough for at least one pixel
    if sample_stride == 0 {
        return Err(DataServerError::Engine(
            "Invalid tile: zero sample stride".into(),
        ));
    }
    let pixel_count = raw.len() / sample_stride;

    // Validate that every pixel access is within bounds (last pixel's last byte)
    if pixel_count > 0 {
        let last_offset = (pixel_count - 1) * sample_stride + band_byte_offset + bps;
        if last_offset > raw.len() {
            return Err(DataServerError::Engine(format!(
                "Truncated tile data: need {} bytes for {} pixels but got {}",
                last_offset,
                pixel_count,
                raw.len()
            )));
        }
    }

    let samples = raw
        .chunks_exact(sample_stride)
        .map(|pixel| &pixel[band_byte_offset..band_byte_offset + bps]);
    Ok(match sample_type {
        SampleType::U8 => DecodingResult::U8(samples.map(|b| b[0]).collect()),
        SampleType::U16 => {
            DecodingResult::U16(samples.map(|b| u16::from_le_bytes([b[0], b[1]])).collect())
        }
        SampleType::I16 => {
            DecodingResult::I16(samples.map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
        }
        SampleType::F32 => DecodingResult::F32(
            samples
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect(),
        ),
        SampleType::F64 => DecodingResult::F64(
            samples
                .map(|b| f64::from_le_bytes(b.try_into().expect("8-byte sample")))
                .collect(),
        ),
    })
}

/// Decoded-chunk cache scope for a remote object read through `cache`'s
/// engine (#468), in the layout `tile_info` came from (#1055). `None`
/// without a tile cache: nothing names the namespace.
fn remote_scope(
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    tile_info: &RemoteTileInfo,
    band_index: usize,
) -> Option<crate::decoded_cache::FileScope> {
    cache.map(|c| {
        crate::decoded_cache::FileScope::remote(
            file_path.to_string_lossy().as_ref(),
            c.namespace(),
            tile_info.generation,
            band_index,
        )
    })
}

/// Read and decode a tile from a remote source via byte-range read.
/// If a tile cache is provided, the decoded chunk is looked up first, then the
/// compressed bytes, and both store what they miss.
/// `band_index` selects which band (0-based) for multi-band files.
#[allow(clippy::too_many_arguments)]
fn read_remote_chunk(
    store: &ds_storage::DataStore,
    obj_path: &ds_storage::object_store::path::Path,
    tile_info: &RemoteTileInfo,
    metadata: &TiffMetadata,
    chunk_index: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
    ifd_index: u16,
    // Runtime handle to drive the fetch on when called from a non-Tokio
    // (rayon) thread; `None` for callers already on a runtime worker. See #222.
    handle: Option<&tokio::runtime::Handle>,
    health: &ObjectHealth,
) -> Result<RemoteTile, TileReadError> {
    read_encoded_chunk(
        tile_info,
        metadata,
        chunk_index,
        cache,
        remote_scope(cache, file_path, tile_info, band_index).as_ref(),
        file_path,
        band_index,
        ifd_index,
        &|range| fetch_tile_range(health, || read_object_range(store, obj_path, range, handle)),
    )
}

/// One range of an object-store object, a refusal no retry can change
/// answered as such (#1074).
fn read_object_range(
    store: &ds_storage::DataStore,
    obj_path: &ds_storage::object_store::path::Path,
    range: std::ops::Range<usize>,
    handle: Option<&tokio::runtime::Handle>,
) -> Result<RangeAnswer, DataServerError> {
    match handle {
        Some(h) => store.get_range_or_refusal_on(obj_path, range, h),
        None => store.get_range_or_refusal(obj_path, range),
    }
    .map_err(range_read_error)
}

/// Shared decoder/cache path for individual and coalesced remote ranges.
/// `cache` is the compressed cache this function checks itself (`None` when
/// the caller's `fetch_range` does); `decoded` is the decoded-chunk scope.
/// `fetch_range` classes its own failures (a failed read is a
/// [`TileReadError::Fetch`], a refused one [`TileReadError::Refused`]); a
/// short body is a fetch failure too, and bytes that arrived but do not
/// decode are a [`TileReadError::Decode`] (#1051).
#[allow(clippy::too_many_arguments)]
fn read_encoded_chunk(
    tile_info: &RemoteTileInfo,
    metadata: &TiffMetadata,
    chunk_index: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    decoded: Option<&crate::decoded_cache::FileScope>,
    file_path: &Path,
    band_index: usize,
    ifd_index: u16,
    fetch_range: &impl Fn(std::ops::Range<usize>) -> Result<Bytes, TileReadError>,
) -> Result<RemoteTile, TileReadError> {
    let idx = chunk_index as usize;
    let (raw_size, bytes, offset, byte_count) =
        remote_chunk_layout(tile_info, metadata.chunk_samples(), idx)
            .map_err(TileReadError::Fatal)?;

    if byte_count == 0 {
        // Empty tile — return all nodata.
        // This is normal for COG tiles outside the data extent, but could also
        // indicate truncated tile offset arrays from an undersized header read.
        tracing::trace!(
            "Tile {} has byte_count=0 (offset={}), returning nodata",
            idx,
            offset
        );
        return Ok(RemoteTile::NODATA);
    }

    // The WMS meta-tile loop decodes each hot tile several times per frame:
    // a decoded hit skips the compressed lookup, decompression and admission.
    if let Some(chunk) = decoded.and_then(|d| crate::decoded_cache::get(d, ifd_index, chunk_index))
    {
        return Ok(RemoteTile {
            chunk: Some(chunk),
            _permit: None,
        });
    }
    let permit = BUDGET.reserve(bytes as u64).map_err(TileReadError::Fatal)?;

    // Sanity check: offset 0 for a non-first tile is suspicious (likely truncated header)
    if offset == 0 && idx > 0 {
        tracing::warn!(
            "Tile {} has offset=0 (suspicious for non-first tile, possible truncated header)",
            idx
        );
    }

    // Validate range doesn't overflow
    let end = offset.checked_add(byte_count).ok_or_else(|| {
        TileReadError::Fatal(DataServerError::Engine(format!(
            "Tile {} byte range overflow: offset={} + count={}",
            idx, offset, byte_count
        )))
    })?;

    // Check cache for compressed bytes (keyed by file, layout, chunk and IFD level)
    let generation = tile_info.generation;
    let cached = cache.and_then(|c| c.get(file_path, generation, chunk_index, ifd_index));
    let compressed = match cached {
        Some(cached) => cached,
        None => {
            // The miss's cost (#1314): a failed fetch drops it.
            let fill = cache.map(crate::cache::SourceTileCache::fill_timer);
            let fetched = fetch_range(offset..end)?;
            // A short body is bytes that did not arrive: a fetch failure.
            if fetched.len() != byte_count {
                return Err(TileReadError::Fetch(DataServerError::Engine(format!(
                    "Tile {} truncated: requested {} bytes, got {}",
                    idx,
                    byte_count,
                    fetched.len()
                ))));
            }
            if let Some(c) = cache {
                c.insert(
                    file_path,
                    generation,
                    chunk_index,
                    ifd_index,
                    fetched.clone(),
                );
            }
            if let Some(fill) = fill {
                fill.finish();
            }
            fetched
        }
    };

    let mut raw = decompress_tile(&compressed, tile_info.compression, raw_size)
        .map_err(TileReadError::Decode)?;
    let (samples, band) = metadata.chunk_layout(band_index);
    let bytes_per_sample = tile_info.sample_type.bytes_per_sample();

    if tile_info.big_endian && bytes_per_sample > 1 {
        for sample in raw.chunks_exact_mut(bytes_per_sample) {
            sample.reverse();
        }
    }
    if tile_info.predictor == 2 {
        undo_horizontal_predictor(&mut raw, tile_info.tile_width, samples, bytes_per_sample);
    }

    let chunk = Arc::new(
        decode_raw_band(&raw, tile_info.sample_type, samples, band)
            .map_err(TileReadError::Decode)?,
    );
    if let Some(decoded) = decoded {
        crate::decoded_cache::insert(decoded, ifd_index, chunk_index, Arc::clone(&chunk));
    }
    Ok(RemoteTile {
        chunk: Some(chunk),
        _permit: Some(permit),
    })
}

/// Fetch a byte range from an HTTP URL using reqwest. A refusal no retry
/// can change is an error here; [`read_http_range_answer`] answers it.
fn read_http_range(
    http: &reqwest::Client,
    url: &str,
    range: std::ops::Range<usize>,
    // Runtime handle to drive the request on when called from a non-Tokio
    // (rayon) thread; `None` for callers already on a runtime worker. See #222.
    handle: Option<&tokio::runtime::Handle>,
) -> Result<Bytes, DataServerError> {
    match read_http_range_answer(http, url, range, handle)? {
        RangeAnswer::Read(bytes) => Ok(bytes),
        RangeAnswer::Refused(refusal) => Err(DataServerError::Engine(format!(
            "HTTP range read refused: {refusal}"
        ))),
    }
}

/// Fetch a byte range from an HTTP URL using reqwest, typed as the object
/// store's [`ds_storage::DataStore::get_range_or_refusal`] is (#1074): a 404,
/// a 401/403 and a 416 are refusals, and so is a 206 whose `Content-Range`
/// names a total size that ends before the range. Any other failure is an
/// `Err`: a host that answered 429, 502, 503 or 504 an `Unavailable` one, as
/// a store that kept answering so is ([`http_status_error`], #1523).
fn read_http_range_answer(
    http: &reqwest::Client,
    url: &str,
    range: std::ops::Range<usize>,
    handle: Option<&tokio::runtime::Handle>,
) -> Result<RangeAnswer, DataServerError> {
    ds_core::deadline::check()?;
    let deadline = ds_core::deadline::current();
    let range_header = format!("bytes={}-{}", range.start, range.end.saturating_sub(1));
    let url_owned = url.to_string();
    let fut = async {
        let resp = http
            .get(&url_owned)
            .header(reqwest::header::RANGE, &range_header)
            .send()
            .await
            .map_err(|e| {
                DataServerError::Engine(format!(
                    "HTTP range read failed: {}",
                    ds_core::redact::error_chain(&e.without_url())
                ))
            })?;
        if let Some(refusal) = http_range_refusal(&resp, &range) {
            return Ok(RangeAnswer::Refused(refusal));
        }
        if !resp.status().is_success() {
            return Err(http_status_error("HTTP range read", resp.status()));
        }
        let limit = range.end.saturating_sub(range.start);
        Ok(RangeAnswer::Read(read_range_body(resp, limit).await?))
    };
    let fut = async {
        if let Some(deadline) = deadline {
            tokio::time::timeout_at(deadline.into(), fut)
                .await
                .map_err(|_| DataServerError::DeadlineExceeded)?
        } else {
            fut.await
        }
    };
    match handle {
        Some(h) => h.block_on(fut),
        None => block_on_async(fut),
    }
}

/// The refusal no retry can change in an HTTP answer to a request for
/// `range` (#1074), as the object store's
/// [`ds_storage::DataStore::get_range_or_refusal`] types it: a 404, a
/// 401/403, a 416, or a 206 whose `Content-Range` names a total size that
/// ends before the range. One home for tile reads and STAC header reads.
fn http_range_refusal(
    resp: &reqwest::Response,
    range: &std::ops::Range<usize>,
) -> Option<RangeRefusal> {
    match resp.status() {
        reqwest::StatusCode::NOT_FOUND => Some(RangeRefusal::NotFound),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            Some(RangeRefusal::Forbidden)
        }
        reqwest::StatusCode::RANGE_NOT_SATISFIABLE => Some(RangeRefusal::Truncated),
        reqwest::StatusCode::PARTIAL_CONTENT
            if content_range_total(resp.headers()).is_some_and(|n| n < range.end as u64) =>
        {
            Some(RangeRefusal::Truncated)
        }
        _ => None,
    }
}

/// A direct HTTP read that `status` failed, typed as the object store types
/// its own (#1523): `Unavailable` when the host answered 429, 502, 503 or
/// 504 ([`ds_storage::is_unavailable_status`]), which every API answers 503
/// `SourceUnavailable` with `Retry-After: 10`; any other status an `Engine`
/// error. One home for STAC tile and header reads, HEADs and downloads.
pub(crate) fn http_status_error(read: &str, status: reqwest::StatusCode) -> DataServerError {
    let detail = format!("{read} returned {status}");
    if ds_storage::is_unavailable_status(status.as_u16()) {
        DataServerError::Unavailable(detail)
    } else {
        DataServerError::Engine(detail)
    }
}

/// The body of an HTTP answer to a range request, at most `limit` bytes,
/// streamed with that cap even when the origin omits `Content-Length` or
/// ignores `Range`: more is an error.
async fn read_range_body(resp: reqwest::Response, limit: usize) -> Result<Bytes, DataServerError> {
    read_body_within(resp, limit)
        .await
        .map_err(|e| {
            DataServerError::Engine(format!(
                "Failed to read body: {}",
                ds_core::redact::error_chain(&e)
            ))
        })?
        .ok_or_else(|| DataServerError::Engine("HTTP range body exceeds requested size".into()))
}

/// The body of an HTTP answer if it holds at most `limit` bytes, else
/// `None`: refused on a `Content-Length` over the cap before any of it is
/// read, and otherwise as soon as the bytes read pass the cap, so an origin
/// that omits or understates the length is held to it too. The buffer starts
/// at the stated length. One home for range reads, STAC asset downloads and
/// STAC pages.
pub(crate) async fn read_body_within(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<Option<Bytes>, reqwest::Error> {
    let stated = resp.content_length();
    if stated.is_some_and(|n| n > limit as u64) {
        return Ok(None);
    }
    // At most `limit`, checked above.
    let mut data = Vec::with_capacity(stated.map_or(0, |n| n as usize));
    while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
        if chunk.len() > limit - data.len() {
            return Ok(None);
        }
        data.extend_from_slice(&chunk);
    }
    Ok(Some(Bytes::from(data)))
}

/// The object's total size a `Content-Range: bytes a-b/total` header names.
fn content_range_total(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    value
        .trim()
        .strip_prefix("bytes ")?
        .split_once('/')?
        .1
        .parse()
        .ok()
}

/// Fetch an encoded byte range of a remote COG for the poll-cycle pre-warm
/// (#1004), on a blocking-pool thread of the runtime `handle` belongs to:
/// the explicit-handle storage bridge for an object store, the direct HTTP
/// range read for a STAC asset. No request deadline is in scope there, so the
/// background timeouts apply (the store's own, the STAC client's). Local and
/// in-memory sources have nothing to fetch.
pub(crate) fn fetch_encoded_range(
    source: &DataSource,
    range: std::ops::Range<usize>,
    handle: &tokio::runtime::Handle,
) -> Result<Bytes, DataServerError> {
    match source {
        DataSource::Remote { store, path, .. } => store.get_range_on(path, range, handle),
        DataSource::HttpDirect { url, http, .. } => read_http_range(http, url, range, Some(handle)),
        DataSource::LocalFile { .. } | DataSource::InMemory(_) => Err(DataServerError::Engine(
            "Encoded range reads need a remote source".into(),
        )),
    }
}

/// Read and decode a tile from an HTTP source via byte-range read (reqwest).
/// Mirrors `read_remote_chunk` but uses `read_http_range` instead of object_store.
#[allow(clippy::too_many_arguments)]
fn read_http_chunk(
    http: &reqwest::Client,
    url: &str,
    tile_info: &RemoteTileInfo,
    metadata: &TiffMetadata,
    chunk_index: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
    ifd_index: u16,
    // Runtime handle for the fetch when on a non-Tokio (rayon) thread; `None`
    // for callers already on a runtime worker. See #222.
    handle: Option<&tokio::runtime::Handle>,
    health: &ObjectHealth,
) -> Result<RemoteTile, TileReadError> {
    read_encoded_chunk(
        tile_info,
        metadata,
        chunk_index,
        cache,
        remote_scope(cache, file_path, tile_info, band_index).as_ref(),
        file_path,
        band_index,
        ifd_index,
        &|range| fetch_tile_range(health, || read_http_range_answer(http, url, range, handle)),
    )
}

/// Read a single pixel value from a GeoTIFF at a given pixel coordinate.
/// For remote sources, `cache` enables compressed tile caching and `file_path`
/// identifies the file in the cache. A remote tile read follows the map
/// path's policy ([`read_remote_chunk_with_retry`], #1051): a fetch that still
/// fails after its retries is an error, never a `None` value: `Unavailable`
/// from a store that kept answering 429, 502, 503 or 504 (#1523), else
/// `ResourceExhausted`, as a forbidden range is; a gone object's range is
/// `None` (#1074).
/// `band_index` selects which band (0-based) for multi-band files; one the
/// file does not have is nodata, with nothing read (#34).
pub fn read_pixel(
    source: &DataSource,
    metadata: &TiffMetadata,
    col: u32,
    row: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
) -> Result<Option<f64>, DataServerError> {
    if !metadata.has_band(band_index) {
        return Ok(None);
    }
    let tile_col = col / metadata.tile_width;
    let tile_row = row / metadata.tile_height;
    let chunk_index = metadata.band_chunk(tile_row, tile_col, band_index)?;

    let local_col = col % metadata.tile_width;
    let local_row = row % metadata.tile_height;

    // The row stride of the decoded tile depends on the source: the local
    // `tiff`-crate decode clips the rightmost tile column of its padding (stride
    // = clipped width), while the remote/HTTP path decodes the full padded raw
    // tile (stride = tile_width) of one band. Indexing with the wrong stride
    // reads a sheared pixel in the last tile column (#458).
    let tile = match source {
        DataSource::Remote {
            store,
            path,
            tile_info,
            health,
        } => read_remote_chunk_with_retry(
            || {
                read_remote_chunk(
                    store,
                    path,
                    tile_info,
                    metadata,
                    chunk_index,
                    cache,
                    file_path,
                    band_index,
                    0,    // full resolution IFD
                    None, // single-pixel read: caller is already on a runtime worker
                    health,
                )
            },
            tile_row,
            tile_col,
            chunk_index,
        )?,
        DataSource::HttpDirect {
            url,
            http,
            tile_info,
            health,
        } => read_remote_chunk_with_retry(
            || {
                read_http_chunk(
                    http,
                    url,
                    tile_info,
                    metadata,
                    chunk_index,
                    cache,
                    file_path,
                    band_index,
                    0,    // full resolution IFD
                    None, // single-pixel read: caller is already on a runtime worker
                    health,
                )
            },
            tile_row,
            tile_col,
            chunk_index,
        )?,
        _ => {
            // Local/in-memory: read the decoded chunk (memoized for local
            // files, #463) and pull the single sample straight from the
            // native buffer — no full-tile boxing for one pixel.
            let scope = source.decoded_cache_scope()?;
            let mut decoder = None;
            let chunk = read_chunk_cached(source, &scope, 0, chunk_index, &mut decoder)?;
            let stride = local_tile_data_width(metadata, tile_col);
            let (samples, band) = metadata.chunk_layout(band_index);
            let sample_idx = (local_row as usize * stride + local_col as usize) * samples + band;
            return Ok(raw_sample_at(&chunk, sample_idx)?
                .and_then(|raw| raw_sample_to_value(raw, metadata)));
        }
    };

    let Some(chunk) = tile.chunk else {
        return Ok(None);
    };
    let sample_idx = local_row as usize * metadata.tile_width as usize + local_col as usize;
    Ok(raw_sample_at(&chunk, sample_idx)?.and_then(|raw| raw_sample_to_value(raw, metadata)))
}

/// Default ceiling on concurrent remote-tile fetches when
/// `MC_COG_TILE_CONCURRENCY` is unset.
///
/// A cold full-viewport WMS GetMap over a remote COG fetches all covering tiles
/// through [`TILE_FETCH_POOL`], so the pool's thread count is the number of
/// byte-range reads in flight at once. The work is **I/O-bound** — each worker
/// blocks on a network range read (driven on the captured runtime handle), then
/// spends a short CPU burst decoding the tile — so the right ceiling is set by
/// remote round-trip latency, not CPU cores. Measured against the live OPERA
/// pan-European COG on CloudFerro S3 (2026-06-14): a 1900×1100 EPSG:3857 cold
/// render fetches 70 tiles; at the old cap of 5 that serialized into ~14 waves
/// (~127 ms/wave ≈ 1.78 s in the tile loop, 96% of a 1.84 s render). 16 cuts
/// that to ~5 waves. The threads are mostly parked on the network, so a count
/// above the core count is fine; raise it further for high-latency stores.
const DEFAULT_TILE_CONCURRENCY: usize = 16;

/// Hard safety ceiling on the resolved tile-fetch concurrency.
///
/// `MC_COG_TILE_CONCURRENCY` feeds `rayon::ThreadPoolBuilder::num_threads`
/// inside the [`TILE_FETCH_POOL`] `LazyLock`. A fat-fingered value (e.g. a
/// `100000` typo) would make the OS refuse to spawn that many threads, the
/// `build().expect(...)` would panic *inside the static initialiser*, poison
/// the `LazyLock`, and then **every** later request that touches the pool would
/// panic too — an unrecoverable crash from one bad env var. Clamping to this
/// ceiling keeps the process alive; 1024 is far above any useful I/O fan-out
/// yet trivially creatable.
const MAX_TILE_CONCURRENCY: usize = 1024;

/// Pure parse of `MC_COG_TILE_CONCURRENCY`: `Some(n)` is an applied override
/// clamped into `[1, MAX_TILE_CONCURRENCY]`; `None` means fall back to
/// [`DEFAULT_TILE_CONCURRENCY`] (unset, non-numeric, or zero). Returning an
/// `Option` lets the pool initialiser report whether an override actually took
/// effect — the resolved value alone is ambiguous (an override of 16 and the
/// compiled default 16 are indistinguishable in a log line).
fn parse_tile_concurrency(raw: Option<&str>) -> Option<usize> {
    raw.and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .map(|n| n.min(MAX_TILE_CONCURRENCY))
}

/// Shared rayon thread pool for parallel tile fetching.
/// Avoids the overhead of creating a new pool per request (~10-50us each).
/// Sized once on first use (the first remote-COG render); the resolved thread
/// count and its source are logged there so operators can confirm an
/// `MC_COG_TILE_CONCURRENCY` override took effect.
static TILE_FETCH_POOL: LazyLock<rayon::ThreadPool> =
    LazyLock::new(|| {
        match parse_tile_concurrency(std::env::var("MC_COG_TILE_CONCURRENCY").ok().as_deref()) {
            Some(n) => build_tile_pool(n, "MC_COG_TILE_CONCURRENCY"),
            None => build_tile_pool(DEFAULT_TILE_CONCURRENCY, "default"),
        }
    });

/// Build the tile-fetch pool, degrading gracefully instead of poisoning the
/// [`TILE_FETCH_POOL`] `LazyLock`.
///
/// `rayon::ThreadPoolBuilder::build` can fail to spawn the requested threads for
/// reasons unrelated to the value being absurd — OS thread limits (`ulimit -u`,
/// a cgroup `pids.max`, container runtime caps) can refuse even a modest count
/// like 32 in a constrained pod. A bare `.expect()` there would panic *inside
/// the static initialiser*, poison the lock, and crash every subsequent
/// remote-COG render with no recovery path. Instead we **halve and retry** until
/// a pool builds, recovering whatever concurrency the OS does allow rather than
/// dropping straight to fully serial. A 1-thread pool needs exactly one
/// spawnable thread; if even that fails the process can't serve any request, so
/// the final panic is a genuinely unreachable last resort.
///
/// `source` ("MC_COG_TILE_CONCURRENCY" or "default") is logged so an operator
/// can tell an applied override from the compiled default — the count alone is
/// ambiguous.
fn build_tile_pool(requested: usize, source: &str) -> rayon::ThreadPool {
    tracing::info!(
        threads = requested,
        source,
        "initializing remote-COG tile fetch pool"
    );
    let mut threads = requested.max(1);
    loop {
        match rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("tile-fetch-{i}"))
            .build()
        {
            Ok(pool) => {
                if threads != requested {
                    tracing::warn!(
                        requested,
                        threads,
                        "tile fetch pool built below requested size (OS thread limit?); \
                         remote-COG fetches will use reduced concurrency"
                    );
                }
                return pool;
            }
            Err(e) if threads > 1 => {
                tracing::debug!(threads, error = %e, "tile fetch pool build failed; halving and retrying");
                threads /= 2;
            }
            Err(e) => panic!("failed to build even a single-thread tile fetch pool: {e}"),
        }
    }
}

/// How a source window holds a pixel: `Option<f64>` as EDR answers it, or
/// for a map `f64` with NaN for nodata, half the bytes (a value is never
/// NaN: [`raw_sample_to_value`]).
pub(crate) trait Pixel: Copy {
    const NODATA: Self;
    fn of(value: Option<f64>) -> Self;
}

impl Pixel for Option<f64> {
    const NODATA: Self = None;
    #[inline]
    fn of(value: Option<f64>) -> Self {
        value
    }
}

impl Pixel for f64 {
    const NODATA: Self = f64::NAN;
    #[inline]
    fn of(value: Option<f64>) -> Self {
        value.unwrap_or(f64::NAN)
    }
}

/// Source pixels per output pixel a map render reads without charging
/// [`BUDGET`]: 128 bytes a pixel of output, whose number the render budget
/// admitted. A level of a file with overviews holds under twice the output's
/// pixels on its tighter axis, so a view is 1 to 4 a pixel, and about 9
/// where its pixels are square in degrees at 68°N. Counted, those views
/// would take the budget from the tiles, and one another, and be refused
/// (#1614).
const UNCHARGED_SOURCE_PER_OUTPUT_PIXEL: usize = 16;

/// Reserve the source windows of a map render, `source` pixels of `bytes`
/// bytes together for `output` pixels, before any tile of them is read; held
/// until they are resampled. Only the pixels past
/// [`UNCHARGED_SOURCE_PER_OUTPUT_PIXEL`] are charged: what no output bounds,
/// a zoomed-out view of a file without the overview for it, up to
/// [`MAX_MAP_PIXELS`]. `ResourceExhausted` when they do not fit, as a
/// tile's are, with nothing fetched or decoded.
pub(crate) fn reserve_map_windows(
    source: usize,
    output: usize,
    bytes: usize,
) -> Result<Option<Permit>, DataServerError> {
    let excess =
        source.saturating_sub(output.saturating_mul(UNCHARGED_SOURCE_PER_OUTPUT_PIXEL)) as u64;
    if excess == 0 {
        return Ok(None);
    }
    BUDGET
        .reserve(excess.saturating_mul(bytes as u64))
        .map(Some)
}

/// A map window's pixels, nodata as `None`.
#[cfg(test)]
pub(crate) fn boxed(pixels: &[f64]) -> Vec<Option<f64>> {
    let value = |&v: &f64| (!v.is_nan()).then_some(v);
    pixels.iter().map(value).collect()
}

/// Read a bbox from a specific overview level for map rendering.
///
/// Uses the overview's tile layout and geometry. Falls back to full resolution
/// if the overview doesn't have tile info for remote sources.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_bbox_overview(
    source: &DataSource,
    metadata: &TiffMetadata,
    overview: &OverviewLevel,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
) -> Result<Vec<f64>, DataServerError> {
    let nx = (col_end - col_start) as usize;
    let ny = (row_end - row_start) as usize;
    let total_pixels = nx * ny;
    if !metadata.has_band(band_index) {
        return Ok(vec![f64::NODATA; total_pixels]);
    }

    // Build a temporary metadata for this overview level
    let ov_metadata = overview_metadata(metadata, overview);

    let tile_col_start = col_start / overview.tile_width;
    let tile_col_end = (col_end - 1) / overview.tile_width + 1;
    let tile_row_start = row_start / overview.tile_height;
    let tile_row_end = (row_end - 1) / overview.tile_height + 1;

    if let DataSource::Remote {
        store,
        path,
        health,
        ..
    } = source
    {
        let ov_tile_info = overview.tile_info.as_ref().ok_or_else(|| {
            DataServerError::Engine(format!(
                "Overview IFD {} has no tile info for remote source (header too small?)",
                overview.ifd_index
            ))
        })?;
        return read_bbox_parallel(
            store,
            path,
            health,
            ov_tile_info,
            &ov_metadata,
            col_start,
            row_start,
            col_end,
            row_end,
            tile_col_start,
            tile_col_end,
            tile_row_start,
            tile_row_end,
            cache,
            file_path,
            band_index,
            nx,
            total_pixels,
            overview.ifd_index as u16,
        );
    }

    if let DataSource::HttpDirect {
        url, http, health, ..
    } = source
    {
        let ov_tile_info = overview.tile_info.as_ref().ok_or_else(|| {
            DataServerError::Engine(format!(
                "Overview IFD {} has no tile info for remote source (header too small?)",
                overview.ifd_index
            ))
        })?;
        return read_bbox_parallel_http(
            http,
            url,
            health,
            ov_tile_info,
            &ov_metadata,
            col_start,
            row_start,
            col_end,
            row_end,
            tile_col_start,
            tile_col_end,
            tile_row_start,
            tile_row_end,
            cache,
            file_path,
            band_index,
            nx,
            total_pixels,
            overview.ifd_index as u16,
        );
    }

    // For local files, read the overview-IFD tiles through the decoded-chunk
    // cache (#463); the decoder is opened (and seeked) lazily, only when a
    // chunk actually needs decoding.
    let scope = source.decoded_cache_scope()?;
    let mut decoder: Option<DecoderWrapper> = None;

    let mut result = vec![f64::NODATA; total_pixels];

    for tile_row in tile_row_start..tile_row_end {
        for tile_col in tile_col_start..tile_col_end {
            let chunk_index = ov_metadata.band_chunk(tile_row, tile_col, band_index)?;
            let chunk = read_chunk_cached(
                source,
                &scope,
                overview.ifd_index as u16,
                chunk_index,
                &mut decoder,
            )?;

            copy_raw_tile_to_result(
                &chunk,
                &mut result,
                tile_col,
                tile_row,
                &ov_metadata,
                col_start,
                row_start,
                col_end,
                row_end,
                nx,
                local_tile_data_width(&ov_metadata, tile_col),
                ov_metadata.chunk_layout(band_index),
            )?;
        }
    }

    Ok(result)
}

/// Grid geometry of one overview level as a standalone [`TiffMetadata`]
/// (shared by the boxed and native window reads).
fn overview_metadata(metadata: &TiffMetadata, overview: &OverviewLevel) -> TiffMetadata {
    TiffMetadata {
        width: overview.width,
        height: overview.height,
        tile_width: overview.tile_width,
        tile_height: overview.tile_height,
        tiles_across: overview.tiles_across,
        tiles_down: overview.tiles_down,
        samples_per_pixel: metadata.samples_per_pixel,
        planar: overview.planar,
        geo_transform: metadata.overview_geo_transform(overview),
        nodata: metadata.nodata,
        scale: metadata.scale,
        offset: metadata.offset,
        sample_type: metadata.sample_type,
        overviews: Vec::new(),
        epsg: metadata.epsg,
    }
}

/// A raw-u8 source window for the render fast path (#206): samples exactly
/// as stored on disk, uncovered cells filled with the `nodata` sentinel.
pub struct U8Window {
    pub data: Vec<u8>,
    pub nodata: u8,
}

/// Native u8 window read for the map-render path (#206). Returns
/// `Ok(Some(window))` only when the whole read can stay in raw bytes:
/// a local/in-memory source (the remote paths decode per fetched tile and
/// keep the boxed pipeline), an exact-integer `nodata` sentinel in `0..=255`
/// (needed both to fill uncovered window cells and for the renderer's
/// LUT to mask exactly what `is_nodata_raw` masks), and every covering
/// chunk decoding to `DecodingResult::U8`. Anything else ⇒ `Ok(None)` and
/// the caller falls back to the boxed `Option<f64>` read — the fast path
/// must never change WHAT is rendered, only how it is represented.
#[allow(clippy::too_many_arguments)]
pub fn read_bbox_u8(
    source: &DataSource,
    metadata: &TiffMetadata,
    overview: Option<&OverviewLevel>,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    band_index: usize,
) -> Result<Option<U8Window>, DataServerError> {
    if matches!(
        source,
        DataSource::Remote { .. } | DataSource::HttpDirect { .. }
    ) || !metadata.has_band(band_index)
    {
        return Ok(None);
    }
    // The sentinel must be an exact integer in u8 range: `is_nodata_raw`
    // compares integer sentinels exactly, so `raw == nodata_u8` masks the
    // identical pixel set.
    let Some(nd) = metadata.nodata else {
        return Ok(None);
    };
    if !(nd.is_finite() && nd == nd.trunc() && (0.0..=255.0).contains(&nd)) {
        return Ok(None);
    }
    let nodata = nd as u8;

    let level_meta = match overview {
        Some(ov) => overview_metadata(metadata, ov),
        None => metadata.clone(),
    };
    let ifd_index = overview.map(|ov| ov.ifd_index as u16).unwrap_or(0);

    let nx = (col_end - col_start) as usize;
    let ny = (row_end - row_start) as usize;
    let total_pixels = nx * ny;
    // Mirror each boxed twin exactly (this function must be a drop-in
    // replacement, never a new failure mode): the full-res twin
    // `read_bbox_map` enforces `MAX_MAP_PIXELS`, but the overview twin
    // `read_bbox_overview` does NOT — the caller's overview selection
    // deliberately accepts an over-cap read of the coarsest overview as
    // "the smallest available source" rather than failing.
    if overview.is_none() {
        check_map_pixels(total_pixels)?;
    }

    let tile_col_start = col_start / level_meta.tile_width;
    let tile_col_end = (col_end - 1) / level_meta.tile_width + 1;
    let tile_row_start = row_start / level_meta.tile_height;
    let tile_row_end = (row_end - 1) / level_meta.tile_height + 1;

    let scope = source.decoded_cache_scope()?;
    let mut decoder: Option<DecoderWrapper> = None;
    let mut data = vec![nodata; total_pixels];

    for tile_row in tile_row_start..tile_row_end {
        for tile_col in tile_col_start..tile_col_end {
            let chunk_index = level_meta.band_chunk(tile_row, tile_col, band_index)?;
            let chunk = read_chunk_cached(source, &scope, ifd_index, chunk_index, &mut decoder)?;
            let DecodingResult::U8(raw) = chunk.as_ref() else {
                // Mixed / non-u8 chunks: abandon the fast path entirely.
                return Ok(None);
            };
            copy_u8_tile(
                raw,
                &mut data,
                tile_col,
                tile_row,
                &level_meta,
                col_start,
                row_start,
                col_end,
                row_end,
                nx,
                local_tile_data_width(&level_meta, tile_col),
                band_index,
            );
        }
    }

    Ok(Some(U8Window { data, nodata }))
}

/// Raw-byte twin of `copy_raw_samples`: same window/stride semantics
/// (including the clipped edge-tile stride, #458), but copies the u8
/// samples verbatim — no nodata mapping or scale/offset (both live in the
/// `RasterValues::U8` decode parameters).
#[allow(clippy::too_many_arguments)]
fn copy_u8_tile(
    data: &[u8],
    result: &mut [u8],
    tile_col: u32,
    tile_row: u32,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    nx: usize,
    tile_data_width: usize,
    band_index: usize,
) {
    let window = (col_start, row_start, col_end, row_end);
    let layout = metadata.chunk_layout(band_index);
    for_each_tile_row(
        data,
        result,
        (tile_col, tile_row),
        metadata,
        window,
        nx,
        tile_data_width,
        layout,
        |out, samples| match layout {
            (1, _) => out[..samples.len()].copy_from_slice(samples),
            (spp, _) => {
                for (out, sample) in out.iter_mut().zip(samples.iter().step_by(spp)) {
                    *out = *sample;
                }
            }
        },
    );
}

/// The rows a decoded chunk shares with a source window (#210): `copy(out,
/// samples)` gets each row's window cells and the chunk's samples from the
/// row's first pixel's one of the band to its last's, every `spp`th that
/// band's, so the copy itself checks no bounds. A clipped edge chunk, shorter
/// than a full tile, gives shorter rows or none: the cells past it keep their
/// nodata fill. `tile_data_width` is the chunk's row stride in pixels
/// ([`local_tile_data_width`]).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn for_each_tile_row<T, P>(
    data: &[T],
    result: &mut [P],
    (tile_col, tile_row): (u32, u32),
    metadata: &TiffMetadata,
    (col_start, row_start, col_end, row_end): (u32, u32, u32, u32),
    nx: usize,
    tile_data_width: usize,
    (spp, band_index): (usize, usize),
    mut copy: impl FnMut(&mut [P], &[T]),
) {
    let tile_pixel_col_start = tile_col * metadata.tile_width;
    let tile_pixel_row_start = tile_row * metadata.tile_height;

    let cols = col_start.max(tile_pixel_col_start)
        ..col_end.min(tile_pixel_col_start + metadata.tile_width);
    let rows = row_start.max(tile_pixel_row_start)
        ..row_end.min(tile_pixel_row_start + metadata.tile_height);
    if cols.is_empty() {
        return;
    }
    let width = cols.len();
    let local_col = (cols.start - tile_pixel_col_start) as usize;
    let out_col = (cols.start - col_start) as usize;

    for row in rows {
        let local_row = (row - tile_pixel_row_start) as usize;
        let first = (local_row * tile_data_width + local_col) * spp + band_index;
        let end = (first + (width - 1) * spp + 1).min(data.len());
        let Some(samples) = data.get(first..end) else {
            return;
        };
        let out = (row - row_start) as usize * nx + out_col;
        copy(&mut result[out..out + width], samples);
    }
}

/// Maximum source pixels for map rendering. Higher than EDR area queries since
/// the output is already bounded by MAX_MAP_DIMENSION (8000) and the data is
/// resampled to output resolution. Needs to be generous because projected CRS
/// data (e.g., TM35FIN radar covering all of Scandinavia) can have large source
/// extents even for moderate output sizes.
///
/// Source-decode budget: native pixels (`cols × rows` in the file's own grid)
/// of the window one `get_raster_tile` reads. The APIs' `MAX_MAP_PIXELS` has
/// the same value but bounds *output* pixels, and neither implies the other
/// (#120). Enforced by [`read_bbox_map`] and [`read_bbox_u8`] on
/// full-resolution reads only: when full resolution is over it,
/// `get_raster_tile` falls back to the finest overview under it, else the
/// coarsest regardless, so only a COG without overviews trips it. Tripping it
/// returns `InvalidParameter` "Map render source area N pixels exceeds maximum
/// 64000000.", which Maps and Tiles serve as HTTP 400 `BadRequest`; WMS logs
/// it at WARN and serves its red error tile (HTTP 200, `x-cache: ERROR`).
const MAX_MAP_PIXELS: usize = 64_000_000;

/// Public accessor for MAX_MAP_PIXELS (used by overview selection in lib.rs).
pub fn max_map_pixels() -> usize {
    MAX_MAP_PIXELS
}

/// The 400 of a full-resolution map read of `total_pixels` source pixels
/// over [`MAX_MAP_PIXELS`]: one window's, or the sum of the two a map reads
/// across a raster's seam (#1540).
pub(crate) fn check_map_pixels(total_pixels: usize) -> Result<(), DataServerError> {
    if total_pixels > MAX_MAP_PIXELS {
        return Err(DataServerError::InvalidParameter(format!(
            "Map render source area {} pixels exceeds maximum {}.",
            total_pixels, MAX_MAP_PIXELS
        )));
    }
    Ok(())
}

/// Read a bbox for map rendering with a higher pixel limit.
/// Used by MapEngine::get_raster_tile where output size is already bounded.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_bbox_map(
    source: &DataSource,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
) -> Result<Vec<f64>, DataServerError> {
    let nx = (col_end - col_start) as usize;
    let ny = (row_end - row_start) as usize;
    let total_pixels = nx * ny;
    check_map_pixels(total_pixels)?;

    read_bbox_inner(
        source,
        metadata,
        col_start,
        row_start,
        col_end,
        row_end,
        cache,
        file_path,
        band_index,
        nx,
        total_pixels,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_bbox(
    source: &DataSource,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
) -> Result<Vec<Option<f64>>, DataServerError> {
    let nx = (col_end - col_start) as usize;
    let ny = (row_end - row_start) as usize;
    let total_pixels = nx * ny;
    // The shared per-response budget (#673): one band at one timestep.
    ds_core::feature::check_area_budget(1, ny, nx, 1)?;

    read_bbox_inner(
        source,
        metadata,
        col_start,
        row_start,
        col_end,
        row_end,
        cache,
        file_path,
        band_index,
        nx,
        total_pixels,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_bbox_inner<T: Pixel>(
    source: &DataSource,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
    nx: usize,
    total_pixels: usize,
) -> Result<Vec<T>, DataServerError> {
    if !metadata.has_band(band_index) {
        return Ok(vec![T::NODATA; total_pixels]);
    }
    let tile_col_start = col_start / metadata.tile_width;
    let tile_col_end = (col_end - 1) / metadata.tile_width + 1;
    let tile_row_start = row_start / metadata.tile_height;
    let tile_row_end = (row_end - 1) / metadata.tile_height + 1;

    // For remote sources, fetch tiles in parallel
    if let DataSource::Remote {
        store,
        path,
        tile_info,
        health,
    } = source
    {
        return read_bbox_parallel(
            store,
            path,
            health,
            tile_info,
            metadata,
            col_start,
            row_start,
            col_end,
            row_end,
            tile_col_start,
            tile_col_end,
            tile_row_start,
            tile_row_end,
            cache,
            file_path,
            band_index,
            nx,
            total_pixels,
            0, // full resolution IFD
        );
    }

    if let DataSource::HttpDirect {
        url,
        http,
        tile_info,
        health,
    } = source
    {
        return read_bbox_parallel_http(
            http,
            url,
            health,
            tile_info,
            metadata,
            col_start,
            row_start,
            col_end,
            row_end,
            tile_col_start,
            tile_col_end,
            tile_row_start,
            tile_row_end,
            cache,
            file_path,
            band_index,
            nx,
            total_pixels,
            0, // full resolution IFD
        );
    }

    // Non-remote: sequential path (decoder is not thread-safe). Chunks are
    // memoized in the process-global decoded-chunk cache (#463) so the many
    // meta-tile renders tiling one viewport don't re-decode shared source
    // tiles; the decoder is opened lazily — a fully cache-served read skips
    // the IFD parse entirely.
    let scope = source.decoded_cache_scope()?;
    let mut decoder: Option<DecoderWrapper> = None;
    let mut result = vec![T::NODATA; total_pixels];

    for tile_row in tile_row_start..tile_row_end {
        for tile_col in tile_col_start..tile_col_end {
            let chunk_index = metadata.band_chunk(tile_row, tile_col, band_index)?;
            let chunk = read_chunk_cached(source, &scope, 0, chunk_index, &mut decoder)?;

            copy_raw_tile_to_result(
                &chunk,
                &mut result,
                tile_col,
                tile_row,
                metadata,
                col_start,
                row_start,
                col_end,
                row_end,
                nx,
                local_tile_data_width(metadata, tile_col),
                metadata.chunk_layout(band_index),
            )?;
        }
    }

    Ok(result)
}

/// Result of a parallel tile fetch: (row, col, pixel data). What a failed
/// tile read becomes is [`read_remote_chunk_with_retry`]'s policy.
type TileFetchResult = (u32, u32, RemoteTile);

/// Retries after a failed remote tile fetch, each after a brief backoff.
pub(crate) const TILE_FETCH_RETRIES: u64 = 2;

/// Read one remote tile, retrying a failed fetch up to [`TILE_FETCH_RETRIES`]
/// times within the request deadline. The failure's class decides the rest
/// (#1051):
///
/// - A fetch that still fails after the last retry fails the read. A store
///   whose last answer was a 429, 502, 503 or 504 stays `Unavailable`
///   (#1523), which every API answers 503 `SourceUnavailable` with
///   `Retry-After: 10` and logs at WARN with the detail. Any other failure
///   is `ResourceExhausted` (HTTP 503 `ServerBusy`), its detail logged here.
///   It is never a nodata tile: the rendered and meta-tile caches keep
///   every `Ok` tile with no TTL, and an explicit-time response is
///   browser-cached for a day, so a gap from a short storage outage would
///   outlive the outage. The client's retry renders the tile.
/// - Bytes that arrived but do not decode are a logged nodata gap at once,
///   since a retry would decode the same bytes.
/// - A range the store refused for good is not retried (#1074), and the
///   object's [`ObjectHealth`] holds the refusal. A gone object (404, 416
///   or a shorter object) is nodata at once, and the engine drops its
///   timestep. A forbidden one (401/403) fails the read with
///   `ResourceExhausted`, like a fetch out of retries: it is the server's
///   credentials, not the data, so no cache may keep a gap for it. The
///   engine keeps the timestep and warns.
/// - Decode admission, the deadline and an invalid layout fail the read at
///   once ([`TileReadError::Fatal`]).
///
/// An empty tile (`byte_count == 0`) is no failure: it reads as nodata.
fn read_remote_chunk_with_retry<F>(
    read_fn: F,
    tile_row: u32,
    tile_col: u32,
    chunk_index: u32,
) -> Result<RemoteTile, DataServerError>
where
    F: Fn() -> Result<RemoteTile, TileReadError>,
{
    ds_core::deadline::check()?;
    let mut attempt = 0;
    loop {
        match read_fn() {
            Ok(tile) => {
                if attempt > 0 {
                    tracing::debug!(
                        "Tile ({tile_row}, {tile_col}), chunk {chunk_index} succeeded on retry {attempt}"
                    );
                }
                return Ok(tile);
            }
            Err(TileReadError::Fatal(e)) => return Err(e),
            Err(TileReadError::Decode(e)) => {
                tracing::error!(
                    "Tile ({tile_row}, {tile_col}), chunk {chunk_index} does not decode: {e}. \
                     Reading it as nodata."
                );
                return Ok(RemoteTile::NODATA);
            }
            // The server's credentials, not the data: a 503 the caches keep
            // nothing of, so the frame reads again once they are fixed.
            Err(TileReadError::Refused(RangeRefusal::Forbidden)) => {
                tracing::debug!(
                    "Tile ({tile_row}, {tile_col}), chunk {chunk_index}: the store forbids \
                     its range. Failing the read."
                );
                return Err(DataServerError::ResourceExhausted);
            }
            Err(TileReadError::Refused(refusal)) => {
                tracing::debug!(
                    "Tile ({tile_row}, {tile_col}), chunk {chunk_index}: the object is gone \
                     ({refusal}). Reading it as nodata."
                );
                return Ok(RemoteTile::NODATA);
            }
            Err(TileReadError::Fetch(e)) if attempt == TILE_FETCH_RETRIES => {
                // Past the deadline the request ran out of time; the store
                // did not necessarily fail.
                ds_core::deadline::check()?;
                // The store kept refusing: its own 503, which the API logs.
                if matches!(e, DataServerError::Unavailable(_)) {
                    tracing::debug!(
                        "Tile ({tile_row}, {tile_col}), chunk {chunk_index}: the store stayed \
                         unavailable through {} attempts: {e}. Failing the read.",
                        attempt + 1
                    );
                    return Err(e);
                }
                tracing::error!(
                    "Tile ({tile_row}, {tile_col}), chunk {chunk_index} fetch failed after {} \
                     attempts: {e}. Failing the read.",
                    attempt + 1
                );
                return Err(DataServerError::ResourceExhausted);
            }
            Err(TileReadError::Fetch(e)) => {
                attempt += 1;
                tracing::debug!(
                    "Tile ({tile_row}, {tile_col}), chunk {chunk_index} fetch failed \
                     (attempt {attempt}), retrying: {e}"
                );
                let backoff = std::time::Duration::from_millis(50 * attempt);
                let remaining = ds_core::deadline::current()
                    .map(|d| d.saturating_duration_since(std::time::Instant::now()));
                std::thread::sleep(remaining.map_or(backoff, |r| r.min(backoff)));
                ds_core::deadline::check()?;
            }
        }
    }
}

/// Fetch cache misses in bounded nearby ranges for both remote transports.
/// `decoded` is the decoded-chunk scope, checked before `cache`.
#[allow(clippy::too_many_arguments)]
fn read_bbox_tiles(
    coords: &[(u32, u32)],
    tile_info: &RemoteTileInfo,
    metadata: &TiffMetadata,
    cache: Option<&crate::cache::SourceTileCache>,
    decoded: Option<&crate::decoded_cache::FileScope>,
    file_path: &Path,
    band_index: usize,
    ifd_index: u16,
    deadline: Option<std::time::Instant>,
    batch_limit: usize,
    fetch: &(impl Fn(std::ops::Range<usize>) -> Result<Bytes, TileReadError> + Sync),
) -> Result<Vec<TileFetchResult>, DataServerError> {
    use rayon::prelude::*;
    ds_core::deadline::check()?;
    enum Job {
        Single(usize),
        Batch(crate::range_batch::Batch),
    }
    let mut chunks = Vec::with_capacity(coords.len());
    let mut jobs = Vec::new();
    let mut misses = Vec::new();
    for (i, &(row, col)) in coords.iter().enumerate() {
        let chunk = metadata.band_chunk(row, col, band_index)?;
        // Validate ALL tile layouts before any I/O; bad metadata cannot hide
        // behind retries or a transparent gap.
        let (_, _, offset, count) =
            remote_chunk_layout(tile_info, metadata.chunk_samples(), chunk as usize)?;
        // With batching disabled, keep the original worker-time lookup:
        // another queued render may populate the cache before this job runs.
        // Speculation must neither count a second hit/miss nor retain Bytes
        // across queueing (an evicted entry would then outlive its budget).
        let hit = batch_limit > 1
            && (decoded.is_some_and(|d| crate::decoded_cache::contains(d, ifd_index, chunk))
                || cache.is_some_and(|c| {
                    c.contains_untracked(file_path, tile_info.generation, chunk, ifd_index)
                }));
        if hit || count == 0 {
            jobs.push(Job::Single(i));
        } else {
            misses.push((i, offset..offset + count));
        }
        chunks.push(chunk);
        // The worker rechecks; a hit evicted meanwhile becomes a single read.
    }
    for batch in crate::range_batch::plan(misses, batch_limit) {
        if batch.tiles.len() == 1 {
            jobs.push(Job::Single(batch.tiles[0]));
        } else {
            jobs.push(Job::Batch(batch));
        }
    }
    // A coalesced read's tiles: its range, its bytes, and how many of them
    // the tile cache admitted, which share the read's time (#1314).
    type Batched<'a> = (
        &'a std::ops::Range<usize>,
        &'a Bytes,
        &'a std::sync::atomic::AtomicU64,
    );
    let read_one = |i: usize, batch: Option<Batched<'_>>| {
        let (row, col) = coords[i];
        let chunk = chunks[i];
        let data = read_remote_chunk_with_retry(
            || {
                read_encoded_chunk(
                    tile_info,
                    metadata,
                    chunk,
                    None,
                    decoded,
                    file_path,
                    band_index,
                    ifd_index,
                    &|range| {
                        // Recheck planned misses after admission/queueing, also
                        // preserving the established cache-backed retry path.
                        if let Some(bytes) = cache
                            .and_then(|c| c.get(file_path, tile_info.generation, chunk, ifd_index))
                        {
                            return Ok(bytes);
                        }
                        // A single read's cost is timed here, a batch's
                        // around its one read (#1314).
                        let (bytes, fill, inserted) = if let Some((whole, bytes, inserted)) = batch
                        {
                            // Copy ONLY this tile. A Bytes slice in the LRU would
                            // retain the whole batch while charging just the slice.
                            // The chunk's admission already covers this copy.
                            let tile = Bytes::copy_from_slice(
                                &bytes[range.start - whole.start..range.end - whole.start],
                            );
                            (tile, None, Some(inserted))
                        } else {
                            let fill = cache.map(crate::cache::SourceTileCache::fill_timer);
                            (fetch(range.clone())?, fill, None)
                        };
                        if bytes.len() != range.len() {
                            return Err(TileReadError::Fetch(DataServerError::Engine(
                                "Truncated tile range".into(),
                            )));
                        }
                        if let Some(cache) = cache {
                            cache.insert(
                                file_path,
                                tile_info.generation,
                                chunk,
                                ifd_index,
                                bytes.clone(),
                            );
                            if let Some(inserted) = inserted {
                                inserted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        if let Some(fill) = fill {
                            fill.finish();
                        }
                        Ok(bytes)
                    },
                )
            },
            row,
            col,
            chunk,
        )?;
        Ok((row, col, data))
    };
    let groups: Vec<Vec<TileFetchResult>> = TILE_FETCH_POOL.install(|| {
        jobs.par_iter()
            .map(|job| {
                let _scope = ds_core::deadline::enter(deadline);
                ds_core::deadline::check()?;
                match job {
                    Job::Single(i) => Ok(vec![read_one(*i, None)?]),
                    Job::Batch(batch) => {
                        // Account for the merged input in addition to each tile's
                        // compressed copy + decoder/output allocations. It lives
                        // until the whole batch is decoded; failures unwind it.
                        let permit = BUDGET.reserve(batch.range.len() as u64)?;
                        // One read fills the batch's tiles: each it inserts
                        // counts its share of the read, which ends here,
                        // before any tile decodes (#1314).
                        let started = std::time::Instant::now();
                        let bytes = match fetch(batch.range.clone()) {
                            Ok(bytes) if bytes.len() == batch.range.len() => Some(bytes),
                            Err(TileReadError::Fatal(e)) => return Err(e),
                            _ => None,
                        };
                        let fetched_in = started.elapsed();
                        let inserted = std::sync::atomic::AtomicU64::new(0);
                        if bytes.is_none() {
                            // The failed input has already been released. Do not
                            // charge an absent batch throughout individual retries.
                            drop(permit);
                        }
                        // An origin may reject a larger range or return a short
                        // body. Fall back to per-tile reads and their retry policy
                        // (`read_remote_chunk_with_retry`), sharing the same
                        // absolute deadline. After a refusal that showed the
                        // object gone, those reads make no I/O.
                        let read: Result<Vec<_>, _> = batch
                            .tiles
                            .iter()
                            .map(|&i| {
                                read_one(i, bytes.as_ref().map(|b| (&batch.range, b, &inserted)))
                            })
                            .collect();
                        if let (Some(cache), Some(_)) = (cache, &bytes) {
                            let inserted = inserted.load(std::sync::atomic::Ordering::Relaxed);
                            cache.record_fills(inserted, fetched_in);
                        }
                        read
                    }
                }
            })
            .collect::<Result<Vec<_>, DataServerError>>()
    })?;
    Ok(groups.into_iter().flatten().collect())
}

/// Parallel tile fetching for remote data sources.
/// Uses the shared [`TILE_FETCH_POOL`] (sized by `MC_COG_TILE_CONCURRENCY` /
/// [`DEFAULT_TILE_CONCURRENCY`]).
#[allow(clippy::too_many_arguments)]
fn read_bbox_parallel<T: Pixel>(
    store: &ds_storage::DataStore,
    obj_path: &ds_storage::object_store::path::Path,
    health: &ObjectHealth,
    tile_info: &RemoteTileInfo,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    tile_col_start: u32,
    tile_col_end: u32,
    tile_row_start: u32,
    tile_row_end: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
    nx: usize,
    total_pixels: usize,
    ifd_index: u16,
) -> Result<Vec<T>, DataServerError> {
    // Collect all tile coordinates we need to fetch
    let tile_coords: Vec<(u32, u32)> = (tile_row_start..tile_row_end)
        .flat_map(|tr| (tile_col_start..tile_col_end).map(move |tc| (tr, tc)))
        .collect();

    // Capture the current runtime handle (this runs inside the request
    // runtime — whether on a spawn_blocking thread or an async task doesn't
    // matter, we only pass the handle down) so the rayon workers can drive
    // their fetches on the existing runtime instead of spawning a fresh
    // Runtime per tile (#222). `None` only if no runtime is current (e.g.
    // tests), in which case the storage layer falls back to a temporary one.
    let rt_handle = tokio::runtime::Handle::try_current().ok();
    let deadline = ds_core::deadline::current();

    let tile_results = read_bbox_tiles(
        &tile_coords,
        tile_info,
        metadata,
        cache,
        remote_scope(cache, file_path, tile_info, band_index).as_ref(),
        file_path,
        band_index,
        ifd_index,
        deadline,
        crate::range_batch::limit(),
        &|range| {
            fetch_tile_range(health, || {
                read_object_range(store, obj_path, range, rt_handle.as_ref())
            })
        },
    )?;

    assemble_remote_tiles(
        &tile_results,
        metadata,
        (col_start, row_start, col_end, row_end),
        nx,
        total_pixels,
    )
}

/// Copy the fetched remote tiles into the source window. Each chunk is the
/// full padded tile of one band (stride `tile_width`); an all-nodata tile
/// leaves its pixels nodata.
fn assemble_remote_tiles<T: Pixel>(
    tiles: &[TileFetchResult],
    metadata: &TiffMetadata,
    (col_start, row_start, col_end, row_end): (u32, u32, u32, u32),
    nx: usize,
    total_pixels: usize,
) -> Result<Vec<T>, DataServerError> {
    let mut result = vec![T::NODATA; total_pixels];
    for (tile_row, tile_col, tile) in tiles {
        if let Some(chunk) = &tile.chunk {
            copy_raw_tile_to_result(
                chunk,
                &mut result,
                *tile_col,
                *tile_row,
                metadata,
                col_start,
                row_start,
                col_end,
                row_end,
                nx,
                metadata.tile_width as usize,
                (1, 0),
            )?;
        }
    }
    Ok(result)
}

/// Parallel tile fetching for HTTP direct data sources (reqwest).
/// Mirrors `read_bbox_parallel` but fetches through `read_http_range` instead of object_store.
#[allow(clippy::too_many_arguments)]
fn read_bbox_parallel_http<T: Pixel>(
    http: &Arc<reqwest::Client>,
    url: &str,
    health: &ObjectHealth,
    tile_info: &RemoteTileInfo,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    tile_col_start: u32,
    tile_col_end: u32,
    tile_row_start: u32,
    tile_row_end: u32,
    cache: Option<&crate::cache::SourceTileCache>,
    file_path: &Path,
    band_index: usize,
    nx: usize,
    total_pixels: usize,
    ifd_index: u16,
) -> Result<Vec<T>, DataServerError> {
    let tile_coords: Vec<(u32, u32)> = (tile_row_start..tile_row_end)
        .flat_map(|tr| (tile_col_start..tile_col_end).map(move |tc| (tr, tc)))
        .collect();

    let rt_handle = tokio::runtime::Handle::try_current().ok();
    let deadline = ds_core::deadline::current();
    let tile_results = read_bbox_tiles(
        &tile_coords,
        tile_info,
        metadata,
        cache,
        remote_scope(cache, file_path, tile_info, band_index).as_ref(),
        file_path,
        band_index,
        ifd_index,
        deadline,
        crate::range_batch::limit(),
        &|range| {
            fetch_tile_range(health, || {
                read_http_range_answer(http, url, range, rt_handle.as_ref())
            })
        },
    )?;

    assemble_remote_tiles(
        &tile_results,
        metadata,
        (col_start, row_start, col_end, row_end),
        nx,
        total_pixels,
    )
}

/// Row stride of a tile decoded by the local `tiff`-crate path
/// (`decode_chunk_f64` → `read_chunk`), which returns edge tiles CLIPPED of their
/// padding. The rightmost tile column is `min(tile_width, width − col0)` wide; all
/// interior columns are exactly `tile_width`. (The remote/HTTP path decodes the
/// full padded raw tile and uses `tile_width` instead.)
fn local_tile_data_width(metadata: &TiffMetadata, tile_col: u32) -> usize {
    // Compute in u64 so a pathological `tile_col * tile_width` can't overflow
    // u32 and wrap to a too-large stride (which would silently restore the
    // pre-fix shear). For any real TIFF the product is bounded by `width`.
    let col0 = tile_col as u64 * metadata.tile_width as u64;
    (metadata.width as u64)
        .saturating_sub(col0)
        .min(metadata.tile_width as u64) as usize
}

/// Copy pixels from a decoded NATIVE chunk into the output grid, applying
/// band extraction, nodata mapping and scale/offset only for the
/// intersecting window (#463) — instead of boxing whole tiles to
/// `Vec<Option<f64>>` up front. A local chunk interleaves every band; a
/// remote chunk holds only the engine's band (#468).
#[allow(clippy::too_many_arguments)]
fn copy_raw_tile_to_result<P: Pixel>(
    chunk: &DecodingResult,
    result: &mut [P],
    tile_col: u32,
    tile_row: u32,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    nx: usize,
    // Row stride of the chunk. NOT always `tile_width`: the local `tiff`-crate
    // decode path (`read_chunk`) returns edge tiles CLIPPED of their padding, so
    // the rightmost tile column's rows are `min(tile_width, width - col0)` wide,
    // not `tile_width`. Indexing such a buffer with a `tile_width` stride shears
    // every row by the padding amount — invisible at full res (the data rarely
    // lands in the last tile column) but a "venetian-blind" stripe block once an
    // overview's edge tile carries real data (#458). The remote/HTTP path decodes
    // the FULL padded raw tile, so it passes `tile_width`.
    tile_data_width: usize,
    // `(samples per pixel in the chunk, band to read)`.
    band_layout: (usize, usize),
) -> Result<(), DataServerError> {
    // One monomorphized copy loop per sample type; the macro keeps the long
    // shared argument list in one place.
    macro_rules! copy_as {
        ($data:expr, $to_f64:expr) => {{
            copy_raw_samples(
                $data,
                $to_f64,
                result,
                tile_col,
                tile_row,
                metadata,
                col_start,
                row_start,
                col_end,
                row_end,
                nx,
                tile_data_width,
                band_layout,
            );
            Ok(())
        }};
    }
    match chunk {
        DecodingResult::U8(data) => copy_as!(data, |v| *v as f64),
        DecodingResult::U16(data) => copy_as!(data, |v| *v as f64),
        DecodingResult::I16(data) => copy_as!(data, |v| *v as f64),
        DecodingResult::F32(data) => copy_as!(data, |v| *v as f64),
        DecodingResult::F64(data) => copy_as!(data, |v| *v),
        _ => Err(DataServerError::Engine("Unsupported data type".into())),
    }
}

/// Monomorphized inner loop of [`copy_raw_tile_to_result`].
#[allow(clippy::too_many_arguments)]
fn copy_raw_samples<T, P: Pixel>(
    data: &[T],
    to_f64: impl Fn(&T) -> f64,
    result: &mut [P],
    tile_col: u32,
    tile_row: u32,
    metadata: &TiffMetadata,
    col_start: u32,
    row_start: u32,
    col_end: u32,
    row_end: u32,
    nx: usize,
    tile_data_width: usize,
    band_layout: (usize, usize),
) {
    let pixel = |sample: &T| P::of(raw_sample_to_value(to_f64(sample), metadata));
    for_each_tile_row(
        data,
        result,
        (tile_col, tile_row),
        metadata,
        (col_start, row_start, col_end, row_end),
        nx,
        tile_data_width,
        band_layout,
        |out, samples| match band_layout {
            (1, _) => {
                for (out, sample) in out.iter_mut().zip(samples) {
                    *out = pixel(sample);
                }
            }
            (spp, _) => {
                for (out, sample) in out.iter_mut().zip(samples.iter().step_by(spp)) {
                    *out = pixel(sample);
                }
            }
        },
    );
}

// ============================================================================
// GeoTIFF metadata parsing
// ============================================================================

fn read_tag_u32(decoder: &mut DecoderWrapper, tag: Tag) -> Option<u32> {
    match decoder.get_tag(tag) {
        Ok(tiff::decoder::ifd::Value::Short(v)) => Some(v as u32),
        Ok(tiff::decoder::ifd::Value::Unsigned(v)) => Some(v),
        // Multi-value tags (e.g., BitsPerSample, SampleFormat for multi-band files):
        // return the first element.
        Ok(tiff::decoder::ifd::Value::List(items)) => match items.first() {
            Some(tiff::decoder::ifd::Value::Short(v)) => Some(*v as u32),
            Some(tiff::decoder::ifd::Value::Unsigned(v)) => Some(*v),
            _ => None,
        },
        _ => None,
    }
}

/// The file's pixel ↔ world mapping and the EPSG code it states for its
/// projected CRS ([`parse_crs`]).
fn parse_geo_transform(
    decoder: &mut DecoderWrapper,
    width: u32,
    height: u32,
) -> Result<(GeoTransform, Option<u32>), DataServerError> {
    // Parse CRS first — needed for both paths
    let (crs, epsg) = parse_crs(decoder)?;
    tracing::debug!("Parsed CRS: {:?}", crs);

    // How far, in pixels, the georeferenced point of a pixel lies from its
    // top-left corner, which is what `GeoTransform`'s origin is.
    let anchor = if is_pixel_is_point(decoder) { 0.5 } else { 0.0 };

    // Try ModelTiepointTag (33922) + ModelPixelScaleTag (33550) first — the common case
    let tiepoint_result = decoder.get_tag(Tag::Unknown(33922));
    let pixelscale_result = decoder.get_tag(Tag::Unknown(33550));

    if let (Ok(tiepoint), Ok(pixelscale)) = (tiepoint_result, pixelscale_result) {
        let tp = extract_doubles(&tiepoint)
            .ok_or_else(|| DataServerError::Engine("Cannot parse ModelTiepointTag".into()))?;
        let ps = extract_doubles(&pixelscale)
            .ok_or_else(|| DataServerError::Engine("Cannot parse ModelPixelScaleTag".into()))?;

        if tp.len() < 6 || ps.len() < 2 {
            return Err(DataServerError::Engine(
                "ModelTiepointTag or ModelPixelScaleTag has too few values".into(),
            ));
        }

        let origin_x = tp[3] - (tp[0] + anchor) * ps[0];
        let origin_y = tp[4] + (tp[1] + anchor) * ps[1];

        return Ok((
            GeoTransform {
                origin_x,
                origin_y,
                pixel_width: ps[0],
                pixel_height: ps[1],
                width,
                height,
                crs,
            },
            epsg,
        ));
    }

    // Fallback: try ModelTransformationTag (34264) — a 4x4 affine matrix
    if let Ok(transform_tag) = decoder.get_tag(Tag::Unknown(34264)) {
        let matrix = extract_doubles(&transform_tag)
            .ok_or_else(|| DataServerError::Engine("Cannot parse ModelTransformationTag".into()))?;

        return GeoTransform::from_transformation_matrix(&matrix, width, height, crs)
            .map(|mut gt| {
                gt.origin_x -= anchor * gt.pixel_width;
                gt.origin_y += anchor * gt.pixel_height;
                (gt, epsg)
            })
            .map_err(DataServerError::Engine);
    }

    Err(DataServerError::Engine(
        "Missing geolocation tags — need either ModelTiepointTag (33922) + \
         ModelPixelScaleTag (33550), or ModelTransformationTag (34264)"
            .into(),
    ))
}

/// Whether the file's `GTRasterTypeGeoKey` (1025) is RasterPixelIsPoint (2):
/// raster position (0, 0) is then the first pixel's centre and not its
/// top-left corner (OGC 19-008r4, B.2.2), as GDAL reads it too. An absent
/// key, or any other value, is RasterPixelIsArea, the default.
fn is_pixel_is_point(decoder: &mut DecoderWrapper) -> bool {
    let Some(geokeys) = decoder
        .get_tag(Tag::Unknown(34735))
        .ok()
        .and_then(|v| extract_shorts(&v))
    else {
        return false;
    };
    // A four-value header, whose last is the number of keys, then
    // [id, tag, count, value] per key; tag 0 holds the value itself.
    let [_, _, _, num_keys, entries @ ..] = geokeys.as_slice() else {
        return false;
    };
    entries
        .as_chunks::<4>()
        .0
        .iter()
        .take(usize::from(*num_keys))
        .any(|key| key[0] == 1025 && key[1] == 0 && key[3] == 2)
}

/// Parse the CRS from GeoTIFF GeoKey Directory, with the EPSG code the
/// file states for a projected CRS (`ProjectedCSTypeGeoKey`, 3072; not 0
/// or 32767, user-defined).
fn parse_crs(decoder: &mut DecoderWrapper) -> Result<(Crs, Option<u32>), DataServerError> {
    parse_crs_inner(decoder).map(|(crs, epsg)| {
        let epsg = (epsg != 0 && epsg != 32767 && !matches!(crs, Crs::Wgs84)).then_some(epsg);
        (crs, epsg.map(u32::from))
    })
}

/// [`parse_crs`]'s CRS and the raw `ProjectedCSTypeGeoKey` (0 when absent).
fn parse_crs_inner(decoder: &mut DecoderWrapper) -> Result<(Crs, u16), DataServerError> {
    let geokeys = match decoder.get_tag(Tag::Unknown(34735)) {
        Ok(v) => extract_shorts(&v).unwrap_or_default(),
        Err(_) => return Ok((Crs::Wgs84, 0)), // No GeoKeys → assume WGS84
    };

    let double_params = match decoder.get_tag(Tag::Unknown(34736)) {
        Ok(v) => extract_doubles(&v).unwrap_or_default(),
        Err(_) => vec![],
    };

    if geokeys.len() < 4 {
        return Ok((Crs::Wgs84, 0));
    }

    // GeoKey directory: [version, revision, minor_revision, num_keys, key1_id, key1_tiff_tag, key1_count, key1_value, ...]
    let num_keys = geokeys[3] as usize;
    let mut keys = std::collections::HashMap::new();

    for i in 0..num_keys {
        let base = 4 + i * 4;
        if base + 3 >= geokeys.len() {
            break;
        }
        let key_id = geokeys[base];
        let tiff_tag = geokeys[base + 1];
        let count = geokeys[base + 2] as usize;
        let value_offset = geokeys[base + 3] as usize;

        if tiff_tag == 0 {
            // Value is stored directly in the value_offset field
            keys.insert(key_id, GeoKeyValue::Short(value_offset as u16));
        } else if tiff_tag == 34736 {
            // Values in GeoDoubleParamsTag. A key that reaches past the array
            // leaves the file's CRS unknown: reject it, never guess.
            let values = value_offset
                .checked_add(count)
                .and_then(|end| double_params.get(value_offset..end))
                .ok_or_else(|| {
                    DataServerError::Engine(format!(
                        "GeoKey {key_id} names {count} values at {value_offset} of \
                         GeoDoubleParamsTag, which holds {}",
                        double_params.len()
                    ))
                })?;
            keys.insert(
                key_id,
                match values {
                    [value] => GeoKeyValue::Double(*value),
                    _ => GeoKeyValue::Doubles(values.to_vec()),
                },
            );
        }
        // Keys in GeoAsciiParamsTag (34737) are citations, never read, and
        // no key read here is an array of shorts (34735).
    }

    // Key 1024: GTModelTypeGeoKey (1=Projected, 2=Geographic)
    let model_type = match keys.get(&1024) {
        Some(GeoKeyValue::Short(v)) => *v,
        _ => 2, // default geographic
    };

    if model_type == 2 {
        // Geographic CRS — check if it's WGS84-like
        return Ok((Crs::Wgs84, 0));
    }

    // Key 3075: ProjCoordTransGeoKey (projection method)
    let proj_method = match keys.get(&3075) {
        Some(GeoKeyValue::Short(v)) => *v,
        _ => 0,
    };

    // Key 3072: ProjectedCSTypeGeoKey (EPSG code for the projected CRS)
    let epsg = match keys.get(&3072) {
        Some(GeoKeyValue::Short(v)) => *v,
        _ => 0,
    };

    let crs = parse_projected(keys, proj_method, epsg)?;
    Ok((crs, epsg))
}

/// The projected CRS of the GeoKeys: a well-known EPSG code's parameters
/// when the file gives no projection method, else the keys' own.
fn parse_projected(
    keys: std::collections::HashMap<u16, GeoKeyValue>,
    proj_method: u16,
    epsg: u16,
) -> Result<Crs, DataServerError> {
    // If projection method is missing/user-defined, try to identify by EPSG code
    if proj_method == 0 && epsg != 0 && epsg != 32767 {
        // Use hardcoded parameters for well-known EPSG codes
        // EPSG's own parameters, computed on WGS84 as the output CRSs of
        // the same codes are (`ds_core::geo::projected_output_crs`): their
        // GRS 1980 moves a point by 0.1 mm at most.
        return match epsg {
            3067 => Ok(Crs::TransverseMercator {
                lat0: 0.0,
                lon0: 27.0_f64.to_radians(),
                k0: 0.9996,
                false_e: 500_000.0,
                false_n: 0.0,
                figure: Ellipsoid::WGS84,
            }),
            3035 => Ok(Crs::LambertAzimuthalEqualArea {
                lat0: 52.0_f64.to_radians(),
                lon0: 10.0_f64.to_radians(),
                false_e: 4_321_000.0,
                false_n: 3_210_000.0,
                figure: Ellipsoid::WGS84,
            }),
            _ => Err(DataServerError::Engine(format!(
                "EPSG:{} is not supported and GeoKeys lack projection parameters. \
                 Convert with: gdalwarp -t_srs EPSG:4326 -of COG input.tif output.tif",
                epsg
            ))),
        };
    }

    match proj_method {
        // CT_TransverseMercator = 1
        1 => {
            let lat0 = get_double_key(&keys, 3081).unwrap_or(0.0).to_radians(); // NatOriginLat
            let lon0 = get_double_key(&keys, 3080).unwrap_or(0.0).to_radians(); // NatOriginLong
                                                                                // Try ProjNatOriginLong (3080), fall back to ProjCenterLong (3088)
            let lon0 = if lon0 == 0.0 {
                get_double_key(&keys, 3088).unwrap_or(0.0).to_radians()
            } else {
                lon0
            };
            let k0 = get_double_key(&keys, 3092).unwrap_or(1.0); // ScaleAtNatOrigin
            let false_e = get_double_key(&keys, 3082).unwrap_or(0.0); // FalseEasting
            let false_n = get_double_key(&keys, 3083).unwrap_or(0.0); // FalseNorthing

            Ok(Crs::TransverseMercator {
                lat0,
                lon0,
                k0,
                false_e,
                false_n,
                figure: stated_figure(&keys)?.unwrap_or(Ellipsoid::WGS84),
            })
        }
        // CT_LambertConfConic_2SP = 8
        8 => {
            let lat1 = get_double_key(&keys, 3078).unwrap_or(0.0).to_radians(); // StdParallel1
            let lat2 = get_double_key(&keys, 3079).unwrap_or(0.0).to_radians(); // StdParallel2

            // 2SP defines its origin by the false-origin keys (3084-3087);
            // accept the natural-origin ones (3080-3083) from writers that
            // use those instead. Reading only NatOriginLat (3081) left lat0
            // at 0 for GDAL-written files, a shift of hundreds of km.
            let lat0 = get_double_key(&keys, 3085) // FalseOriginLat
                .or_else(|| get_double_key(&keys, 3081))
                .unwrap_or(0.0)
                .to_radians();
            let lon0 = get_double_key(&keys, 3084) // FalseOriginLong
                .or_else(|| get_double_key(&keys, 3080))
                .unwrap_or(0.0)
                .to_radians();
            let false_e = get_double_key(&keys, 3086) // FalseOriginEasting
                .or_else(|| get_double_key(&keys, 3082))
                .unwrap_or(0.0);
            let false_n = get_double_key(&keys, 3087) // FalseOriginNorthing
                .or_else(|| get_double_key(&keys, 3083))
                .unwrap_or(0.0);

            Ok(Crs::LambertConformalConic {
                lat1,
                lat2,
                lat0,
                lon0,
                false_e,
                false_n,
                radius: lcc_radius(stated_figure(&keys)?)?,
            })
        }
        // CT_LambertAzimEqualArea = 10
        10 => {
            // Try NatOriginLat (3081), then CenterLat (3089)
            let lat0 = get_double_key(&keys, 3081)
                .or_else(|| get_double_key(&keys, 3089))
                .unwrap_or(0.0)
                .to_radians();
            // Try NatOriginLong (3080), then CenterLong (3088)
            let lon0 = get_double_key(&keys, 3080)
                .or_else(|| get_double_key(&keys, 3088))
                .unwrap_or(0.0)
                .to_radians();
            let false_e = get_double_key(&keys, 3082)
                .or_else(|| get_double_key(&keys, 3086))
                .unwrap_or(0.0);
            let false_n = get_double_key(&keys, 3083)
                .or_else(|| get_double_key(&keys, 3087))
                .unwrap_or(0.0);

            Ok(Crs::LambertAzimuthalEqualArea {
                lat0,
                lon0,
                false_e,
                false_n,
                figure: stated_figure(&keys)?.unwrap_or(Ellipsoid::WGS84),
            })
        }
        _ => Err(DataServerError::Engine(format!(
            "Unsupported projection method {} (GeoKey 3075). \
                 Supported: Transverse Mercator (1), Lambert Conformal Conic 2SP (8), \
                 Lambert Azimuthal Equal Area (10). \
                 Convert with: gdalwarp -t_srs EPSG:4326 -of COG input.tif output.tif",
            proj_method
        ))),
    }
}

/// The earth figure the geodetic GeoKeys state (#810, #1192, #1243), as
/// libgeotiff reads them: `GeogSemiMajorAxisGeoKey` (2057) with
/// `GeogSemiMinorAxisGeoKey` (2058) or `GeogInvFlatteningGeoKey` (2059,
/// 0 a sphere), which GDAL writes for every figure, else the EPSG
/// ellipsoid `GeogEllipsoidGeoKey` (2056) names ([`EPSG_ELLIPSOIDS`]).
/// A semi-minor axis within a millionth of the semi-major one is a
/// sphere.
///
/// `None` when they state no figure: the grid is projected on WGS84, as
/// before. An ellipsoid code this table does not hold, and axes that are
/// not a sphere or an oblate ellipsoid, are errors, never a WGS84 guess.
fn stated_figure(
    keys: &std::collections::HashMap<u16, GeoKeyValue>,
) -> Result<Option<Ellipsoid>, DataServerError> {
    let unsupported = |what: String| {
        DataServerError::Engine(format!(
            "{what} is not a supported earth figure. Convert with: gdalwarp -t_srs \
             EPSG:4326 -of COG input.tif output.tif"
        ))
    };
    let a = get_double_key(keys, 2057);
    let (b, rf) = (get_double_key(keys, 2058), get_double_key(keys, 2059));
    if let (Some(a), true) = (a, b.is_some() || rf.is_some()) {
        let figure = match (b, rf) {
            (Some(b), _) if (b - a).abs() <= 1e-6 * a => Some(Ellipsoid::sphere(a)),
            (Some(b), _) => (b > 0.0 && b < a).then(|| Ellipsoid::from_axes(a, b)),
            (None, Some(0.0)) => Some(Ellipsoid::sphere(a)),
            (None, rf) => rf
                .filter(|rf| rf.is_finite() && *rf > 1.0)
                .map(|rf| Ellipsoid::from_inverse_flattening(a, rf)),
        };
        return figure
            .filter(|_| a.is_finite() && a > 0.0)
            .map(Some)
            .ok_or_else(|| {
                unsupported(format!(
                    "The GeoKeys' ellipsoid (semi-major axis {a}, semi-minor axis {b:?}, \
                     inverse flattening {rf:?})"
                ))
            });
    }
    // A semi-major axis alone gives no shape: the ellipsoid code, if any.
    match keys.get(&2056) {
        // Absent, or user-defined (32767) with no complete axes: no figure.
        None | Some(GeoKeyValue::Short(0 | 32767)) => Ok(None),
        Some(GeoKeyValue::Short(code)) => EPSG_ELLIPSOIDS
            .iter()
            .find(|(c, ..)| c == code)
            .map(|&(_, a, shape)| Some(shape.figure(a)))
            .ok_or_else(|| unsupported(format!("EPSG ellipsoid {code} (GeogEllipsoidGeoKey)"))),
        Some(other) => Err(unsupported(format!("GeogEllipsoidGeoKey {other:?}"))),
    }
}

/// The `radius` of [`Crs::LambertConformalConic`] on a stated figure: a
/// sphere's radius, `None` (WGS84) on WGS 84, GRS 1980 or no stated
/// figure. The conic computes on no other ellipsoid, so another one is an
/// error, as in `ds_core::cf`.
fn lcc_radius(figure: Option<Ellipsoid>) -> Result<Option<f64>, DataServerError> {
    match figure {
        None => Ok(None),
        Some(f) if f.is_sphere() => Ok(Some(f.semi_major())),
        Some(f) if f.is_wgs84_like() => Ok(None),
        Some(f) => Err(DataServerError::Engine(format!(
            "Lambert Conformal Conic on the ellipsoid a={}, 1/f={} is not supported, \
             only a sphere or WGS84. Convert with: gdalwarp -t_srs EPSG:4326 -of COG \
             input.tif output.tif",
            f.semi_major(),
            1.0 / f.flattening()
        ))),
    }
}

/// How the EPSG dataset states an ellipsoid's shape after its semi-major
/// axis: the inverse flattening, or the semi-minor axis in metres.
#[derive(Clone, Copy)]
enum Shape {
    Rf(f64),
    B(f64),
}

impl Shape {
    fn figure(self, a: f64) -> Ellipsoid {
        match self {
            Shape::Rf(rf) => Ellipsoid::from_inverse_flattening(a, rf),
            Shape::B(b) => Ellipsoid::from_axes(a, b),
        }
    }
}

/// The EPSG ellipsoids `GeogEllipsoidGeoKey` names, every one the EPSG
/// dataset states in metres, from PROJ 9.8.1's `proj.db` (`select code,
/// semi_major_axis, inv_flattening, semi_minor_axis from ellipsoid where
/// auth_name = 'EPSG' and uom_code = '9001'`). `WGS84_A` is its 6378137.0.
#[rustfmt::skip]
const EPSG_ELLIPSOIDS: [(u16, f64, Shape); 49] = {
    use Shape::{Rf, B};
    [
        (1024, WGS84_A, Rf(298.257222101)),    // CGCS2000
        (1025, 6378136.5, Rf(298.2564151)),    // GSK-2011
        (1026, 6376045.0, Rf(310.0)),          // Zach 1812
        (7001, 6377563.396, Rf(299.3249646)),  // Airy 1830
        (7002, 6377340.189, Rf(299.3249646)),  // Airy Modified 1849
        (7003, 6378160.0, Rf(298.25)),         // Australian National Spheroid
        (7004, 6377397.155, Rf(299.1528128)),  // Bessel 1841
        (7005, 6377492.018, Rf(299.1528128)),  // Bessel Modified
        (7006, 6377483.865, Rf(299.1528128)),  // Bessel Namibia (deprecated)
        (7008, 6378206.4, B(6356583.8)),       // Clarke 1866
        (7010, 6378300.789, B(6356566.435)),   // Clarke 1880 (Benoit)
        (7011, 6378249.2, B(6356515.0)),       // Clarke 1880 (IGN)
        (7012, 6378249.145, Rf(293.465)),      // Clarke 1880 (RGS)
        (7013, 6378249.145, Rf(293.4663077)),  // Clarke 1880 (Arc)
        (7014, 6378249.2, Rf(293.46598)),      // Clarke 1880 (SGA 1922)
        (7015, 6377276.345, Rf(300.8017)),     // Everest 1830 (1937 Adjustment)
        (7016, 6377298.556, Rf(300.8017)),     // Everest 1830 (1967 Definition)
        (7018, 6377304.063, Rf(300.8017)),     // Everest 1830 Modified
        (7019, WGS84_A, Rf(298.257222101)),    // GRS 1980
        (7020, 6378200.0, Rf(298.3)),          // Helmert 1906
        (7021, 6378160.0, Rf(298.247)),        // Indonesian National Spheroid
        (7022, 6378388.0, Rf(297.0)),          // International 1924
        (7024, 6378245.0, Rf(298.3)),          // Krassowsky 1940
        (7025, 6378145.0, Rf(298.25)),         // NWL 9D
        (7027, 6376523.0, Rf(308.64)),         // Plessis 1817
        (7028, 6378298.3, Rf(294.73)),         // Struve 1860
        (7029, 6378300.0, Rf(296.0)),          // War Office
        (7030, WGS84_A, Rf(298.257223563)),    // WGS 84
        (7031, WGS84_A, Rf(298.257223563)),    // GEM 10C
        (7032, 6378136.2, Rf(298.257223563)),  // OSU86F
        (7033, 6378136.3, Rf(298.257223563)),  // OSU91A
        (7035, 6371000.0, B(6371000.0)),       // Sphere (deprecated)
        (7036, 6378160.0, Rf(298.247167427)),  // GRS 1967
        (7041, 6378135.0, Rf(298.257)),        // Average Terrestrial System 1977
        (7043, 6378135.0, Rf(298.26)),         // WGS 72
        (7044, 6377301.243, Rf(300.8017255)),  // Everest 1830 (1962 Definition)
        (7045, 6377299.151, Rf(300.8017255)),  // Everest 1830 (1975 Definition)
        (7047, 6370997.0, B(6370997.0)),       // GRS 1980 Authalic Sphere (deprecated)
        (7048, 6371007.0, B(6371007.0)),       // GRS 1980 Authalic Sphere
        (7049, 6378140.0, Rf(298.257)),        // IAG 1975
        (7050, 6378160.0, Rf(298.25)),         // GRS 1967 Modified
        (7051, 6377019.27, Rf(300.0)),         // Danish 1876
        (7052, 6370997.0, B(6370997.0)),       // Clarke 1866 Authalic Sphere
        (7053, 6378270.0, Rf(297.0)),          // Hough 1960
        (7054, 6378136.0, Rf(298.257839303)),  // PZ-90
        (7056, 6377295.664, Rf(300.8017)),     // Everest 1830 (RSO 1969)
        (7057, 6371228.0, B(6371228.0)),       // International 1924 Authalic Sphere
        (7058, 6378273.0, B(6356889.449)),     // Hughes 1980
        (7059, WGS84_A, B(WGS84_A)),           // Popular Visualisation Sphere (deprecated)
    ]
};

#[derive(Debug, Clone)]
enum GeoKeyValue {
    Short(u16),
    Double(f64),
    #[allow(dead_code)]
    Doubles(Vec<f64>),
}

fn get_double_key(keys: &std::collections::HashMap<u16, GeoKeyValue>, key_id: u16) -> Option<f64> {
    match keys.get(&key_id) {
        Some(GeoKeyValue::Double(v)) => Some(*v),
        Some(GeoKeyValue::Short(v)) => Some(*v as f64),
        _ => None,
    }
}

fn parse_nodata(decoder: &mut DecoderWrapper) -> Option<f64> {
    match decoder.get_tag(Tag::Unknown(42113)) {
        Ok(tiff::decoder::ifd::Value::Ascii(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn parse_scale_offset(decoder: &mut DecoderWrapper) -> (Option<f64>, Option<f64>) {
    // Try GDAL metadata XML tag (42112)
    if let Ok(tiff::decoder::ifd::Value::Ascii(xml)) = decoder.get_tag(Tag::Unknown(42112)) {
        let scale = extract_xml_item(&xml, "SCALE");
        let offset = extract_xml_item(&xml, "OFFSET");
        if scale.is_some() || offset.is_some() {
            return (scale, offset);
        }
    }

    // Try TIFF SMinSampleValue/SMaxSampleValue as fallback — these aren't scale/offset
    // but some producers put scale in tag 34264 etc. For now, skip.

    (None, None)
}

/// Extract a named item from GDAL metadata XML like:
/// `<GDALMetadata><Item name="SCALE">0.5</Item><Item name="OFFSET">-32</Item></GDALMetadata>`
fn extract_xml_item(xml: &str, name: &str) -> Option<f64> {
    let pattern = format!("name=\"{}\"", name);
    if let Some(pos) = xml.find(&pattern) {
        if let Some(gt) = xml[pos..].find('>') {
            let after = &xml[pos + gt + 1..];
            if let Some(lt) = after.find('<') {
                return after[..lt].trim().parse().ok();
            }
        }
    }
    None
}

fn extract_shorts(value: &tiff::decoder::ifd::Value) -> Option<Vec<u16>> {
    match value {
        tiff::decoder::ifd::Value::List(items) => {
            let mut result = Vec::new();
            for item in items {
                match item {
                    tiff::decoder::ifd::Value::Short(v) => result.push(*v),
                    tiff::decoder::ifd::Value::Unsigned(v) => result.push(*v as u16),
                    _ => return None,
                }
            }
            Some(result)
        }
        _ => None,
    }
}

fn extract_doubles(value: &tiff::decoder::ifd::Value) -> Option<Vec<f64>> {
    match value {
        tiff::decoder::ifd::Value::List(items) => {
            let mut result = Vec::new();
            for item in items {
                match item {
                    tiff::decoder::ifd::Value::Double(v) => result.push(*v),
                    tiff::decoder::ifd::Value::Float(v) => result.push(*v as f64),
                    tiff::decoder::ifd::Value::Unsigned(v) => result.push(*v as f64),
                    tiff::decoder::ifd::Value::Short(v) => result.push(*v as f64),
                    _ => return None,
                }
            }
            Some(result)
        }
        // The decoder returns a tag of one value as that value, not a list.
        tiff::decoder::ifd::Value::Double(v) => Some(vec![*v]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_test_radar_dir() -> PathBuf {
        let candidates = ["testdata/radar", "../../testdata/radar"];
        for c in &candidates {
            let p = PathBuf::from(c);
            if p.is_dir() {
                return p;
            }
        }
        panic!("Cannot find testdata/radar directory");
    }

    fn find_first_tif(dir: &Path) -> PathBuf {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if name.ends_with(".tif") {
                return entry.path();
            }
        }
        panic!("No .tif files found in {}", dir.display());
    }

    #[test]
    fn direct_http_range_rejects_oversized_bodies_with_or_without_length() {
        use std::io::{Read, Write};
        for (response, succeeds) in [
            ("HTTP/1.1 206 Partial Content\r\nContent-Length: 9999999999\r\nConnection: close\r\n\r\n", false),
            ("HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nabcd\r\n0\r\n\r\n", false),
            ("HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n0\r\n\r\n", true),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/tile", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 4096];
                assert!(stream.read(&mut request).unwrap() > 0);
                stream.write_all(response.as_bytes()).unwrap();
            });
            let result = read_http_range(&reqwest::Client::new(), &url, 0..2, None);
            if succeeds {
                assert_eq!(result.unwrap().as_ref(), b"ab");
            } else {
                assert!(matches!(result, Err(DataServerError::Engine(ref message)) if message == "HTTP range body exceeds requested size"));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn encoded_tile_ranges_are_bounded_before_either_fetch_path() {
        let mut info = RemoteTileInfo {
            tile_offsets: vec![0],
            tile_byte_counts: vec![1],
            compression: TiffCompression::None,
            sample_type: SampleType::U8,
            predictor: 1,
            big_endian: false,
            tile_width: 1,
            tile_height: 1,
            generation: 0,
        };
        // Encoded input + raw decode (+1 overrun probe) + one-band native output.
        assert_eq!(remote_chunk_layout(&info, 1, 0).unwrap(), (1, 4, 0, 1));
        let store =
            ds_storage::DataStore::new(Arc::new(ds_storage::object_store::memory::InMemory::new()));
        let http = reqwest::Client::new();
        let metadata = tiny_meta(1, 1, 1);
        let file = Path::new("oversized");
        for count in [MAX_DECODED_TILE_BYTES as u64 + 1, u64::MAX] {
            info.tile_byte_counts[0] = count;
            // Missing object / invalid URL would yield a different error if either
            // path reached I/O. Tiny pixel dimensions cannot hide giant encodings.
            for result in [
                read_remote_chunk(
                    &store,
                    &"missing".into(),
                    &info,
                    &metadata,
                    0,
                    None,
                    file,
                    0,
                    0,
                    None,
                    &ObjectHealth::default(),
                ),
                read_http_chunk(
                    &http,
                    "invalid URL",
                    &info,
                    &metadata,
                    0,
                    None,
                    file,
                    0,
                    0,
                    None,
                    &ObjectHealth::default(),
                ),
            ] {
                assert!(
                    matches!(result, Err(TileReadError::Fatal(DataServerError::Engine(ref message))) if message == "Invalid or oversized encoded tile range")
                );
            }
        }
        info.tile_byte_counts[0] = 1;
        info.tile_offsets[0] = u64::MAX;
        assert!(remote_chunk_layout(&info, 1, 0).is_err());
        info.tile_offsets.clear();
        assert!(remote_chunk_layout(&info, 1, 0).is_err());
    }

    #[test]
    fn codecs_reject_expansion_past_metadata_before_unbounded_allocation() {
        use std::io::Write;
        let data = vec![42; 4096];
        let mut deflate =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        deflate.write_all(&data).unwrap();
        let deflate = deflate.finish().unwrap();
        let lzw = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
            .encode(&data)
            .unwrap();
        for (bytes, compression) in [
            (&data, TiffCompression::None),
            (&deflate, TiffCompression::Deflate),
            (&lzw, TiffCompression::Lzw),
        ] {
            assert_eq!(
                decompress_tile(bytes, compression, data.len()).unwrap(),
                data
            );
            assert!(decompress_tile(bytes, compression, 8).is_err());
            assert!(decompress_tile(bytes, compression, data.len() + 1).is_err());
        }
    }

    /// A fetch that answers `ResourceExhausted` (admission, not a failed
    /// store) keeps that class through `TileReadError::fetch`, so it ends the
    /// read at once: no retry, no transparent gap. Decode admission itself is
    /// pinned by `zero_decode_budget_rejects_real_local_and_remote_chunks`.
    #[test]
    fn a_fetch_answering_resource_exhausted_is_not_retried_or_converted_to_transparency() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result = read_remote_chunk_with_retry(
            || {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Err(TileReadError::fetch(DataServerError::ResourceExhausted))
            },
            0,
            0,
            0,
        );
        assert!(matches!(result, Err(DataServerError::ResourceExhausted)));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// A storage-side deadline keeps its class through the range-read
    /// context, so it ends the read at once instead of being retried as a
    /// failed fetch and then reported as one (#1051).
    #[test]
    fn a_storage_deadline_is_not_retried_as_a_failed_fetch() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result = read_remote_chunk_with_retry(
            || {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Err(TileReadError::fetch(range_read_error(
                    DataServerError::DeadlineExceeded,
                )))
            },
            0,
            0,
            0,
        );
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(matches!(
            TileReadError::fetch(range_read_error(DataServerError::Engine("503".into()))),
            TileReadError::Fetch(DataServerError::Storage(_))
        ));
    }

    /// #1051: a tile whose fetch fails on every attempt fails the whole read,
    /// with or without range coalescing, after its retries. It used to be an
    /// `Ok` nodata tile, which the no-TTL meta-tile and rendered caches kept
    /// as a transparent gap.
    #[test]
    fn a_fetch_failing_every_attempt_fails_the_read_and_caches_nothing() {
        let (meta, info, bytes) = batch_fixture();
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let failing = 136..200; // tile 2
        for batch_limit in [1, 4] {
            let cache = crate::cache::SourceTileCache::new(4096);
            let file = Path::new("failing-fixture");
            let attempts = std::sync::atomic::AtomicUsize::new(0);
            let fetch = |range: std::ops::Range<usize>| {
                if range == failing {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                if range.start <= failing.start && failing.end <= range.end {
                    return Err(DataServerError::Storage("503 Slow Down".into()).into());
                }
                Ok(Bytes::copy_from_slice(&bytes[range]))
            };
            let result = read_bbox_tiles(
                &coords,
                &info,
                &meta,
                Some(&cache),
                None,
                file,
                0,
                0,
                None,
                batch_limit,
                &fetch,
            );
            assert!(
                matches!(result, Err(DataServerError::ResourceExhausted)),
                "batch limit {batch_limit}: the failed tile fails the read"
            );
            assert_eq!(
                attempts.load(std::sync::atomic::Ordering::SeqCst),
                1 + TILE_FETCH_RETRIES as usize,
                "batch limit {batch_limit}: retried before failing"
            );
            assert!(
                !cache.contains_untracked(file, info.generation, 2, 0),
                "nothing is cached for the failed tile"
            );
        }
    }

    /// A fetch that fails once and then succeeds reads the tile's data.
    #[test]
    fn a_fetch_that_fails_once_reads_the_data_on_retry() {
        let (meta, info, bytes) = batch_fixture();
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let failing = 136..200; // tile 2
        let failures = std::sync::atomic::AtomicUsize::new(1);
        let fetch = |range: std::ops::Range<usize>| {
            if range == failing && failures.swap(0, std::sync::atomic::Ordering::SeqCst) > 0 {
                return Err(DataServerError::Storage("connection reset".into()).into());
            }
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        let tiles = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            None,
            None,
            Path::new("flaky-fixture"),
            0,
            0,
            None,
            1,
            &fetch,
        )
        .unwrap();
        assert_eq!(tiles.len(), 4);
        for (_, col, tile) in tiles {
            assert_eq!(tile_samples(&tile), Some(vec![col as f64 + 1.0; 64]));
        }
    }

    /// Bytes that arrive but do not decode stay a nodata gap, read once: a
    /// retry would decode the same bytes (#1051). Tile 1's byte count says 63
    /// bytes for a 64-byte uncompressed tile.
    #[test]
    fn bytes_that_do_not_decode_are_a_gap_without_retry() {
        let (meta, mut info, bytes) = batch_fixture();
        info.tile_byte_counts[1] = 63;
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let calls = std::sync::Mutex::new(Vec::new());
        let fetch = |range: std::ops::Range<usize>| {
            calls.lock().unwrap().push(range.clone());
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        let tiles = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            None,
            None,
            Path::new("corrupt-fixture"),
            0,
            0,
            None,
            1,
            &fetch,
        )
        .expect("an undecodable tile does not fail the read");
        for (_, col, tile) in tiles {
            let expected = (col != 1).then(|| vec![col as f64 + 1.0; 64]);
            assert_eq!(tile_samples(&tile), expected, "tile {col}");
        }
        let mut ranges = calls.lock().unwrap().clone();
        ranges.sort_by_key(|r| r.start);
        assert_eq!(ranges, [0..64, 68..131, 136..200, 204..268], "no retry");
    }

    /// A tile that does not exist (`byte_count == 0`) reads as nodata without
    /// any I/O.
    #[test]
    fn an_empty_tile_reads_as_nodata_without_io() {
        let (meta, mut info, bytes) = batch_fixture();
        info.tile_byte_counts[1] = 0;
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let fetch = |range: std::ops::Range<usize>| {
            assert_ne!(range.start, 68, "the empty tile is never fetched");
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        let tiles = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            None,
            None,
            Path::new("sparse-fixture"),
            0,
            0,
            None,
            1,
            &fetch,
        )
        .unwrap();
        for (_, col, tile) in tiles {
            let expected = (col != 1).then(|| vec![col as f64 + 1.0; 64]);
            assert_eq!(tile_samples(&tile), expected, "tile {col}");
        }
    }

    #[test]
    fn zero_decode_budget_rejects_real_local_and_remote_chunks() {
        const CHILD: &str = "MC_DECODE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "reader::tests::zero_decode_budget_rejects_real_local_and_remote_chunks",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("MC_GEOTIFF_DECODE_MEMORY_MB", "0")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let path = find_first_tif(&find_test_radar_dir());
        let source = DataSource::from_path(&path);
        let metadata = TiffMetadata::from_source(&source).unwrap();
        assert!(matches!(
            read_pixel(&source, &metadata, 0, 0, None, &path, 0),
            Err(DataServerError::ResourceExhausted)
        ));
        let info = RemoteTileInfo {
            tile_offsets: vec![0],
            tile_byte_counts: vec![1],
            compression: TiffCompression::None,
            sample_type: SampleType::U8,
            predictor: 1,
            big_endian: false,
            tile_width: 1,
            tile_height: 1,
            generation: 0,
        };
        let store =
            ds_storage::DataStore::new(Arc::new(ds_storage::object_store::memory::InMemory::new()));
        // Admission fails before fetching even a missing object, and the same
        // reservation path serves explicit HTTP sources.
        assert!(matches!(
            read_remote_chunk(
                &store,
                &ds_storage::object_store::path::Path::from("missing"),
                &info,
                &tiny_meta(1, 1, 1),
                0,
                None,
                &path,
                0,
                0,
                None,
                &ObjectHealth::default(),
            ),
            Err(TileReadError::Fatal(DataServerError::ResourceExhausted))
        ));
        assert_eq!(crate::decode_budget::metrics(), (0, 0, 2));
        let config: ds_core::config::GeoTiffConfig = serde_json::from_value(serde_json::json!({
            "filename_template": "radar_%Y%m%dT%H%MZ.tif", "parameter": "reflectivity", "unit": "dBZ"
        })).unwrap();
        let engine = crate::GeoTiffEngine::new(
            "zero-budget",
            Some(find_test_radar_dir().to_str().unwrap()),
            &config,
        )
        .unwrap();
        let (lon, lat) = metadata.geo_transform.pixel_to_world(50, 50);
        assert!(matches!(
            engine.query_point(lat, lon, None, None),
            Err(DataServerError::ResourceExhausted)
        ));
        assert!(matches!(
            engine.query_bbox(lon, lat, lon + 0.01, lat + 0.01, None, None),
            Err(DataServerError::ResourceExhausted)
        ));
    }

    /// Regression test for #204: a `DataSource::LocalFile` opens its file
    /// exactly once and every later decoder open reads the same handle, so
    /// per-request rendering makes no `File::open` of the path.
    #[test]
    fn local_file_opens_once_and_reuses_across_calls() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);

        let source = DataSource::from_path(&tif_path);
        let handle_of = |source: &DataSource| match source {
            DataSource::LocalFile { handle, .. } => {
                let (file, _) = handle
                    .get()
                    .expect("handle opened by the first decoder open")
                    .as_ref()
                    .expect("the fixture opens");
                Arc::as_ptr(file)
            }
            _ => panic!("from_path should produce LocalFile"),
        };
        // First open populates the handle.
        let _decoder1 = source.open_decoder().expect("first open");
        let opened = handle_of(&source);

        // Subsequent opens must NOT open the path again.
        for _ in 0..5 {
            let _ = source.open_decoder().expect("subsequent open");
            assert_eq!(
                handle_of(&source),
                opened,
                "open_decoder must reuse the cached handle, not open the path again"
            );
        }

        // Cloning the DataSource shares the handle too.
        let source_clone = source.clone();
        let _ = source_clone.open_decoder().unwrap();
        assert_eq!(
            handle_of(&source_clone),
            opened,
            "Clone must share the handle"
        );
    }

    /// A local file shorter now than when it was catalogued: its tiles are
    /// read through the handle by position, so a tile past the file's
    /// current end fails that read as a failed read, `ResourceExhausted`,
    /// and the bytes before it still read. The handle here is a second file
    /// holding the catalogued file's first bytes: no file changes under a
    /// reader.
    #[test]
    fn a_local_tile_past_the_files_current_end_is_a_read_error() {
        let bytes = std::fs::read(find_first_tif(&find_test_radar_dir())).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "meteocore_short_local_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let catalogued_path = dir.join("catalogued.tif");
        std::fs::write(&catalogued_path, &bytes).unwrap();
        let catalogued = DataSource::from_path(&catalogued_path);
        let metadata = TiffMetadata::from_source(&catalogued).expect("the fixture parses");

        // The first full-resolution tile's offset: everything before it
        // (the header and its tag values) stays readable.
        let (_, layout) = TiffMetadata::parse_header(Bytes::from(bytes.clone()), String::new())
            .expect("the fixture is a COG");
        let tiles_start = layout
            .tile_offsets
            .iter()
            .copied()
            .filter(|&o| o > 0)
            .min()
            .unwrap() as usize;
        let short_path = dir.join("short.tif");
        std::fs::write(&short_path, &bytes[..tiles_start]).unwrap();

        let identity = match &catalogued {
            DataSource::LocalFile { handle, .. } => handle.get().unwrap().as_ref().unwrap().1,
            _ => unreachable!(),
        };
        let short = DataSource::LocalFile {
            path: catalogued_path.clone(),
            handle: Arc::new(OnceLock::from(Ok((
                Arc::new(File::open(&short_path).unwrap()),
                identity,
            )))),
        };
        assert_eq!(
            TiffMetadata::from_source(&short).unwrap().width,
            metadata.width,
            "the header before the tiles still reads"
        );

        let (cols, rows) = (metadata.tile_width.min(metadata.width), 1);
        let read = |source: &DataSource| {
            read_bbox(
                source,
                &metadata,
                0,
                0,
                cols,
                rows,
                None,
                &catalogued_path,
                0,
            )
        };
        // Read the short handle first: the decoded-chunk cache keys on the
        // catalogued identity, which both sources share.
        let error = read(&short).expect_err("a tile past the file's end");
        assert!(
            matches!(error, DataServerError::ResourceExhausted),
            "a failed read is a 503: {error:?}"
        );
        assert_eq!(read(&catalogued).unwrap().len(), cols as usize);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn header_read_parses_same_metadata_as_full_file() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);

        // Full-file path: parse from local file
        let full_meta = TiffMetadata::from_source(&DataSource::from_path(&tif_path)).unwrap();

        // Range-read path: use local store + get_range
        let (store, _prefix) = ds_storage::build_store(dir.to_str().unwrap()).unwrap();
        let filename = tif_path.file_name().unwrap().to_str().unwrap();
        let obj_path = ds_storage::object_store::path::Path::from(filename);
        let file_size = std::fs::metadata(&tif_path).unwrap().len();

        let (header_meta, tile_info) = TiffMetadata::from_header_read(&store, &obj_path, file_size)
            .expect("the header range read succeeds")
            .expect("from_header_read should succeed on test COG");

        // Metadata should match
        assert_eq!(full_meta.width, header_meta.width);
        assert_eq!(full_meta.height, header_meta.height);
        assert_eq!(full_meta.tile_width, header_meta.tile_width);
        assert_eq!(full_meta.tile_height, header_meta.tile_height);
        assert_eq!(full_meta.tiles_across, header_meta.tiles_across);
        assert_eq!(full_meta.tiles_down, header_meta.tiles_down);
        assert_eq!(full_meta.nodata, header_meta.nodata);
        assert_eq!(full_meta.scale, header_meta.scale);
        assert_eq!(full_meta.offset, header_meta.offset);

        // Tile info should be populated
        let total_tiles = (header_meta.tiles_across * header_meta.tiles_down) as usize;
        assert_eq!(tile_info.tile_offsets.len(), total_tiles);
        assert_eq!(tile_info.tile_byte_counts.len(), total_tiles);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn range_read_pixel_matches_full_file_pixel() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);

        // Full-file read
        let full_meta = TiffMetadata::from_source(&DataSource::from_path(&tif_path)).unwrap();
        let full_source = DataSource::from_path(&tif_path);

        // Range-read setup
        let (store, _prefix) = ds_storage::build_store(dir.to_str().unwrap()).unwrap();
        let filename = tif_path.file_name().unwrap().to_str().unwrap();
        let obj_path = ds_storage::object_store::path::Path::from(filename);
        let file_size = std::fs::metadata(&tif_path).unwrap().len();

        let (header_meta, tile_info) = TiffMetadata::from_header_read(&store, &obj_path, file_size)
            .unwrap()
            .unwrap();

        let remote_source = DataSource::remote(store.clone(), obj_path, tile_info);

        // Compare several pixel values
        let test_coords = [
            (0, 0),
            (full_meta.width / 2, full_meta.height / 2),
            (full_meta.width - 1, full_meta.height - 1),
            (full_meta.tile_width, full_meta.tile_height), // second tile
        ];

        for (col, row) in test_coords {
            let full_val =
                read_pixel(&full_source, &full_meta, col, row, None, &tif_path, 0).unwrap();
            let range_val =
                read_pixel(&remote_source, &header_meta, col, row, None, &tif_path, 0).unwrap();
            assert_eq!(
                full_val, range_val,
                "Pixel mismatch at ({}, {}): full={:?} vs range={:?}",
                col, row, full_val, range_val
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tile_cache_avoids_refetch() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);

        let (store, _prefix) = ds_storage::build_store(dir.to_str().unwrap()).unwrap();
        let filename = tif_path.file_name().unwrap().to_str().unwrap();
        let obj_path = ds_storage::object_store::path::Path::from(filename);
        let file_size = std::fs::metadata(&tif_path).unwrap().len();

        let (meta, tile_info) = TiffMetadata::from_header_read(&store, &obj_path, file_size)
            .unwrap()
            .unwrap();

        let remote_source = DataSource::remote(store.clone(), obj_path, tile_info);

        let cache = crate::cache::SourceTileCache::new(64 * 1024 * 1024);
        let pseudo_path = PathBuf::from(filename);

        // First read: cache miss
        let val1 = read_pixel(&remote_source, &meta, 0, 0, Some(&cache), &pseudo_path, 0).unwrap();
        let (hits, misses) = cache.stats();
        assert_eq!(misses, 1);
        assert_eq!(hits, 0);
        let fetched = store.bytes_read();

        // Second read: the decoded chunk answers before the compressed cache.
        let val2 = read_pixel(&remote_source, &meta, 0, 0, Some(&cache), &pseudo_path, 0).unwrap();
        assert_eq!(val1, val2);
        assert_eq!(cache.stats(), (0, 1));
        assert_eq!(store.bytes_read(), fetched);

        // Without a decoded scope, the compressed bytes are reused.
        let DataSource::Remote {
            path, tile_info, ..
        } = &remote_source
        else {
            unreachable!()
        };
        let tile = read_encoded_chunk(
            tile_info,
            &meta,
            0,
            Some(&cache),
            None,
            &pseudo_path,
            0,
            0,
            &|range| Ok(store.get_range(path, range).unwrap()),
        )
        .unwrap();
        assert!(tile.chunk.is_some());
        assert_eq!(cache.stats(), (1, 1));
        assert_eq!(store.bytes_read(), fetched);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_deadline_reaches_both_rayon_fetch_paths_without_io() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);
        let (store, _) = ds_storage::build_store(dir.to_str().unwrap()).unwrap();
        let obj_path = ds_storage::object_store::path::Path::from(
            tif_path.file_name().unwrap().to_str().unwrap(),
        );
        let (metadata, tile_info) = TiffMetadata::from_header_read(
            &store,
            &obj_path,
            std::fs::metadata(&tif_path).unwrap().len(),
        )
        .unwrap()
        .unwrap();
        let read_before = store.bytes_read();
        let remote = DataSource::remote(store.clone(), obj_path, tile_info.clone());
        let http = DataSource::http(
            "http://127.0.0.1:9/unreachable".into(),
            Arc::new(reqwest::Client::new()),
            tile_info,
        );
        let _scope = ds_core::deadline::enter(Some(std::time::Instant::now()));
        for source in [remote, http] {
            let result = read_bbox(
                &source,
                &metadata,
                0,
                0,
                metadata.tile_width.min(metadata.width),
                metadata.tile_height.min(metadata.height),
                None,
                &tif_path,
                0,
            );
            assert!(
                matches!(result, Err(DataServerError::DeadlineExceeded)),
                "{result:?}"
            );
        }
        assert_eq!(store.bytes_read(), read_before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_http_range_wait_uses_the_interactive_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/slow", listener.local_addr().unwrap());
        let (stop, stopped) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut connections = Vec::new();
            loop {
                if stopped.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => connections.push(stream), // Intentionally never send headers.
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            }
        });
        let handle = tokio::runtime::Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            let _scope = ds_core::deadline::enter(Some(
                std::time::Instant::now() + std::time::Duration::from_millis(50),
            ));
            read_http_range(&reqwest::Client::new(), &url, 0..1, Some(&handle))
        })
        .await
        .unwrap();
        stop.send(()).unwrap();
        server.join().unwrap();
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
    }

    /// Real-origin diagnostic, deliberately excluded from deterministic CI.
    /// Set MC_COG_BENCH_URL and MC_COG_BENCH_SIZE to a recent public OPERA COG.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires a public COG URL; see docs/performance/cog-range-batching.md"]
    async fn benchmark_cold_cog_ranges() {
        use rayon::prelude::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let url = std::env::var("MC_COG_BENCH_URL").unwrap();
        let size = std::env::var("MC_COG_BENCH_SIZE").unwrap().parse().unwrap();
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap();
        let HttpHeaderRead::Cog(header) = TiffMetadata::from_http_header_read(&http, &url, size)
            .await
            .unwrap()
        else {
            panic!("MC_COG_BENCH_URL must name a COG served by range");
        };
        let (meta, info) = *header;
        let handle = tokio::runtime::Handle::current();
        let calls = AtomicUsize::new(0);
        let transferred = AtomicUsize::new(0);
        let fetch = |range: std::ops::Range<usize>| {
            calls.fetch_add(1, Ordering::Relaxed);
            let bytes = read_http_range(&http, &url, range, Some(&handle))?;
            transferred.fetch_add(bytes.len(), Ordering::Relaxed);
            Ok(bytes)
        };
        // Full-resolution central 10 × 7 source tiles; then a sparse sample of
        // the same region, where the overfetch policy should avoid large gaps.
        let col0 = meta.tiles_across.saturating_sub(10) / 2;
        let row0 = meta.tiles_down.saturating_sub(7) / 2;
        for sparse in [false, true] {
            let coords: Vec<_> = (row0..(row0 + 7).min(meta.tiles_down))
                .flat_map(|r| {
                    (col0..(col0 + 10).min(meta.tiles_across))
                        .filter(move |c| !sparse || c % 3 == 0)
                        .map(move |c| (r, c))
                })
                .collect();
            let mut reference = None;
            for run in 0..6 {
                // Alternate order to expose connection warm-up and origin noise.
                for batched in if run % 2 == 0 {
                    [false, true]
                } else {
                    [true, false]
                } {
                    calls.store(0, Ordering::Relaxed);
                    transferred.store(0, Ordering::Relaxed);
                    let start = std::time::Instant::now();
                    let mut tiles = if batched {
                        read_bbox_tiles(
                            &coords,
                            &info,
                            &meta,
                            None,
                            None,
                            Path::new("benchmark"),
                            0,
                            0,
                            None,
                            crate::range_batch::limit(),
                            &fetch,
                        )
                        .unwrap()
                    } else {
                        TILE_FETCH_POOL.install(|| {
                            coords
                                .par_iter()
                                .map(|&(r, c)| {
                                    let chunk = safe_tile_index(r, meta.tiles_across, c).unwrap();
                                    (
                                        r,
                                        c,
                                        read_encoded_chunk(
                                            &info,
                                            &meta,
                                            chunk,
                                            None,
                                            None,
                                            Path::new("benchmark"),
                                            0,
                                            0,
                                            &fetch,
                                        )
                                        .unwrap(),
                                    )
                                })
                                .collect::<Vec<_>>()
                        })
                    };
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    tiles.sort_by_key(|(r, c, _)| (*r, *c));
                    let values: Vec<_> = tiles.iter().map(|(_, _, t)| tile_samples(t)).collect();
                    if let Some(reference) = &reference {
                        assert_eq!(&values, reference);
                    } else {
                        reference = Some(values);
                    }
                    eprintln!("COG_BENCH sparse={sparse} batched={batched} run={run} tiles={} calls={} bytes={} ms={elapsed:.1}", coords.len(), calls.load(Ordering::Relaxed), transferred.load(Ordering::Relaxed));
                }
            }
        }
    }

    /// #1314 review: a coalesced read counts one fill for each tile it
    /// inserted into the tile cache, sharing the read's time and not the
    /// decodes after it; a tile another reader cached meanwhile is not one.
    /// Before, the batch's timer ran through every tile's decode and counted
    /// every tile of the batch.
    #[test]
    fn a_coalesced_read_counts_the_tiles_it_inserted_at_its_reads_time() {
        let (meta, info, bytes) = batch_fixture();
        let cache = crate::cache::SourceTileCache::new(4096);
        let file = Path::new("batch-fixture");
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let read = std::time::Duration::from_millis(300);
        // Tile 1 is cached, so tile 0 is read alone and tiles 2 and 3 in
        // one read, during which another reader caches tile 3.
        cache.insert(
            file,
            info.generation,
            1,
            0,
            Bytes::copy_from_slice(&bytes[68..132]),
        );
        let fetch = |range: std::ops::Range<usize>| {
            if range.len() > 64 {
                std::thread::sleep(read);
                cache.insert(
                    file,
                    info.generation,
                    3,
                    0,
                    Bytes::copy_from_slice(&bytes[204..268]),
                );
            }
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        let result = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            0,
            None,
            4,
            &fetch,
        )
        .unwrap();
        assert_eq!(result.len(), 4);
        let churn = cache.metrics().churn;
        assert_eq!(churn.fills, 2, "tile 0 alone, tile 2 from the batch");
        let time = std::time::Duration::from_nanos(churn.fill_nanos);
        assert!(time >= read, "{time:?}");
        assert!(time < 2 * read, "the batch's read once: {time:?}");
    }

    fn batch_fixture() -> (TiffMetadata, RemoteTileInfo, Vec<u8>) {
        let meta = tiny_meta(32, 8, 8);
        let info = RemoteTileInfo {
            tile_offsets: vec![0, 68, 136, 204],
            tile_byte_counts: vec![64; 4],
            compression: TiffCompression::None,
            sample_type: SampleType::U8,
            predictor: 1,
            big_endian: false,
            tile_width: 8,
            tile_height: 8,
            generation: 0,
        };
        let mut bytes = vec![255; 268];
        for (i, &start) in info.tile_offsets.iter().enumerate() {
            bytes[start as usize..start as usize + 64].fill(i as u8 + 1);
        }
        (meta, info, bytes)
    }

    #[test]
    fn batched_misses_preserve_pixels_cache_boundaries_and_ifd_identity() {
        let (meta, info, bytes) = batch_fixture();
        let cache = crate::cache::SourceTileCache::new(4096);
        let file = Path::new("batch-fixture");
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let calls = std::sync::Mutex::new(Vec::new());
        let fetch = |range: std::ops::Range<usize>| {
            calls.lock().unwrap().push(range.clone());
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        // A cached middle tile must not be re-fetched: its 64-byte hole
        // exceeds the allowed overfetch ratio for these tiny tiles.
        cache.insert(
            file,
            info.generation,
            1,
            0,
            Bytes::copy_from_slice(&bytes[68..132]),
        );
        let result = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            0,
            None,
            4,
            &fetch,
        )
        .unwrap();
        for (_, col, tile) in result {
            assert_eq!(tile_samples(&tile), Some(vec![col as f64 + 1.0; 64]));
        }
        let mut ranges = calls.lock().unwrap().clone();
        ranges.sort_by_key(|r| r.start);
        assert_eq!(ranges, [0..64, 136..268]);
        assert_eq!(
            cache.stats(),
            (1, 3),
            "planning does not double-count lookups"
        );
        assert_eq!(
            cache.weight(),
            4 * (64 + 32),
            "cache charges only individually owned tile bytes"
        );
        calls.lock().unwrap().clear();
        read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            0,
            None,
            4,
            &fetch,
        )
        .unwrap();
        assert!(calls.lock().unwrap().is_empty(), "warm hits never fetch");
        assert_eq!(cache.stats(), (5, 3), "one hit per warm tile");
        read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            0,
            None,
            1,
            &fetch,
        )
        .unwrap();
        assert!(
            calls.lock().unwrap().is_empty(),
            "disabled mode keeps worker-time cache hits"
        );
        read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            1,
            None,
            4,
            &fetch,
        )
        .unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1, "another IFD is cold");
        assert_eq!(calls.lock().unwrap()[0], 0..268);
        calls.lock().unwrap().clear();
        read_bbox_tiles(
            &coords, &info, &meta, None, None, file, 0, 0, None, 4, &fetch,
        )
        .unwrap();
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "batching works without a cache"
        );
        assert_eq!(calls.lock().unwrap()[0], 0..268);
    }

    /// #1004: a render cut off by its deadline keeps the tiles it already
    /// fetched, so the client's retry fetches only the rest.
    #[test]
    fn a_deadline_cut_read_keeps_fetched_tiles_for_the_retry() {
        let (meta, info, bytes) = batch_fixture();
        let cache = crate::cache::SourceTileCache::new(4096);
        let file = Path::new("deadline-fixture");
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let slow = 204..268; // tile 3
        let calls = std::sync::Mutex::new(Vec::new());
        let cut = |range: std::ops::Range<usize>| {
            calls.lock().unwrap().push(range.clone());
            if range == slow {
                // This read outlives the deadline: the others land first, as
                // on a store, then the storage bridge reports the deadline.
                let waited = std::time::Instant::now();
                while (0..3).any(|chunk| !cache.contains_untracked(file, info.generation, chunk, 0))
                    && waited.elapsed() < std::time::Duration::from_secs(10)
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                return Err(DataServerError::DeadlineExceeded.into());
            }
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        let result = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            0,
            None,
            1,
            &cut,
        );
        assert!(
            matches!(result, Err(DataServerError::DeadlineExceeded)),
            "the deadline fails the read"
        );
        for chunk in 0..3 {
            assert!(
                cache.contains_untracked(file, info.generation, chunk, 0),
                "tile {chunk} kept"
            );
        }
        assert!(!cache.contains_untracked(file, info.generation, 3, 0));

        calls.lock().unwrap().clear();
        let retry = |range: std::ops::Range<usize>| {
            calls.lock().unwrap().push(range.clone());
            Ok(Bytes::copy_from_slice(&bytes[range]))
        };
        let tiles = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            Some(&cache),
            None,
            file,
            0,
            0,
            None,
            1,
            &retry,
        )
        .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [slow],
            "the retry fetches the rest only"
        );
        for (_, col, tile) in tiles {
            assert_eq!(tile_samples(&tile), Some(vec![col as f64 + 1.0; 64]));
        }
    }

    #[test]
    fn batch_short_reads_fall_back_but_deadlines_and_bad_metadata_fail() {
        // Isolate the process-wide budget so the assertion inside the first
        // fallback fetch cannot race another test's decode admission.
        if std::env::var_os("MC_TEST_COG_FALLBACK_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "reader::tests::batch_short_reads_fall_back_but_deadlines_and_bad_metadata_fail", "--nocapture"])
                .env("MC_TEST_COG_FALLBACK_CHILD", "1")
                .env("MC_GEOTIFF_DECODE_MEMORY_MB", "1")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        let (meta, mut info, bytes) = batch_fixture();
        let coords = [(0, 0), (0, 1), (0, 2), (0, 3)];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetch =
            |range: std::ops::Range<usize>| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if range.len() > 64 {
                    Ok(Bytes::new())
                } else {
                    if call == 1 {
                        assert_eq!(
                        crate::decode_budget::metrics().0,
                        remote_chunk_layout(&info, meta.samples_per_pixel, 0).unwrap().1 as u64,
                        "first fallback read owns only its tile reservation, not the failed batch"
                    );
                    }
                    Ok(Bytes::copy_from_slice(&bytes[range]))
                }
            };
        let result = read_bbox_tiles(
            &coords,
            &info,
            &meta,
            None,
            None,
            Path::new("short"),
            0,
            0,
            None,
            4,
            &fetch,
        )
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 5);
        assert!(result
            .iter()
            .all(|(_, col, tile)| tile_samples(tile) == Some(vec![*col as f64 + 1.0; 64])));
        for error in [
            DataServerError::DeadlineExceeded,
            DataServerError::ResourceExhausted,
        ] {
            let deadline_error = matches!(error, DataServerError::DeadlineExceeded);
            let result = read_bbox_tiles(
                &coords,
                &info,
                &meta,
                None,
                None,
                Path::new("failed"),
                0,
                0,
                None,
                4,
                &|_| {
                    if deadline_error {
                        Err(DataServerError::DeadlineExceeded.into())
                    } else {
                        Err(DataServerError::ResourceExhausted.into())
                    }
                },
            );
            assert!(matches!(
                result,
                Err(DataServerError::DeadlineExceeded | DataServerError::ResourceExhausted)
            ));
        }
        info.tile_byte_counts[3] = u64::MAX;
        assert!(read_bbox_tiles(
            &coords,
            &info,
            &meta,
            None,
            None,
            Path::new("bad"),
            0,
            0,
            None,
            4,
            &|_| panic!("invalid last tile must fail before any I/O")
        )
        .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn coalesced_object_store_and_http_bbox_match() {
        if std::env::var_os("MC_TEST_COG_BATCH_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "reader::tests::coalesced_object_store_and_http_bbox_match",
                    "--nocapture",
                ])
                .env("MC_TEST_COG_BATCH_CHILD", "1")
                .env("MC_COG_RANGE_BATCH_TILES", "4")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        use std::io::{Read, Write};
        let (meta, info, bytes) = batch_fixture();
        use ds_storage::object_store::ObjectStoreExt;
        let objects = Arc::new(ds_storage::object_store::memory::InMemory::new());
        objects
            .put(&"tiles".into(), Bytes::copy_from_slice(&bytes).into())
            .await
            .unwrap();
        let store = ds_storage::DataStore::new(objects);
        let remote = DataSource::remote(store.clone(), "tiles".into(), info.clone());
        let expected = read_bbox(&remote, &meta, 0, 0, 32, 8, None, Path::new("tiles"), 0).unwrap();
        assert_eq!(
            store.bytes_read(),
            268,
            "one nearby range, including its bounded gaps"
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/tiles", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            assert!(String::from_utf8(request)
                .unwrap()
                .to_lowercase()
                .contains("range: bytes=0-267"));
            stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 268\r\nConnection: close\r\n\r\n").unwrap();
            stream.write_all(&bytes).unwrap();
        });
        let http = DataSource::http(url, Arc::new(reqwest::Client::new()), info);
        let result = read_bbox(&http, &meta, 0, 0, 32, 8, None, Path::new("tiles"), 0).unwrap();
        assert_eq!(result, expected);
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parallel_read_bbox_matches_sequential() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);

        // Sequential: read via local file (uses decode_chunk_f64 path)
        let full_meta = TiffMetadata::from_source(&DataSource::from_path(&tif_path)).unwrap();
        let full_source = DataSource::from_path(&tif_path);

        // Pick a bbox that spans multiple tiles but stays under the area budget
        let col_start = 0;
        let row_start = 0;
        let max_side = ((ds_core::feature::MAX_AREA_VALUES as f64).sqrt() as u32)
            .min(full_meta.tile_width * 2);
        let col_end = max_side.min(full_meta.width);
        let row_end = max_side.min(full_meta.height);

        let sequential_result = read_bbox(
            &full_source,
            &full_meta,
            col_start,
            row_start,
            col_end,
            row_end,
            None,
            &tif_path,
            0,
        )
        .unwrap();

        // Parallel: read via remote source (uses read_bbox_parallel path)
        let (store, _prefix) = ds_storage::build_store(dir.to_str().unwrap()).unwrap();
        let filename = tif_path.file_name().unwrap().to_str().unwrap();
        let obj_path = ds_storage::object_store::path::Path::from(filename);
        let file_size = std::fs::metadata(&tif_path).unwrap().len();

        let (header_meta, tile_info) = TiffMetadata::from_header_read(&store, &obj_path, file_size)
            .unwrap()
            .unwrap();

        let remote_source = DataSource::remote(store.clone(), obj_path, tile_info);

        let cache = crate::cache::SourceTileCache::new(64 * 1024 * 1024);
        let pseudo_path = PathBuf::from(filename);

        let parallel_result = read_bbox(
            &remote_source,
            &header_meta,
            col_start,
            row_start,
            col_end,
            row_end,
            Some(&cache),
            &pseudo_path,
            0,
        )
        .unwrap();

        assert_eq!(
            sequential_result.len(),
            parallel_result.len(),
            "Result lengths differ: sequential={} vs parallel={}",
            sequential_result.len(),
            parallel_result.len()
        );

        let mut mismatches = 0;
        for (i, (s, p)) in sequential_result
            .iter()
            .zip(parallel_result.iter())
            .enumerate()
        {
            if s != p {
                if mismatches < 5 {
                    eprintln!(
                        "Mismatch at index {}: sequential={:?}, parallel={:?}",
                        i, s, p
                    );
                }
                mismatches += 1;
            }
        }
        assert_eq!(
            mismatches,
            0,
            "{} pixel mismatches out of {} total pixels",
            mismatches,
            sequential_result.len()
        );
    }

    // --- Overview selection (latency-cliff) tests ---

    /// Mirrors the production FMI radar composite COG: a 4963×7316 base with a
    /// power-of-two overview pyramid whose largest overview is 2481 px wide.
    /// CRS is WGS84 so bbox-to-pixel is an axis-aligned scale, letting these
    /// tests reason purely about the overview-selection arithmetic.
    fn fmi_like_meta() -> TiffMetadata {
        let ov = |ifd: usize, w: u32, h: u32| OverviewLevel {
            ifd_index: ifd,
            width: w,
            height: h,
            tile_width: 256,
            tile_height: 256,
            tiles_across: w.div_ceil(256),
            tiles_down: h.div_ceil(256),
            planar: false,
            tile_info: None,
        };
        TiffMetadata {
            width: 4963,
            height: 7316,
            tile_width: 256,
            tile_height: 256,
            tiles_across: 4963u32.div_ceil(256),
            tiles_down: 7316u32.div_ceil(256),
            samples_per_pixel: 1,
            planar: false,
            // A valid WGS84 extent (20–30°E, 55–70°N) so bbox→pixel is a clean
            // affine scale; the absolute geography is irrelevant to the test.
            geo_transform: ds_core::geo::GeoTransform {
                origin_x: 20.0,
                origin_y: 70.0,
                pixel_width: 10.0 / 4963.0,
                pixel_height: 15.0 / 7316.0,
                width: 4963,
                height: 7316,
                crs: ds_core::geo::Crs::Wgs84,
            },
            nodata: Some(255.0),
            scale: None,
            offset: None,
            sample_type: None,
            overviews: vec![
                ov(1, 2481, 3658),
                ov(2, 1240, 1829),
                ov(3, 620, 914),
                ov(4, 310, 457),
                ov(5, 155, 228),
            ],
            epsg: None,
        }
    }

    // Full geographic extent of `fmi_like_meta` (west, south, east, north).
    const FULL: (f64, f64, f64, f64) = (20.0, 55.0, 30.0, 70.0);

    #[test]
    fn select_overview_just_above_cliff_uses_overview_not_full_res() {
        let m = fmi_like_meta();
        // 2650 px is just above the 2481-px largest overview. Under the old
        // strict never-upscale rule this returned None → full-res 36 MP decode.
        let ov = m
            .select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 2650, 2177)
            .expect("must use an overview, not fall back to full resolution");
        assert_eq!(ov.ifd_index, 1, "should pick the 2481-px overview");
    }

    #[test]
    fn select_overview_largest_retina_still_avoids_full_res() {
        let m = fmi_like_meta();
        // 3783 px (a 1.52× upscale off ov0) must still use the overview.
        let ov = m
            .select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 3783, 3108)
            .expect("3783-wide output should still use an overview");
        assert_eq!(ov.ifd_index, 1);
    }

    #[test]
    fn select_overview_full_res_when_output_matches_base() {
        let m = fmi_like_meta();
        // At native resolution no coarser level clears the upscale floor, so
        // full resolution is the correct choice.
        assert!(m
            .select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 4963, 7316)
            .is_none());
    }

    #[test]
    fn select_overview_mid_zoom_unchanged_never_upscales() {
        let m = fmi_like_meta();
        // 1300-wide output is satisfied by ov0 (2481 ≥ 1300) without upscaling,
        // so the bounded-upscale pass must NOT engage: selection is identical to
        // the original strict never-upscale behaviour. Guards against the fix
        // silently retuning every mid-zoom level to a coarser overview.
        let ov = m
            .select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 1300, 1068)
            .unwrap();
        assert_eq!(
            ov.ifd_index, 1,
            "mid-zoom must still pick ov0, not a coarser level"
        );
    }

    #[test]
    fn select_overview_bounded_upscale_caps_at_2x() {
        // Sparse pyramid: biggest overview is a 3× decimation (1654 px), leaving
        // a >2× gap to full resolution. An output needing more than a 2× upscale
        // off that overview must read full resolution, not upscale the overview 3×.
        let ov = |ifd: usize, w: u32, h: u32| OverviewLevel {
            ifd_index: ifd,
            width: w,
            height: h,
            tile_width: 256,
            tile_height: 256,
            tiles_across: w.div_ceil(256),
            tiles_down: h.div_ceil(256),
            planar: false,
            tile_info: None,
        };
        let mut m = fmi_like_meta();
        m.overviews = vec![ov(1, 1654, 2439), ov(2, 620, 914)];
        // 3000 px ≤ 2× of 1654 (1.81× upscale) → use the overview.
        assert_eq!(
            m.select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 3000, 1000)
                .unwrap()
                .ifd_index,
            1
        );
        // 3500 px > 2× of 1654 → full resolution, not a 2.1× upscale.
        assert!(m
            .select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 3500, 1000)
            .is_none());
        // Row axis binds independently: width fits (1500 ≤ 1654) but height needs
        // a >2× upscale (min_rows = 2500 > 2439), so it must still fall to full
        // resolution. Guards the `(r1 - r0) >= min_rows` half of Pass 2.
        assert!(
            m.select_overview(FULL.0, FULL.1, FULL.2, FULL.3, 3000, 5000)
                .is_none(),
            "row axis exceeds 2× overview height → must read full resolution"
        );
    }

    /// Like `fmi_like_meta` but in the production CRS (EPSG:3067 / TM35FIN), so
    /// `bbox_to_pixels` exercises the 20-samples-per-edge curvature envelope
    /// rather than a clean axis-aligned scale.
    fn tm35fin_meta() -> TiffMetadata {
        let mut m = fmi_like_meta();
        m.geo_transform = ds_core::geo::GeoTransform {
            origin_x: 150_000.0,
            origin_y: 7_780_000.0,
            pixel_width: 115.0,
            pixel_height: 153.0,
            width: 4963,
            height: 7316,
            crs: ds_core::geo::Crs::TransverseMercator {
                lat0: 0.0,
                lon0: 27.0_f64.to_radians(),
                k0: 0.9996,
                false_e: 500_000.0,
                false_n: 0.0,
                figure: Ellipsoid::WGS84,
            },
        };
        m
    }

    #[test]
    fn select_overview_cliff_fix_holds_for_projected_crs() {
        let m = tm35fin_meta();
        // Generous Finland lon/lat bbox (covers the grid). Under TM the pixel
        // counts come from the curvature envelope, not a clean affine scale. A
        // 2650-px retina GetMap must still use the overview (ifd 1), not the
        // 36 MP full resolution — the same cliff fix, on the real projection.
        let ov = m
            .select_overview(18.0, 58.0, 33.0, 71.0, 2650, 2177)
            .expect("projected-CRS retina render must use an overview, not full-res");
        assert_eq!(ov.ifd_index, 1);
    }

    // --- Nodata comparison tests ---

    fn meta_with_nodata(nodata: f64) -> TiffMetadata {
        TiffMetadata {
            width: 1,
            height: 1,
            tile_width: 1,
            tile_height: 1,
            tiles_across: 1,
            tiles_down: 1,
            samples_per_pixel: 1,
            planar: false,
            geo_transform: ds_core::geo::GeoTransform {
                origin_x: 0.0,
                origin_y: 0.0,
                pixel_width: 1.0,
                pixel_height: 1.0,
                width: 1,
                height: 1,
                crs: ds_core::geo::Crs::Wgs84,
            },
            nodata: Some(nodata),
            scale: None,
            offset: None,
            sample_type: None,
            overviews: Vec::new(),
            epsg: None,
        }
    }

    #[test]
    fn nodata_integer_exact_match() {
        let meta = meta_with_nodata(255.0);
        assert!(meta.is_nodata_raw(255.0));
        assert!(!meta.is_nodata_raw(254.0));
        assert!(!meta.is_nodata_raw(255.5));
    }

    #[test]
    fn nodata_negative_integer() {
        let meta = meta_with_nodata(-9999.0);
        assert!(meta.is_nodata_raw(-9999.0));
        assert!(!meta.is_nodata_raw(-9998.0));
    }

    #[test]
    fn nodata_f32_promotion() {
        // A nodata value that differs between f32 and f64 representation.
        // f32 can only represent ~7 decimal digits of precision.
        // When a nodata is specified as a precise f64 value but pixels are f32,
        // the pixel value (f32→f64 promoted) may differ from the tag value.
        let nodata_tag = 1.0000001_f64; // more precision than f32 can hold
        let pixel_f32 = nodata_tag as f32; // rounds to nearest f32
        let pixel_promoted = pixel_f32 as f64; // promoted back — differs from original

        // These should differ at f64 precision
        assert_ne!(
            nodata_tag, pixel_promoted,
            "f32 roundtrip should lose precision"
        );

        // But our comparison should still detect the match via f32 roundtrip
        let meta = meta_with_nodata(nodata_tag);
        assert!(
            meta.is_nodata_raw(pixel_promoted),
            "f32-promoted nodata should match tag value"
        );
    }

    /// GDAL_NODATA `-3.4028235e+38`, the shortest text of the lowest float32,
    /// parses to a float64 that is not that float32 but is a whole number,
    /// as every float64 from 2^53 on is. It is nodata all the same.
    #[test]
    fn nodata_lowest_float32_by_its_shortest_text() {
        let nodata: f64 = "-3.4028235e+38".parse().unwrap();
        let pixel = f64::from(f32::MIN);
        assert_eq!(pixel, -3.402_823_466_385_288_6e38);
        assert_ne!(nodata, pixel);

        let mut meta = meta_with_nodata(nodata);
        meta.sample_type = Some(SampleType::F32);
        assert!(meta.is_nodata_raw(pixel));
        assert_eq!(raw_sample_to_value(pixel, &meta), None);
        // The next float32 is data.
        let next = f64::from(f32::from_bits(f32::MIN.to_bits() - 1));
        assert!(!meta.is_nodata_raw(next));
        assert_eq!(raw_sample_to_value(-12.5, &meta), Some(-12.5));
    }

    /// A small whole nodata value still matches only itself in float32
    /// samples, and integer samples keep the exact comparison.
    #[test]
    fn nodata_whole_number_stays_exact() {
        let mut meta = meta_with_nodata(-9999.0);
        for sample_type in [SampleType::F32, SampleType::F64, SampleType::I16] {
            meta.sample_type = Some(sample_type);
            assert!(meta.is_nodata_raw(-9999.0));
            assert!(!meta.is_nodata_raw(-9998.0));
        }
        meta.sample_type = Some(SampleType::F32);
        assert!(!meta.is_nodata_raw(f64::from(-9998.999_f32)));
    }

    #[test]
    fn nodata_zero() {
        let meta = meta_with_nodata(0.0);
        assert!(meta.is_nodata_raw(0.0));
        assert!(!meta.is_nodata_raw(1.0));
        // -0.0 == 0.0 in IEEE 754, so this should also match
        assert!(meta.is_nodata_raw(-0.0));
    }

    #[test]
    fn nodata_u16_max() {
        let meta = meta_with_nodata(65535.0);
        assert!(meta.is_nodata_raw(65535.0));
        assert!(!meta.is_nodata_raw(65534.0));
    }

    #[test]
    fn tile_concurrency_parse() {
        // Unset / malformed / zero → no override (caller falls back to default).
        assert_eq!(parse_tile_concurrency(None), None);
        assert_eq!(parse_tile_concurrency(Some("")), None);
        assert_eq!(parse_tile_concurrency(Some("abc")), None);
        assert_eq!(parse_tile_concurrency(Some("0")), None);
        // Explicit value ≥ 1 is an applied override (whitespace tolerated).
        assert_eq!(parse_tile_concurrency(Some("1")), Some(1));
        assert_eq!(parse_tile_concurrency(Some(" 32 ")), Some(32));
        // The ceiling itself passes through unchanged, and anything above it is
        // clamped down. Boundaries derive from the constant so the test tracks
        // MAX_TILE_CONCURRENCY instead of silently desyncing from a literal.
        assert_eq!(
            parse_tile_concurrency(Some(&MAX_TILE_CONCURRENCY.to_string())),
            Some(MAX_TILE_CONCURRENCY)
        );
        assert_eq!(
            parse_tile_concurrency(Some(&(MAX_TILE_CONCURRENCY + 1).to_string())),
            Some(MAX_TILE_CONCURRENCY)
        );
        // …and a wildly oversized value clamps too, never reaching the builder.
        assert_eq!(
            parse_tile_concurrency(Some("100000")),
            Some(MAX_TILE_CONCURRENCY)
        );
    }

    fn tiny_meta(width: u32, height: u32, tile: u32) -> TiffMetadata {
        TiffMetadata {
            width,
            height,
            tile_width: tile,
            tile_height: tile,
            tiles_across: width.div_ceil(tile),
            tiles_down: height.div_ceil(tile),
            samples_per_pixel: 1,
            planar: false,
            geo_transform: ds_core::geo::GeoTransform {
                origin_x: 0.0,
                origin_y: 0.0,
                pixel_width: 1.0,
                pixel_height: 1.0,
                width,
                height,
                crs: ds_core::geo::Crs::Wgs84,
            },
            nodata: Some(255.0),
            scale: None,
            offset: None,
            sample_type: None,
            overviews: Vec::new(),
            epsg: None,
        }
    }

    // The local `tiff`-crate decode clips the rightmost tile column of its
    // padding, so its row stride is the clipped width, not `tile_width`.
    #[test]
    fn local_tile_data_width_clips_rightmost_column() {
        // width 6, tile 4 → 2 tile columns; rightmost covers cols 4..7 but the
        // image ends at 6, so its valid width is 2, not 4.
        let m = tiny_meta(6, 4, 4);
        assert_eq!(local_tile_data_width(&m, 0), 4); // interior column → full width
        assert_eq!(local_tile_data_width(&m, 1), 2); // edge column → clipped
    }

    // Regression for #458: copying a CLIPPED rightmost edge tile must use the
    // clipped row stride. With the old `tile_width` stride every row sheared by
    // the padding amount, which surfaced as a "venetian-blind" stripe block once
    // an overview's edge tile carried real data.
    #[test]
    fn copy_edge_tile_uses_clipped_stride_no_shear() {
        // Image 6×4, tiles 4×4. Rightmost tile (tile_col 1) is clipped to 2 wide.
        let m = tiny_meta(6, 4, 4);
        let tile_col = 1u32;
        // Clipped tile buffer: 2 (width) × 4 (height), row-major. Distinct values
        // so any shear would scramble the placement. (Mirrors what the `tiff`
        // crate's `read_chunk` returns for this edge tile.)
        let tile_data: Vec<Option<f64>> = (0..8).map(|v| Some(v as f64)).collect();
        let chunk = DecodingResult::F64((0..8).map(|v| v as f64).collect());
        let stride = local_tile_data_width(&m, tile_col);
        assert_eq!(stride, 2);

        // Read the whole rightmost column region: cols 4..6, rows 0..4.
        let (col_start, col_end, row_start, row_end) = (4u32, 6u32, 0u32, 4u32);
        let nx = (col_end - col_start) as usize;
        let mut result = vec![None; nx * (row_end - row_start) as usize];
        copy_raw_tile_to_result(
            &chunk,
            &mut result,
            tile_col,
            0,
            &m,
            col_start,
            row_start,
            col_end,
            row_end,
            nx,
            stride,
            (1, 0),
        )
        .unwrap();
        // The window IS the clipped tile, so result must equal tile_data verbatim.
        assert_eq!(result, tile_data);

        // Contrast: the OLD buggy stride (tile_width) shears — e.g. output
        // (row 1, col 4) would read tile_data[1*4 + 0] = 4 instead of the correct
        // tile_data[1*2 + 0] = 2. Prove the correct stride did NOT do that.
        // (row 1, col 0 of the window = result index `nx`.)
        let out_row1_col4 = result[nx];
        assert_eq!(out_row1_col4, Some(2.0)); // correct; the buggy stride gave 4.0
    }

    /// #210: the row copies place each sample where its index says, over
    /// every window of an image of four tiles with clipped edges, whether
    /// the chunk holds one band or three, is clipped or padded, or is cut
    /// short: a cell past its end keeps the nodata fill.
    #[test]
    fn row_copies_place_every_sample_by_its_index() {
        let (width, height, tile) = (7u32, 6u32, 4u32);
        let windows = (0..width).flat_map(|c0| (c0 + 1..=width).map(move |c1| (c0, c1)));
        let windows: Vec<_> = windows
            .flat_map(|(c0, c1)| {
                (0..height).flat_map(move |r0| (r0 + 1..=height).map(move |r1| (c0, r0, c1, r1)))
            })
            .collect();
        for (spp, band) in [(1, 0), (3, 0), (3, 2)] {
            let mut m = tiny_meta(width, height, tile);
            m.samples_per_pixel = spp as u32;
            m.scale = Some(0.5);
            for (tile_col, tile_row) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let clipped = local_tile_data_width(&m, tile_col);
                for (stride, rows) in [(clipped, 4), (clipped, 2), (tile as usize, 4)] {
                    let whole = stride * rows * spp;
                    for len in [whole, whole - spp - 1] {
                        // 255 is nodata.
                        let data: Vec<u8> = (0..len).map(|i| (255 - i) as u8).collect();
                        let chunk = DecodingResult::U8(data.clone());
                        for &(c0, r0, c1, r1) in &windows {
                            let nx = (c1 - c0) as usize;
                            let cells = nx * (r1 - r0) as usize;
                            let mut bytes = vec![255u8; cells];
                            let mut values = vec![None; cells];
                            copy_u8_tile(
                                &data, &mut bytes, tile_col, tile_row, &m, c0, r0, c1, r1, nx,
                                stride, band,
                            );
                            copy_raw_tile_to_result(
                                &chunk,
                                &mut values,
                                tile_col,
                                tile_row,
                                &m,
                                c0,
                                r0,
                                c1,
                                r1,
                                nx,
                                stride,
                                (spp, band),
                            )
                            .unwrap();
                            for cell in 0..cells {
                                let col = c0 + (cell % nx) as u32;
                                let row = r0 + (cell / nx) as u32;
                                let here = (col / tile, row / tile) == (tile_col, tile_row);
                                let pixel = (row % tile) as usize * stride + (col % tile) as usize;
                                let sample = data.get(pixel * spp + band).filter(|_| here);
                                assert_eq!(bytes[cell], *sample.unwrap_or(&255));
                                let value = sample.filter(|&&v| v != 255);
                                assert_eq!(values[cell], value.map(|&v| f64::from(v) * 0.5));
                            }
                        }
                    }
                }
            }
        }
    }

    // Pins the load-bearing ASSUMPTION behind the #458 fix: the local
    // `tiff`-crate decode path (`read_chunk`) really does return the rightmost
    // tile column CLIPPED to its valid width, NOT padded to `tile_width`. The
    // unit tests above pin the indexing math against a synthetic clipped
    // buffer; this one decodes a REAL committed fixture so a future
    // `tiff`-crate bump that changed to padding edge tiles would fail here
    // (otherwise `local_tile_data_width` would silently over-clip and
    // reintroduce the shear). Uses `testdata/radar` (3249×1750, tile 512 →
    // rightmost column clipped to 177 wide).
    #[test]
    fn local_tiff_decode_returns_clipped_rightmost_tile() {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);
        let source = DataSource::from_path(&tif_path);
        let metadata = TiffMetadata::from_source(&source).expect("parse fixture metadata");

        // The test is only meaningful if the fixture actually has a clipped edge
        // column (width not a multiple of tile_width).
        let last_col = metadata.tiles_across - 1;
        let clipped_w = local_tile_data_width(&metadata, last_col);
        assert!(
            clipped_w < metadata.tile_width as usize,
            "fixture {} has no clipped edge tile (width {} is a multiple of tile {}) — \
             pick a fixture whose width is not a tile multiple",
            tif_path.display(),
            metadata.width,
            metadata.tile_width
        );

        // Decode the TOP rightmost tile (row 0 → full tile_height, only the width
        // is clipped). The decoded buffer must have the CLIPPED row stride: a
        // padded/sheared buffer would be tile_width × tile_height instead.
        let chunk_index = safe_tile_index(0, metadata.tiles_across, last_col).unwrap();
        let mut decoder = source.open_decoder().expect("open decoder");
        let tile = decoder.read_chunk(chunk_index).expect("decode tile");
        let samples = crate::decoded_cache::sample_count(&tile);
        assert_eq!(
            samples,
            clipped_w * metadata.tile_height as usize,
            "rightmost edge tile decoded with stride {} (samples {}), expected clipped {}×{}; \
             if the tiff crate now PADS edge tiles to tile_width, the #458 fix's local \
             stride must switch back to tile_width",
            samples / metadata.tile_height as usize,
            samples,
            clipped_w,
            metadata.tile_height
        );
    }

    /// The native u8 window read (#206) must describe the SAME pixels as the
    /// boxed read: for every cell, `raw == nodata ⇒ None` else
    /// `raw * gain + offset` must equal what `read_bbox_map` produced —
    /// including the clipped rightmost edge tiles (#458). Overrides set a
    /// synthetic nodata/scale/offset so the equivalence covers the decode
    /// parameters, not just raw copying.
    #[test]
    fn native_u8_window_matches_boxed_read() {
        // The one committed u8 fixture (480×360, tile 256 → the rightmost
        // tile column is clipped to 224 px, covering the #458 stride case).
        let tif_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/radar-tm35fin/radar_tm35_20260406T0640Z.tif");
        let source = DataSource::from_path(&tif_path);
        let mut metadata = TiffMetadata::from_source(&source).expect("parse fixture metadata");
        metadata.apply_overrides(Some(255.0), Some(0.5), Some(-32.0));

        // A window crossing interior AND the clipped rightmost tile column.
        let (c0, r0, c1, r1) = (metadata.width - 300, 50, metadata.width, 300);
        let boxed = read_bbox_map(&source, &metadata, c0, r0, c1, r1, None, &tif_path, 0)
            .expect("boxed read");
        let native = read_bbox_u8(&source, &metadata, None, c0, r0, c1, r1, 0)
            .expect("native read")
            .expect("u8 fixture with integer u8 nodata must take the native path");

        assert_eq!(native.nodata, 255);
        assert_eq!(native.data.len(), boxed.len());
        for (i, (&raw, boxed_v)) in native.data.iter().zip(&super::boxed(&boxed)).enumerate() {
            let native_v = if raw == native.nodata {
                None
            } else {
                Some(raw as f64 * 0.5 - 32.0)
            };
            assert_eq!(
                native_v, *boxed_v,
                "pixel {i}: native raw {raw} disagrees with boxed value"
            );
        }
    }

    /// Whether to run the test `name` of this module here: in a process of
    /// its own, where no other test's chunks fill the process-wide
    /// decoded-chunk cache. Once other entries fill a shard's hot share, a
    /// fresh chunk waits in its small cold share, and the next insert past
    /// the shard's capacity evicts it unread, so a test that reads its own
    /// chunks back failed now and then beside the rest of the suite
    /// (#1495). In the suite's process this runs `name` in a child and
    /// returns `false`; in the child, `true`.
    fn alone_in_a_process(name: &str) -> bool {
        const CHILD: &str = "MC_TEST_DECODED_CACHE_ALONE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{name} failed in its own process");
        false
    }

    // The decoded-chunk cache (#463) must be transparent: a repeat read of the
    // same window returns identical values while serving the chunks from cache
    // (hits increase by at least the covering-tile count, and no new misses for
    // this file's chunks beyond the first pass). Uses a temp COPY of the
    // fixture so the cache key (path + mtime + size) is unique to this test —
    // global counters are shared across parallel tests, so assertions are
    // delta-based and directional (other tests can only ADD counts).
    #[test]
    fn decoded_chunk_cache_serves_repeat_reads() {
        if !alone_in_a_process("reader::tests::decoded_chunk_cache_serves_repeat_reads") {
            return;
        }
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);
        let tmp =
            std::env::temp_dir().join(format!("mc-decoded-cache-test-{}.tif", std::process::id()));
        std::fs::copy(&tif_path, &tmp).expect("copy fixture to temp");

        let source = DataSource::from_path(&tmp);
        let metadata = TiffMetadata::from_source(&source).expect("parse fixture metadata");
        let n_tiles = (metadata.tiles_across * metadata.tiles_down) as u64;

        let m0 = crate::decoded_cache::metrics().misses;
        let first = read_bbox_map(
            &source,
            &metadata,
            0,
            0,
            metadata.width,
            metadata.height,
            None,
            &tmp,
            0,
        )
        .expect("first full read");
        let ds_cache::CacheMetrics {
            hits: h1,
            misses: m1,
            ..
        } = crate::decoded_cache::metrics();
        assert!(
            m1 - m0 >= n_tiles,
            "first read should decode all {n_tiles} covering tiles (misses {m0} → {m1})"
        );

        let second = read_bbox_map(
            &source,
            &metadata,
            0,
            0,
            metadata.width,
            metadata.height,
            None,
            &tmp,
            0,
        )
        .expect("second full read");
        let h2 = crate::decoded_cache::metrics().hits;
        assert!(
            h2 - h1 >= n_tiles,
            "repeat read should be served from the decoded-chunk cache (hits {h1} → {h2})"
        );
        assert_eq!(
            boxed(&first),
            boxed(&second),
            "cached read must be value-identical"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// A remote tile's samples as f64 (no nodata mapping); `None` = all nodata.
    fn tile_samples(tile: &RemoteTile) -> Option<Vec<f64>> {
        let chunk = tile.chunk.as_deref()?;
        Some(
            (0..crate::decoded_cache::sample_count(chunk))
                .map(|i| raw_sample_at(chunk, i).unwrap().unwrap())
                .collect(),
        )
    }

    /// The fixture read back as a remote object: `(store, source, metadata,
    /// cache path)`, all tiles fetched by byte range.
    fn remote_fixture() -> (ds_storage::DataStore, DataSource, TiffMetadata, PathBuf) {
        let dir = find_test_radar_dir();
        let tif_path = find_first_tif(&dir);
        let (store, _prefix) = ds_storage::build_store(dir.to_str().unwrap()).unwrap();
        let filename = tif_path.file_name().unwrap().to_str().unwrap();
        let obj_path = ds_storage::object_store::path::Path::from(filename);
        let file_size = std::fs::metadata(&tif_path).unwrap().len();
        let (meta, tile_info) = TiffMetadata::from_header_read(&store, &obj_path, file_size)
            .unwrap()
            .unwrap();
        let source = DataSource::remote(store.clone(), obj_path, tile_info);
        (store, source, meta, PathBuf::from(filename))
    }

    /// #1614: the source windows of a view its output bounds are not
    /// charged, so however many render at once, and whatever else holds the
    /// decode budget, a view whose tiles are decoded is drawn: here with no
    /// budget at all, by as many threads as a 12-core host has render slots.
    /// What the output does not bound is reserved before anything is
    /// decoded, and one that does not fit is refused and counted.
    #[test]
    fn only_source_windows_the_output_does_not_bound_are_reserved() {
        if !alone_in_a_process(
            "reader::tests::only_source_windows_the_output_does_not_bound_are_reserved",
        ) {
            return;
        }
        use crate::map_read_tests::global;
        use ds_core::map_engine::{MapEngine, OutputCrs};
        let render = |engine: &crate::GeoTiffEngine, width, height| {
            let world = [-180.0, -90.0, 180.0, 90.0];
            let wgs84 = &OutputCrs::Wgs84;
            engine.get_raster_tile(world, width, height, None, wgs84, None, None, None)
        };
        // With an overview, and nine source pixels to one of output without.
        let overview = global("window-overview", -180.0, false, true);
        let full = global("window-full", -180.0, false, false);
        let views = [(&overview.engine, 192, 96), (&full.engine, 128, 64)];
        for (engine, width, height) in views {
            render(engine, width, height).unwrap();
        }
        BUDGET.resize(0);
        std::thread::scope(|scope| {
            for (engine, width, height) in [views; 12].concat() {
                scope.spawn(move || render(engine, width, height).unwrap());
            }
        });
        assert_eq!(BUDGET.metrics(), (0, 0, 0));

        // The whole raster, 384 × 192, in 16 × 8 pixels.
        let excess = (384 * 192 - 16 * 16 * 8) * 8;
        BUDGET.resize(excess - 1);
        assert!(matches!(
            render(&full.engine, 16, 8),
            Err(DataServerError::ResourceExhausted)
        ));
        assert_eq!(BUDGET.metrics(), (0, excess - 1, 1));
        BUDGET.resize(excess);
        BUDGET.take_peak();
        render(&full.engine, 16, 8).unwrap();
        assert_eq!(BUDGET.take_peak(), excess);
        assert_eq!(BUDGET.metrics(), (0, excess, 1), "given back");

        // Refused with no tile decoded.
        let cold = global("window-cold", -180.0, false, false);
        let misses = crate::decoded_cache::metrics().misses;
        BUDGET.resize(excess - 1);
        assert!(render(&cold.engine, 16, 8).is_err());
        assert_eq!(crate::decoded_cache::metrics().misses, misses);
        // A byte a pixel on the byte path.
        let permit = reserve_map_windows(17, 1, 1).unwrap().unwrap();
        assert_eq!(permit.bytes(), 1);
    }

    /// #468: a remote tile decoded once is not decoded — or fetched — again.
    /// The compressed cache is disabled, so only the decoded-chunk cache can
    /// serve the second read; a second engine (another tile-cache namespace)
    /// over the same object path must not share those chunks.
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_decoded_chunks_serve_repeat_reads_per_engine() {
        if !alone_in_a_process("reader::tests::remote_decoded_chunks_serve_repeat_reads_per_engine")
        {
            return;
        }
        let (store, source, meta, pseudo_path) = remote_fixture();
        // Two tile columns and rows of the full-resolution grid.
        let (col_end, row_end) = (
            (meta.tile_width * 2).min(meta.width),
            (meta.tile_height * 2).min(meta.height),
        );
        let read = |cache: &crate::cache::SourceTileCache| {
            read_bbox_map(
                &source,
                &meta,
                0,
                0,
                col_end,
                row_end,
                Some(cache),
                &pseudo_path,
                0,
            )
            .unwrap()
        };
        let engine = crate::cache::SourceTileCache::new(0);
        let before = store.bytes_read();
        let first = read(&engine);
        let fetched = store.bytes_read();
        assert!(fetched > before, "the first read fetches its tiles");

        let second = read(&engine);
        assert_eq!(
            store.bytes_read(),
            fetched,
            "decoded chunks answer the repeat"
        );
        assert_eq!(
            boxed(&first),
            boxed(&second),
            "cached read must be value-identical"
        );

        let other_engine = crate::cache::SourceTileCache::new(0);
        assert_eq!(boxed(&read(&other_engine)), boxed(&first));
        assert!(
            store.bytes_read() > fetched,
            "another engine's namespace must decode its own chunks"
        );
    }

    /// #468: remote chunks share `MC_GEOTIFF_DECODED_CHUNK_CACHE_MB`; at 0
    /// nothing is retained and every read decodes, as for local sources.
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_decoded_chunks_obey_the_shared_budget() {
        const CHILD: &str = "MC_TEST_REMOTE_DECODED_BUDGET_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "reader::tests::remote_decoded_chunks_obey_the_shared_budget",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("MC_GEOTIFF_DECODED_CHUNK_CACHE_MB", "0")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let (store, source, meta, pseudo_path) = remote_fixture();
        let cache = crate::cache::SourceTileCache::new(0);
        let mut reads = Vec::new();
        for _ in 0..2 {
            let value = read_pixel(&source, &meta, 0, 0, Some(&cache), &pseudo_path, 0).unwrap();
            reads.push((value, store.bytes_read()));
        }
        assert_eq!(reads[0].0, reads[1].0);
        assert!(reads[1].1 > reads[0].1, "a disabled budget retains nothing");
        let metrics = crate::decoded_cache::metrics();
        assert_eq!((metrics.hits, metrics.misses, metrics.bytes), (0, 2, 0));
    }

    /// #468: a cached remote chunk holds only the engine's band — a two-band
    /// Float32 OPERA tile costs one band of the decoded-cache budget.
    #[test]
    fn decode_raw_band_keeps_only_the_requested_band() {
        let raw: Vec<u8> = [1.5f32, -1.0, 2.5, -2.0, f32::NAN, -3.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let band = |b| match decode_raw_band(&raw, SampleType::F32, 2, b).unwrap() {
            DecodingResult::F32(v) => v,
            _ => unreachable!(),
        };
        let first = band(0);
        assert_eq!(&first[..2], [1.5, 2.5]);
        assert!(
            first[2].is_nan(),
            "nodata mapping waits for the window copy"
        );
        assert_eq!(band(1), [-1.0, -2.0, -3.0]);
        assert!(decode_raw_band(&raw, SampleType::F32, 2, 2).is_err());
    }

    /// A sphere-based LCC GeoTIFF (GDAL writes semi-minor = semi-major =
    /// 6371220) is projected on that sphere, not on WGS84 (#810). Made with
    /// `gdal_create -a_srs '+proj=lcc +lat_1=63.3 +lat_2=63.3 +lat_0=63.3
    /// +lon_0=15 +R=6371220' -a_ullr -100000 100000 100000 -100000` (4 × 4).
    /// Pixel (0, 0)'s centre (-75 000, 75 000) pinned against `cs2cs
    /// +proj=lcc … +R=6371220 +to +proj=longlat +R=6371220`; WGS84 would put
    /// it at 13.469138, 63.964772, ~290 m away.
    #[test]
    fn sphere_lcc_geotiff_uses_its_sphere() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lcc_sphere.tif");
        let meta = TiffMetadata::from_source(&DataSource::from_path(&path)).unwrap();
        let gt = &meta.geo_transform;
        match gt.crs {
            Crs::LambertConformalConic { radius, .. } => assert_eq!(radius, Some(6_371_220.0)),
            ref other => panic!("expected LCC, got {other:?}"),
        }
        let (lon, lat) = gt.pixel_to_world(0, 0);
        assert!((lon - 13.463229343).abs() < 1e-6, "lon {lon}");
        assert!((lat - 63.966371701).abs() < 1e-6, "lat {lat}");
    }

    /// A RasterPixelIsPoint file georeferences pixel centres: its extent
    /// starts half a pixel outside the tiepoint, or the matrix's
    /// translation. Both 8 × 8 fixtures hold the 0.25° grid whose first
    /// centre is 20.125°E, 59.875°N, so its corner is 20°E, 60°N, the origin
    /// `gdalinfo` 3.13 reports for each. The first is written by GDAL with
    /// `AREA_OR_POINT=Point`, the second has a ModelTransformationTag set by
    /// `geotifcp -g`. The same bytes stating RasterPixelIsArea place the
    /// corner on the tiepoint.
    #[test]
    fn a_pixel_is_point_file_georeferences_pixel_centres() {
        for name in ["pixel_is_point.tif", "pixel_is_point_matrix.tif"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let mut bytes = std::fs::read(path).unwrap();
            let transform = |bytes: &[u8]| {
                TiffMetadata::from_source(&DataSource::from_bytes(bytes.to_vec()))
                    .unwrap()
                    .geo_transform
            };
            let gt = transform(&bytes);
            assert_eq!((gt.origin_x, gt.origin_y), (20.0, 60.0), "{name}");
            assert_eq!((gt.pixel_width, gt.pixel_height), (0.25, 0.25), "{name}");
            assert_eq!(gt.pixel_to_world(0, 0), (20.125, 59.875), "{name}");
            assert_eq!(gt.bbox(), [20.0, 58.0, 22.0, 60.0], "{name}");

            let entry = [1025u16, 0, 1, 2].map(u16::to_le_bytes).concat();
            let at = bytes
                .windows(entry.len())
                .position(|w| w == entry)
                .expect("GTRasterTypeGeoKey");
            bytes[at + 6] = 1; // RasterPixelIsArea
            let gt = transform(&bytes);
            assert_eq!((gt.origin_x, gt.origin_y), (20.125, 59.875), "{name}");
        }
    }

    /// A COG with an internal mask renders zoomed out from its image
    /// overviews, locally and by range reads. GDAL appends the mask's
    /// overviews (NewSubfileType 5) after the image's (1), at the same
    /// sizes, so the last of each size used to be a 1-bit mask, which no
    /// read decodes. The fixture is 256 × 256 bytes of 7 at 20..36°E,
    /// 54..70°N, its west quarter masked out, written by GDAL 3.13's COG
    /// driver with `GDAL_TIFF_INTERNAL_MASK=YES`, `COMPRESS=DEFLATE`,
    /// `BLOCKSIZE=128`, `OVERVIEW_COUNT=2`.
    #[test]
    fn a_mask_ifd_is_not_an_overview() {
        use ds_core::map_engine::{MapEngine, OutputCrs};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mask-cog");
        let name = "mask_20260101T0000Z.tif";
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let config: ds_core::config::GeoTiffConfig = serde_json::from_value(serde_json::json!({
            "filename_template": "mask_%Y%m%dT%H%MZ.tif", "parameter": "p", "unit": "1"
        }))
        .unwrap();
        let store = Arc::new(ds_storage::object_store::memory::InMemory::new());
        futures::executor::block_on(ds_storage::object_store::ObjectStoreExt::put(
            &*store,
            &format!("cog/{name}").into(),
            bytes.clone().into(),
        ))
        .unwrap();
        let store = ds_storage::DataStore::new(store);
        let engines = [
            crate::GeoTiffEngine::new("mask-local", dir.to_str(), &config).unwrap(),
            crate::GeoTiffEngine::remote_for_test("mask-remote", &config, store, "cog").unwrap(),
        ];
        for engine in &engines {
            for size in [256, 128, 100, 64, 32] {
                let tile = engine
                    .get_raster_tile(
                        [20.0, 54.0, 36.0, 70.0],
                        size,
                        size,
                        None,
                        &OutputCrs::Wgs84,
                        None,
                        None,
                        None,
                    )
                    .unwrap_or_else(|e| panic!("{size} px: {e}"));
                let centre = (size * size / 2 + size / 2) as usize;
                assert_eq!(tile.values.value_at(centre), Some(7.0), "{size} px");
            }
        }

        let meta = TiffMetadata::from_source(&DataSource::from_bytes(bytes)).unwrap();
        let levels: Vec<_> = meta
            .overviews
            .iter()
            .map(|o| (o.ifd_index, o.width))
            .collect();
        assert_eq!(levels, [(2, 128), (3, 64)]);
    }

    /// `lcc_sphere.tif` with the directory entry of its `key` GeoKey, which
    /// points into GeoDoubleParams, rewritten to `count` values at `offset`.
    fn lcc_sphere_with_geokey(key: u16, count: u16, offset: u16) -> DataSource {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lcc_sphere.tif");
        let mut bytes = std::fs::read(path).unwrap();
        let entry: Vec<u8> = [key, 34736, 1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let at: Vec<usize> = (0..bytes.len() - entry.len())
            .filter(|&i| bytes[i..].starts_with(&entry))
            .collect();
        assert_eq!(at.len(), 1, "one directory entry of GeoKey {key}");
        bytes[at[0] + 4..at[0] + 6].copy_from_slice(&count.to_le_bytes());
        bytes[at[0] + 6..at[0] + 8].copy_from_slice(&offset.to_le_bytes());
        DataSource::from_bytes(bytes)
    }

    /// A GeoKey whose values reach past GeoDoubleParams is an error the scan
    /// skips the file on. A count past the end used to panic, which ended
    /// the collection's poll loop; an offset past it dropped the key, so the
    /// grid was placed with that parameter 0.
    #[test]
    fn a_geokey_past_the_double_params_rejects_the_file() {
        const LAT_1: u16 = 3078; // ProjStdParallel1GeoKey
        for (count, offset) in [(100, 0), (u16::MAX, 0), (2, u16::MAX), (1, 100)] {
            let source = lcc_sphere_with_geokey(LAT_1, count, offset);
            let error = TiffMetadata::from_source(&source)
                .expect_err("values past the array")
                .to_string();
            assert!(error.contains("GeoKey 3078"), "{count}@{offset}: {error}");
        }
        // One value inside the array still reads.
        assert!(TiffMetadata::from_source(&lcc_sphere_with_geokey(LAT_1, 1, 0)).is_ok());
    }

    /// A GeoDoubleParams tag of a single value, which the decoder returns
    /// bare, is an array of one: its key must not be taken as out of range.
    #[test]
    fn a_single_double_param_is_an_array_of_one() {
        let value = tiff::decoder::ifd::Value::Double(6_371_220.0);
        assert_eq!(extract_doubles(&value), Some(vec![6_371_220.0]));
    }

    /// A polar azimuthal equal-area GeoTIFF on the original EASE-Grid's
    /// 6 371 228 m sphere (GDAL writes semi-minor = semi-major) is projected
    /// on that sphere, as a conic's is (#810, #1192), and its extent
    /// reaches the North Pole it holds at every longitude (#1194). Made with
    /// `gdal_create -outsize 8 8 -ot Byte -burn 7 -a_nodata 255 -a_srs
    /// '+proj=laea +lat_0=90 +lon_0=0 +R=6371228' -a_ullr -1000000 1000000
    /// 1000000 -1000000`. Pixel (0, 0)'s centre (-875 000, 875 000) and a
    /// corner pinned against `cs2cs -I +proj=longlat +R=6371228 +to
    /// +proj=laea +lat_0=90 +lon_0=0 +R=6371228` (PROJ 9.8.1); WGS84 would
    /// put the pixel at 78.902 459°N, 5 km away.
    #[test]
    fn sphere_laea_geotiff_uses_its_sphere_and_reaches_its_pole() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/laea-polar/laea_polar_20261020T0000Z.tif");
        let meta = TiffMetadata::from_source(&DataSource::from_path(&path)).unwrap();
        let gt = &meta.geo_transform;
        match gt.crs {
            Crs::LambertAzimuthalEqualArea { lat0, figure, .. } => {
                assert_eq!(figure, Ellipsoid::sphere(6_371_228.0));
                assert_eq!(lat0, 90.0_f64.to_radians());
            }
            ref other => panic!("expected LAEA, got {other:?}"),
        }
        let (lon, lat) = gt.pixel_to_world(0, 0);
        assert!((lon - -135.0).abs() < 1e-9, "lon {lon}");
        assert!((lat - 78.854295635).abs() < 1e-8, "lat {lat}");
        let [w, s, e, n] = gt.bbox_with_poles();
        assert_eq!((w, e, n), (-180.0, 180.0, 90.0));
        assert!((s - 77.255872426).abs() < 1e-8, "south {s}");
        assert!(gt.bbox()[3] < 81.0, "the edges stop short of the pole");
    }

    /// A user-defined Transverse Mercator on Airy 1830, as GDAL writes it
    /// (`GeogSemiMajorAxisGeoKey` and `GeogInvFlatteningGeoKey`, the
    /// ellipsoid code user-defined), is projected on Airy, not WGS84
    /// (#1243). Made with `gdal_create -outsize 4 4 -ot Byte -burn 7
    /// -a_nodata 255 -co TILED=YES -co BLOCKXSIZE=16 -co BLOCKYSIZE=16
    /// -a_srs '+proj=tmerc +lat_0=49 +lon_0=-2 +k=0.9996012717 +x_0=400000
    /// +y_0=-100000 +ellps=airy' -a_ullr 300000 500000 500000 300000`.
    /// Pixel centres and points pinned against `cs2cs +proj=longlat
    /// +ellps=airy +to <the same PROJ string>` (`-f %.4f`, inverse `-I -f
    /// %.9f`, PROJ 9.8.1); WGS84 would put the pixels 51 m and 38 m away.
    /// The British National Grid's parameters without its datum: no EPSG
    /// code, and `crs_label` claims none.
    #[test]
    fn airy_tm_geotiff_uses_its_ellipsoid() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tm_airy.tif");
        let meta = TiffMetadata::from_source(&DataSource::from_path(&path)).unwrap();
        let gt = &meta.geo_transform;
        match gt.crs {
            Crs::TransverseMercator { figure, .. } => assert_eq!(
                figure,
                Ellipsoid::from_inverse_flattening(6_377_563.396, 299.324_964_6)
            ),
            ref other => panic!("expected TM, got {other:?}"),
        }
        assert_eq!(crate::crs_label(&gt.crs), "TM");
        assert_figure_matches_proj(
            &gt.crs,
            &[
                ((-1.0, 52.0), (468_643.108_1, 234_025.789_9)),
                ((-3.0, 53.5), (333_674.865_9, 400_859.976_5)),
            ],
        );
        for ((col, row), (lon, lat)) in [
            ((0, 0), (-3.148_859_187, 54.165_144_360)),
            ((3, 3), (-0.887_012_103, 52.816_985_713)),
        ] {
            let (x, y) = gt.pixel_to_world(col, row);
            assert!((x - lon).abs() < 1e-9 && (y - lat).abs() < 1e-9, "{x},{y}");
        }
    }

    /// A Lambert azimuthal equal-area whose GeoKeys name Bessel 1841 by its
    /// EPSG code alone (`GeogEllipsoidGeoKey` 7004, no axes) is projected
    /// on Bessel (#1243). Made from `gdal_create … -a_srs '+proj=laea
    /// +lat_0=60 +lon_0=20 +ellps=bessel' -a_ullr -100000 100000 100000
    /// -100000` (4 × 4, 16 × 16 tiles) by `listgeo`, dropping the axis keys
    /// and setting the code, and `geotifcp -g keys.txt -t -w 16 -l 16`;
    /// `gdalinfo` reads it as `+ellps=bessel`. Pinned against `cs2cs
    /// +proj=longlat +ellps=bessel +to +proj=laea +lat_0=60 +lon_0=20
    /// +ellps=bessel` (`-f %.4f`, inverse `-I -f %.9f`, PROJ 9.8.1); WGS84
    /// would put the pixels 13 m away.
    #[test]
    fn ellipsoid_code_geotiff_uses_its_ellipsoid() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/laea_bessel_code.tif");
        let meta = TiffMetadata::from_source(&DataSource::from_path(&path)).unwrap();
        let gt = &meta.geo_transform;
        match gt.crs {
            Crs::LambertAzimuthalEqualArea { figure, .. } => assert_eq!(
                figure,
                Ellipsoid::from_inverse_flattening(6_377_397.155, 299.152_812_8)
            ),
            ref other => panic!("expected LAEA, got {other:?}"),
        }
        assert_figure_matches_proj(
            &gt.crs,
            &[
                ((21.0, 60.5), (54_947.784, 56_116.349_6)),
                ((19.0, 59.0), (-57_467.074_8, -110_957.598_8)),
            ],
        );
        for ((col, row), (lon, lat)) in [
            ((0, 0), (18.628_001_097, 60.666_247_671)),
            ((3, 3), (21.317_399_692, 59.320_028_937)),
        ] {
            let (x, y) = gt.pixel_to_world(col, row);
            assert!((x - lon).abs() < 1e-9 && (y - lat).abs() < 1e-9, "{x},{y}");
        }
    }

    /// A lon/lat and the x/y PROJ projects it to.
    type ProjPin = ((f64, f64), (f64, f64));

    /// `crs.forward` of each lon/lat lies within 1 mm of PROJ's x/y.
    #[track_caller]
    fn assert_figure_matches_proj(crs: &Crs, forward: &[ProjPin]) {
        for &((lon, lat), (x, y)) in forward {
            let (fx, fy) = crs.forward(lon, lat);
            assert!(
                (fx - x).abs() < 1e-3 && (fy - y).abs() < 1e-3,
                "forward {lon},{lat} = {fx},{fy}, PROJ {x},{y}"
            );
        }
    }

    /// GeoKeys of a user-defined Transverse Mercator, `+lon_0=16 +k=0.9996
    /// +x_0=500000`, with `geodetic` as its earth-figure keys.
    fn tm_keys(geodetic: &[(u16, GeoKeyValue)]) -> std::collections::HashMap<u16, GeoKeyValue> {
        let mut keys = std::collections::HashMap::from([
            (3080, GeoKeyValue::Double(16.0)),
            (3092, GeoKeyValue::Double(0.9996)),
            (3082, GeoKeyValue::Double(500_000.0)),
        ]);
        keys.extend(geodetic.iter().cloned());
        keys
    }

    /// Each ellipsoid code the GeoTIFF names maps to PROJ's figure (#1243):
    /// a Transverse Mercator 4° from its meridian on it projects 20°E 62°N
    /// where `cs2cs -f %.4f +proj=longlat +ellps=<name> +to +proj=tmerc
    /// +lon_0=16 +k=0.9996 +x_0=500000 +ellps=<name>` does (PROJ 9.8.1),
    /// the name PROJ gives the same EPSG ellipsoid.
    #[test]
    fn ellipsoid_codes_match_proj() {
        use GeoKeyValue::{Double, Short};
        for (code, name, x, y) in [
            (7030, "WGS84", 709_413.938_3, 6_880_638.213_8),
            (7019, "GRS80", 709_413.938_3, 6_880_638.213_7),
            (7004, "bessel", 709_388.005_1, 6_879_914.500_3),
            (7022, "intl", 709_424.501_2, 6_880_803.744_3),
            (7024, "krass", 709_417.405_6, 6_880_758.287_8),
            (7001, "airy", 709_393.148_8, 6_880_108.095_0),
            (7008, "clrk66", 709_422.312_9, 6_880_436.756_4),
        ] {
            let crs = parse_projected(tm_keys(&[(2056, Short(code))]), 1, 32767).unwrap();
            let (fx, fy) = crs.forward(20.0, 62.0);
            assert!(
                (fx - x).abs() < 1e-3 && (fy - y).abs() < 1e-3,
                "EPSG ellipsoid {code} ({name}): {fx},{fy}"
            );
        }
        let figure = |geodetic: &[(u16, GeoKeyValue)]| stated_figure(&tm_keys(geodetic)).unwrap();
        assert_eq!(figure(&[(2056, Short(7030))]), Some(Ellipsoid::WGS84));
        assert_eq!(figure(&[(2056, Short(7019))]), Some(Ellipsoid::GRS80));
        assert_eq!(
            figure(&[(2056, Short(7057))]),
            Some(Ellipsoid::sphere(6_371_228.0))
        );
        // The axes, as GDAL writes them, and as libgeotiff reads them: over
        // the code beside them.
        let grs80 = [
            (2056, Short(7004)),
            (2057, Double(WGS84_A)),
            (2059, Double(298.257_222_101)),
        ];
        assert_eq!(figure(&grs80), Some(Ellipsoid::GRS80));
        assert_eq!(
            figure(&[(2057, Double(6_371_220.0)), (2058, Double(6_371_220.0))]),
            Some(Ellipsoid::sphere(6_371_220.0))
        );
        assert_eq!(
            figure(&[(2057, Double(6_371_220.0)), (2059, Double(0.0))]),
            Some(Ellipsoid::sphere(6_371_220.0))
        );
        assert_eq!(
            figure(&[(2057, Double(6_378_206.4)), (2058, Double(6_356_583.8))]),
            Some(Ellipsoid::from_axes(6_378_206.4, 6_356_583.8))
        );
        // No figure stated: none, projected on WGS84 as before. A semi-major
        // axis alone gives no shape.
        assert_eq!(figure(&[]), None);
        assert_eq!(figure(&[(2056, Short(32767))]), None);
        assert_eq!(figure(&[(2057, Double(6_378_388.0))]), None);
        // TM35FIN's parameters on GRS 1980 by its axes claim EPSG:3067; the
        // same on Bessel do not.
        let tm35fin = |geodetic: &[(u16, GeoKeyValue)]| {
            let mut keys = tm_keys(geodetic);
            keys.insert(3080, Double(27.0));
            crate::crs_label(&parse_projected(keys, 1, 32767).unwrap())
        };
        assert_eq!(tm35fin(&grs80[1..]), "EPSG:3067");
        assert_eq!(tm35fin(&[(2056, Short(7004))]), "TM");
    }

    /// A figure the reader cannot compute on is an error, never a WGS84
    /// guess (#1243): an ellipsoid code it does not know (Clarke 1858 is in
    /// feet), axes that are not a sphere or an oblate ellipsoid, and a
    /// Lambert Conformal Conic on an ellipsoid other than WGS 84 or GRS
    /// 1980, which `Crs::LambertConformalConic` cannot carry. The conic
    /// keeps its sphere and WGS84.
    #[test]
    fn a_figure_it_cannot_compute_on_is_an_error() {
        use GeoKeyValue::{Double, Short};
        for geodetic in [
            vec![(2056, Short(7007))],
            vec![(2056, Short(1))],
            vec![(2057, Double(WGS84_A)), (2058, Double(6_400_000.0))],
            vec![(2057, Double(6_378_388.0)), (2059, Double(0.5))],
            vec![(2057, Double(-6_378_388.0)), (2059, Double(297.0))],
        ] {
            let err = parse_projected(tm_keys(&geodetic), 1, 32767).unwrap_err();
            assert!(
                err.to_string().contains("not a supported earth figure"),
                "{geodetic:?}: {err}"
            );
        }
        let lcc = |geodetic: &[(u16, GeoKeyValue)]| {
            let mut keys = tm_keys(geodetic);
            keys.insert(3078, Double(63.3));
            keys.insert(3079, Double(63.3));
            parse_projected(keys, 8, 32767)
        };
        assert!(lcc(&[(2056, Short(7004))])
            .unwrap_err()
            .to_string()
            .contains("Lambert Conformal Conic on the ellipsoid"));
        for (geodetic, expected) in [
            (vec![(2056, Short(7019))], None),
            (vec![], None),
            (vec![(2056, Short(7048))], Some(6_371_007.0)),
        ] {
            match lcc(&geodetic).unwrap() {
                Crs::LambertConformalConic { radius, .. } => assert_eq!(radius, expected),
                other => panic!("expected LCC, got {other:?}"),
            }
        }
    }
}
