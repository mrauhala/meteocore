use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use chrono::{DateTime, NaiveDateTime, Utc};
use ds_core::geo::{grid_extent, wrap_lon, Crs, Ellipsoid, GeoTransform};
use ds_core::native_grid::NativeGrid;
use ds_core::resample::SourceGrid;
use memmap2::Mmap;
use thiserror::Error;

/// Missing value sentinel in querydata files.
pub const MISSING_VALUE: f32 = 32700.0;

/// Magic bytes at the start of a querydata file: `@$°£Q`
const MAGIC: &[u8] = &[0x40, 0x24, 0xb0, 0xa3, 0x51];
/// Second magic marker: `@$°£`
const MAGIC2: &[u8] = &[0x40, 0x24, 0xb0, 0xa3];
/// Endian marker for little-endian: "INFO" as bytes
const ENDIAN_LE: &[u8] = b"INFO";

#[derive(Error, Debug)]
pub enum QueryDataError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The compressed stream of a run cannot be read (#39).
    #[error("Cannot unpack: {0}")]
    Unpack(std::io::Error),
    /// The temporary file a compressed run is unpacked into cannot be written.
    #[error("Cannot write the unpacked file to the temporary directory: {0}")]
    UnpackTo(std::io::Error),
    #[error("Unpacked, the file is larger than {most} bytes")]
    UnpackedTooLarge { most: u64 },
    #[error("Not a querydata file (bad magic)")]
    BadMagic,
    #[error("Big-endian querydata files are not supported")]
    BigEndian,
    #[error("Unsupported querydata version: {0}")]
    UnsupportedVersion(String),
    #[error("Parse error at offset {offset}: {message}")]
    Parse { offset: usize, message: String },
    /// The file lacks the level the collection serves (#41).
    #[error("no level {level}; the file has levels {}", list(available))]
    NoLevel { level: f64, available: Vec<f32> },
    #[error("Unsupported area type: classId={0}")]
    UnsupportedArea(u32),
    #[error("Data size mismatch: expected {expected} bytes, got {actual}")]
    DataSizeMismatch { expected: usize, actual: usize },
    #[error(
        "{} is {now} bytes, shorter than the {mapped} it was loaded with",
        path.display()
    )]
    Shortened {
        path: PathBuf,
        mapped: u64,
        now: u64,
    },
    /// A header count, or a time bag's step count, larger than the rest of
    /// the file can hold or than [`MAX_LIST_ENTRIES`] / [`MAX_TIME_STEPS`]:
    /// refused before anything is allocated or read for it.
    #[error("Header declares {count} {what} at offset {offset}, more than the {most} it can hold")]
    HeaderCount {
        what: &'static str,
        count: u64,
        most: u64,
        offset: usize,
    },
}

impl QueryDataError {
    /// Whether the same bytes would fail again: what the file holds is at
    /// fault, not reading it or writing its unpacked copy.
    pub(crate) fn is_in_the_file(&self) -> bool {
        match self {
            Self::Io(_) | Self::UnpackTo(_) | Self::Shortened { .. } => false,
            Self::Unpack(e) => matches!(
                e.kind(),
                ErrorKind::InvalidInput | ErrorKind::InvalidData | ErrorKind::UnexpectedEof
            ),
            _ => true,
        }
    }
}

/// The most bytes a compressed run may unpack to: a bound on what one file can
/// take of the temporary directory, four times a 1 GB model run.
const MAX_UNPACKED_BYTES: u64 = 4 << 30;

/// How a run's file is compressed. In order of preference when both are
/// there: gzip unpacks several times faster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Packing {
    Gzip,
    Bzip2,
}

impl Packing {
    /// The compression `path` names (`.gz` or `.bz2`, any case), if any.
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let ext = path.extension()?;
        if ext.eq_ignore_ascii_case("gz") {
            Some(Self::Gzip)
        } else if ext.eq_ignore_ascii_case("bz2") {
            Some(Self::Bzip2)
        } else {
            None
        }
    }
}

/// Unpack a compressed querydata file into a temporary file that has
/// no name, so its space is freed when the run is dropped, however the
/// process ends. Refused at once when the first bytes are not querydata's,
/// and past `most` bytes, before more is written.
fn unpack(packed: File, packing: Packing, most: u64) -> Result<File, QueryDataError> {
    let packed = std::io::BufReader::new(packed);
    // Both read every member or stream of the file, one after another.
    let mut input: Box<dyn Read> = match packing {
        Packing::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(packed)),
        Packing::Bzip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(packed)),
    };
    let mut out = tempfile::tempfile().map_err(QueryDataError::UnpackTo)?;
    let mut magic = Vec::with_capacity(MAGIC.len());
    input
        .by_ref()
        .take(MAGIC.len() as u64)
        .read_to_end(&mut magic)
        .map_err(QueryDataError::Unpack)?;
    if magic != MAGIC {
        return Err(QueryDataError::BadMagic);
    }
    out.write_all(&magic).map_err(QueryDataError::UnpackTo)?;
    let mut written = magic.len() as u64;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => return Ok(out),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(QueryDataError::Unpack(e)),
        };
        written += n as u64;
        if written > most {
            return Err(QueryDataError::UnpackedTooLarge { most });
        }
        out.write_all(&buffer[..n])
            .map_err(QueryDataError::UnpackTo)?;
    }
}

/// What a run's file was when it was mapped, read from the open handle:
/// its length, mtime and inode. The poll reuses a run only while its path
/// still names this version ([`QueryData::is_version`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileVersion {
    len: u64,
    modified: Option<SystemTime>,
    inode: Option<u64>,
}

impl FileVersion {
    pub(crate) fn of(meta: &Metadata) -> Self {
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            Some(meta.ino())
        };
        #[cfg(not(unix))]
        let inode = None;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            inode,
        }
    }
}

/// The file a run is mapped from, kept open for [`QueryData::check_length`].
struct MappedFile {
    path: PathBuf,
    /// The mapped file: the one at `path`, or its unpacked copy.
    file: File,
    /// The version of the file at `path`, compressed or not.
    version: FileVersion,
}

/// The most entries one header list may declare: header text and
/// post-processing lines, parameters, the sub-parameters or secondary
/// producers of one parameter, levels. The fixtures hold at most 3
/// parameters, 1 level and no header lines; a model-level file holds at
/// most ECMWF's 137 levels.
pub(crate) const MAX_LIST_ENTRIES: u64 = 65_536;

/// The most valid times a time list or time bag may declare: about 120
/// years of hourly steps. The fixtures hold 4.
pub(crate) const MAX_TIME_STEPS: u64 = 1_048_576;

/// A parsed parameter descriptor.
#[derive(Debug, Clone)]
pub struct ParamInfo {
    /// Parameter ID (FMI param number).
    pub id: u32,
    /// Parameter name.
    pub name: String,
    /// Minimum valid value (32700 = not set).
    pub min_value: f32,
    /// Maximum valid value (32700 = not set).
    pub max_value: f32,
    /// Producer name.
    pub producer: String,
}

/// Grid area definition.
#[derive(Debug, Clone)]
pub struct GridArea {
    /// First stored corner (lon, lat) in degrees — not necessarily the
    /// bottom-left one (see [`GridInfo::new`]).
    pub bottom_left: (f64, f64),
    /// Second stored corner (lon, lat) in degrees.
    pub top_right: (f64, f64),
    /// CRS for coordinate transforms.
    pub crs: Crs,
}

/// Grid dimensions and layout.
#[derive(Debug, Clone)]
pub struct GridInfo {
    /// Number of grid columns (x direction).
    pub nx: u32,
    /// Number of grid rows (y direction).
    pub ny: u32,
    /// Grid area (corner coordinates + CRS).
    pub area: GridArea,
    /// Pixel ↔ world mapping, derived once from `area` by [`Self::new`].
    transform: GeoTransform,
    /// [`Self::bbox`], sampled once by [`Self::new`].
    bbox: [f64; 4],
    /// [`Self::lonlat_extent`], computed once by [`Self::new`].
    lonlat_extent: [f64; 4],
    /// [`Self::source`], built once by [`Self::new`].
    source: SourceGrid,
    /// [`Self::native_grid`], built once by [`Self::new`].
    native: Option<NativeGrid>,
}

impl GridInfo {
    /// Derives the pixel ↔ world transform once, so per-pixel sampling never
    /// re-projects the corners, and the WGS84 extents with it, so the
    /// per-request metadata never re-projects the edges (Critical Rule 10).
    ///
    /// QueryData's corners are the *centres* of the first and last grid
    /// points (newbase maps grid index `0..n-1` onto the area), so the
    /// spacing is `span / (n - 1)` and the affine origin sits half a cell
    /// outside the corner. The span is measured in the CRS's own units: the
    /// geographic corners of a projected area (LCC, stereographic) are
    /// forward-projected first. Lat/lon and rotated lat/lon corners are
    /// already in their CRS's coordinates and are used as stored.
    ///
    /// Which corner is grid index 0 differs between the two. A lat/lon area
    /// starts at its first stored corner even when that is the north edge
    /// (the ECMWF Kenya fixture: its cold cells fall on Mt Elgon, Mt Kenya
    /// and Kilimanjaro only that way round). A projected area starts at the
    /// south-west corner of its projected rectangle, whichever two corners
    /// it stores: the MEPS fixture stores the north-west and south-east
    /// ones (its world rect confirms it), yet its data runs south to north —
    /// only that way does the Norwegian Sea and Bothnian coast line up with
    /// its land/sea temperature contrast. So the projected rectangle is
    /// normalised.
    ///
    /// Longitude always runs east from the first corner. A lat/lon area
    /// across the antimeridian is one with its east corner past 180°
    /// (`170 …`, `190 …`), as newbase reads it; a corner wrapped into
    /// ±180° (`-170`) lies west of the first one as stored and is moved a
    /// turn east, or the cells would have a negative width (#882).
    ///
    /// QueryData grids have bottom-left origin (row 0 = south edge), but
    /// GeoTransform expects top-left origin (row 0 = north edge), so
    /// `origin_y` is on the top-right corner's side.
    pub fn new(nx: u32, ny: u32, area: GridArea) -> Self {
        let (bl, tr) = (area.bottom_left, area.top_right);
        let (x0, y0, x1, y1) = match area.crs {
            Crs::Wgs84 if tr.0 < bl.0 => (bl.0, bl.1, tr.0 + 360.0, tr.1),
            Crs::Wgs84 | Crs::RotatedLatLon { .. } => (bl.0, bl.1, tr.0, tr.1),
            _ => {
                let near = |lon| near_central_meridian(&area.crs, lon);
                let (xa, ya) = area.crs.forward(near(bl.0), bl.1);
                let (xb, yb) = area.crs.forward(near(tr.0), tr.1);
                (xa.min(xb), ya.min(yb), xa.max(xb), ya.max(yb))
            }
        };
        let pixel_width = (x1 - x0) / nx.saturating_sub(1).max(1) as f64;
        let pixel_height = (y1 - y0) / ny.saturating_sub(1).max(1) as f64;
        let transform = GeoTransform {
            origin_x: x0 - pixel_width / 2.0,
            origin_y: y1 + pixel_height / 2.0,
            pixel_width,
            pixel_height,
            width: nx,
            height: ny,
            crs: area.crs.clone(),
        };
        let bbox = transform.bbox_with_poles();
        let source = SourceGrid::new(transform.clone());
        let lonlat_extent = match area.crs {
            Crs::Wgs84 => {
                let (south, north) = (y0.min(y1), y0.max(y1));
                if source.global_period().is_some() {
                    [-180.0, south, 180.0, north]
                } else {
                    grid_extent(&area.crs, [x0, south, x1, north])
                }
            }
            _ => bbox,
        };
        // QueryData states no EPSG code: the CRS is its area's parameters.
        let native = NativeGrid::from_geo_transform(&transform, None);
        Self {
            nx,
            ny,
            area,
            transform,
            bbox,
            lonlat_extent,
            source,
            native,
        }
    }

    /// The GeoTransform for pixel ↔ world coordinate mapping (see
    /// [`Self::new`]).
    ///
    /// Use `grid_lonlat()` on QueryData for direct grid-index-to-lonlat
    /// mapping that accounts for the bottom-left origin convention.
    pub fn geo_transform(&self) -> &GeoTransform {
        &self.transform
    }

    /// The grid's WGS84 extent `[west, south, east, north]`, computed once
    /// by [`Self::new`].
    ///
    /// A lat/lon grid's is its corner points in the CRS84 domain
    /// ([`grid_extent`]): `bottom_left` / `top_right` are the corners as
    /// stored, and a north-to-south (or cropped) grid stores the north one
    /// first. Across the antimeridian it is `west > east` (#882), and a
    /// global grid's is every longitude, the cell between its last column
    /// and its first included. Any other grid's is its
    /// projected rectangle's edges, which reach past the corners' lon/lat
    /// box (an LCC rectangle's northern edge is wider than its corners):
    /// [`Self::bbox`], `west > east` across the antimeridian and reaching a
    /// pole the grid holds at every longitude.
    pub fn lonlat_extent(&self) -> [f64; 4] {
        self.lonlat_extent
    }

    /// The WGS84 extent `[west, south, east, north]` of the grid's cell
    /// edges: [`GeoTransform::bbox_with_poles`] of [`Self::geo_transform`],
    /// sampled once by [`Self::new`] (#1194). In the CRS84 domain: `west >
    /// east` across the antimeridian, and a pole the grid holds reached at
    /// every longitude, which the edges alone stop short of. A lat/lon
    /// grid's reaches half a cell past its corner points; any other grid's
    /// equals [`Self::lonlat_extent`].
    pub fn bbox(&self) -> [f64; 4] {
        self.bbox
    }

    /// The shared sampler's view of the grid
    /// (`ds_core::resample::SourceGrid`), built once by [`Self::new`]: a
    /// projected grid's WGS84 envelope is inverse-projected there, never
    /// per request. Map renders take their output→source map from it
    /// (`SourceGrid::output_map_quiet`), and the engine samples its memory
    /// map at the positions it gives (#1190).
    pub fn source(&self) -> &SourceGrid {
        &self.source
    }

    /// The grid in its own CRS (#1237), built once by [`Self::new`]: the
    /// cells of [`Self::geo_transform`], whose edges lie half a cell
    /// outside the corner points.
    pub fn native_grid(&self) -> Option<&NativeGrid> {
        self.native.as_ref()
    }
}

/// A stored corner longitude as a Lambert area's forward transform takes it:
/// within half a turn of the central meridian, since the cone's angle
/// `n·Δλ` does not repeat every turn. A corner across the antimeridian from
/// the meridian (175°W of 180°E) otherwise lands across the cone. Any other
/// projection's forward repeats, and takes the longitude as stored.
fn near_central_meridian(crs: &Crs, lon: f64) -> f64 {
    match *crs {
        Crs::LambertConformalConic { lon0, .. } if (lon - lon0.to_degrees()).abs() > 180.0 => {
            lon0.to_degrees() + wrap_lon(lon - lon0.to_degrees())
        }
        _ => lon,
    }
}

/// `values`, comma-separated.
fn list(values: &[f32]) -> String {
    let values: Vec<String> = values.iter().map(f32::to_string).collect();
    values.join(", ")
}

/// Parsed querydata file providing access to metadata and float data.
pub struct QueryData {
    /// Parameters in this file.
    pub params: Vec<ParamInfo>,
    /// Grid definition.
    pub grid: GridInfo,
    /// Vertical levels (level values).
    pub levels: Vec<f32>,
    /// The index in `levels` of the one level served, which every query and
    /// map passes to [`Self::value`]: the first unless [`Self::at_level`]
    /// selected another.
    pub level: usize,
    /// Time steps (UTC).
    pub times: Vec<DateTime<Utc>>,
    /// Origin (analysis) time (UTC).
    pub origin_time: DateTime<Utc>,
    /// Memory-mapped file data.
    mmap: Mmap,
    /// The file the mapping was made from; `None` for bytes mapped without
    /// a file (tests).
    source: Option<MappedFile>,
    /// Whether a request has met this run's file shortened
    /// ([`Self::first_shortened`]).
    shortened: AtomicBool,
    /// Offset in bytes to the start of binary float data.
    data_offset: usize,
    /// Whether float bytes need endian swapping (always false for now).
    swap_endian: bool,
}

impl QueryData {
    /// Open and parse a querydata file from disk. A compressed one is unpacked
    /// first (#39), into a file only this process can reach, so nothing
    /// shortens it under its mapping; its version stays the compressed
    /// file's, which is what a publisher changes.
    pub fn open(path: &Path) -> Result<Self, QueryDataError> {
        let file = File::open(path)?;
        let version = FileVersion::of(&file.metadata()?);
        let file = match Packing::of(path) {
            Some(packing) => unpack(file, packing, MAX_UNPACKED_BYTES)?,
            None => file,
        };
        // SAFETY: the mapping is read-only and this process never writes
        // the file. Another process may: a file it shortens in place makes
        // every read of a mapped page past the new end raise SIGBUS, which
        // the bounds checks in `value` cannot catch, as they compare with
        // the mapping's length. Files are to be replaced by rename, which
        // leaves a mapping whole. Each request reading values first checks
        // the file is still as long as its mapping (`check_length`), and
        // the poll reloads a run whose file changed (`is_version`).
        let mmap = unsafe { Mmap::map(&file)? };
        let mut data = Self::from_mmap(mmap)?;
        data.source = Some(MappedFile {
            path: path.to_path_buf(),
            file,
            version,
        });
        Ok(data)
    }

    /// This run serving the level whose value is `level`, the first of that
    /// value, or its first level for `None`; `NoLevel` when it has none.
    /// The file stores levels as `f32`, so `level` is compared as one.
    pub fn at_level(mut self, level: Option<f64>) -> Result<Self, QueryDataError> {
        if let Some(level) = level {
            self.level = self
                .levels
                .iter()
                .position(|&l| l == level as f32)
                .ok_or_else(|| QueryDataError::NoLevel {
                    level,
                    available: self.levels.clone(),
                })?;
        }
        Ok(self)
    }

    /// `Shortened` when the run's file, read through the handle it was
    /// mapped from, is now shorter than its mapping. Every read of values
    /// checks this first ([`Self::value`] reads the mapping), so no
    /// request starts reading a file cut in place since it was loaded. It
    /// narrows the window without closing it: a file cut while a request
    /// is reading it still faults that read. One `fstat` per request.
    pub fn check_length(&self) -> Result<(), QueryDataError> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let now = source.file.metadata()?.len();
        let mapped = self.mmap.len() as u64;
        if now < mapped {
            return Err(QueryDataError::Shortened {
                path: source.path.clone(),
                mapped,
                now,
            });
        }
        Ok(())
    }

    /// This run with its length read from `file` instead of the file it was
    /// mapped from: a test's stand-in for a file cut in place, which no
    /// test does to a mapped file.
    #[cfg(test)]
    pub(crate) fn reading_length_from(mut self, file: File) -> Self {
        if let Some(source) = &mut self.source {
            source.file = file;
        }
        self
    }

    /// `true` the first time a request meets this run's file shortened, so
    /// the engine warns once per run, not once per request.
    pub fn first_shortened(&self) -> bool {
        !self.shortened.swap(true, Ordering::Relaxed)
    }

    /// Whether `meta`, the metadata its path has now, describes the file
    /// this run was mapped from: the same length, mtime and inode. A file
    /// rewritten in place or replaced under its name is not, and neither is
    /// a run mapped without a file.
    pub fn is_version(&self, meta: &Metadata) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.version == FileVersion::of(meta))
    }

    /// Parse a querydata file from a memory-mapped buffer.
    fn from_mmap(mmap: Mmap) -> Result<Self, QueryDataError> {
        let data = &mmap[..];
        if data.len() < 14 {
            return Err(QueryDataError::BadMagic);
        }

        // Validate magic
        if &data[0..5] != MAGIC {
            return Err(QueryDataError::BadMagic);
        }
        // Check endianness
        if &data[5..9] != ENDIAN_LE {
            return Err(QueryDataError::BigEndian);
        }
        if &data[9..13] != MAGIC2 {
            return Err(QueryDataError::BadMagic);
        }

        let mut reader = TextReader::new(data, 14);

        // "VER <version>"
        let ver_line = reader.read_line()?;
        if !ver_line.starts_with("VER ") {
            return Err(QueryDataError::UnsupportedVersion(ver_line));
        }
        let version: f64 = ver_line[4..]
            .trim()
            .parse()
            .map_err(|_| QueryDataError::UnsupportedVersion(ver_line.clone()))?;
        if version < 6.0 {
            return Err(QueryDataError::UnsupportedVersion(ver_line));
        }

        // "<classId> NFmiQueryInfo"
        let _class_line = reader.read_line()?;
        // "0 0 0 0 " (reserved)
        let _reserved = reader.read_line()?;

        // NFmiStringList: itsHeaderText
        read_string_list(&mut reader)?;
        // NFmiStringList: itsPostProc
        read_string_list(&mut reader)?;

        // NFmiParamDescriptor
        let params = read_param_descriptor(&mut reader)?;

        // NFmiHPlaceDescriptor
        let grid = read_hplace_descriptor(&mut reader)?;

        // NFmiVPlaceDescriptor
        let levels = read_vplace_descriptor(&mut reader)?;

        // NFmiTimeDescriptor (also parses through raw data header)
        let (times, origin_time, is_binary, pool_size) = read_time_descriptor(&mut reader)?;

        if !is_binary {
            return Err(QueryDataError::Parse {
                offset: reader.pos,
                message: "Text-mode data not supported (expected binary flag=1)".into(),
            });
        }

        let data_offset = reader.pos;

        // Validate data size, in checked arithmetic: every factor comes
        // from the header.
        let expected = [
            grid.nx as usize,
            grid.ny as usize,
            levels.len(),
            times.len(),
            4,
        ]
        .into_iter()
        .try_fold(params.len(), usize::checked_mul)
        .ok_or_else(|| QueryDataError::Parse {
            offset: data_offset,
            message: "Declared data size overflows".into(),
        })?;
        if pool_size != expected {
            return Err(QueryDataError::DataSizeMismatch {
                expected,
                actual: pool_size,
            });
        }

        // Verify we have enough bytes
        let end = data_offset.saturating_add(pool_size);
        if end > mmap.len() {
            return Err(QueryDataError::DataSizeMismatch {
                expected: end,
                actual: mmap.len(),
            });
        }

        Ok(QueryData {
            params,
            grid,
            levels,
            level: 0,
            times,
            origin_time,
            mmap,
            source: None,
            shortened: AtomicBool::new(false),
            data_offset,
            swap_endian: false,
        })
    }

    /// Total number of grid points (nx * ny).
    pub fn grid_size(&self) -> usize {
        self.grid.nx as usize * self.grid.ny as usize
    }

    /// Get a single float value by index.
    ///
    /// Data layout: `param -> location -> level -> time`
    /// Index = param * (locations * levels * times) + location * (levels * times) + level * times + time
    ///
    /// Returns `None` if the value equals the missing sentinel (32700.0).
    pub fn value(
        &self,
        param_idx: usize,
        grid_idx: usize,
        level_idx: usize,
        time_idx: usize,
    ) -> Option<f64> {
        let locations = self.grid_size();
        let levels = self.levels.len();
        let times = self.times.len();

        let idx = param_idx * (locations * levels * times)
            + grid_idx * (levels * times)
            + level_idx * times
            + time_idx;

        let byte_offset = self.data_offset + idx * 4;
        if byte_offset + 4 > self.mmap.len() {
            return None;
        }

        let bytes = &self.mmap[byte_offset..byte_offset + 4];
        let val = if self.swap_endian {
            f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        };

        if (val - MISSING_VALUE).abs() < 0.5 {
            None
        } else {
            Some(val as f64)
        }
    }

    /// Get the grid (col, row) for a given linear grid index.
    /// Grid is row-major: index = row * nx + col.
    pub fn grid_col_row(&self, grid_idx: usize) -> (u32, u32) {
        let col = (grid_idx % self.grid.nx as usize) as u32;
        let row = (grid_idx / self.grid.nx as usize) as u32;
        (col, row)
    }

    /// Get the (lon, lat) for a grid index.
    ///
    /// QueryData grid indices are row-major with row 0 at the bottom (south).
    /// This method flips the row to match GeoTransform's top-left convention.
    pub fn grid_lonlat(&self, grid_idx: usize) -> (f64, f64) {
        let (col, row) = self.grid_col_row(grid_idx);
        // Flip row: querydata row 0 = south, GeoTransform row 0 = north
        let flipped_row = self.grid.ny - 1 - row;
        self.grid.geo_transform().pixel_to_world(col, flipped_row)
    }

    /// Get all values for a specific parameter and time step across the full grid.
    /// Returns a Vec of Option<f64> with length nx * ny.
    pub fn grid_values(
        &self,
        param_idx: usize,
        level_idx: usize,
        time_idx: usize,
    ) -> Vec<Option<f64>> {
        let locations = self.grid_size();
        (0..locations)
            .map(|loc| self.value(param_idx, loc, level_idx, time_idx))
            .collect()
    }

    /// Find a parameter index by ID.
    pub fn param_index(&self, param_id: u32) -> Option<usize> {
        self.params.iter().position(|p| p.id == param_id)
    }

    /// Find a parameter index by name (case-insensitive).
    ///
    /// Matches against (in order of priority):
    /// 1. Full name: `"2 Metre Temperature (2t)"`
    /// 2. Short name in parentheses: `"2t"`
    /// 3. Numeric parameter ID: `"4"`
    pub fn param_index_by_name(&self, name: &str) -> Option<usize> {
        let lower = name.to_lowercase();

        // Try exact full name match
        if let Some(idx) = self
            .params
            .iter()
            .position(|p| p.name.to_lowercase() == lower)
        {
            return Some(idx);
        }

        // Try short name: match content inside parentheses at the end, e.g., "(2t)"
        if let Some(idx) = self.params.iter().position(|p| {
            p.name
                .rfind('(')
                .and_then(|start| p.name[start + 1..].strip_suffix(')'))
                .is_some_and(|short| short.to_lowercase() == lower)
        }) {
            return Some(idx);
        }

        // Try numeric ID
        if let Ok(id) = name.parse::<u32>() {
            return self.param_index(id);
        }

        None
    }
}

// ============================================================================
// Text-based header parser
// ============================================================================

/// Reader for the text-based header portion of a querydata file.
struct TextReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> TextReader<'a> {
    fn new(data: &'a [u8], start: usize) -> Self {
        Self { data, pos: start }
    }

    /// Bytes of the file after the read position.
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    /// `count` entries of `what`, each taking at least `min_bytes` of the
    /// file after the read position, and at most `cap` of them: the count,
    /// else an error, before anything is allocated or read for them.
    fn check_count(
        &self,
        what: &'static str,
        count: u64,
        min_bytes: usize,
        cap: u64,
    ) -> Result<usize, QueryDataError> {
        let fit = (self.remaining() / min_bytes.max(1)) as u64;
        let most = cap.min(fit);
        if count > most {
            return Err(QueryDataError::HeaderCount {
                what,
                count,
                most,
                offset: self.pos,
            });
        }
        // At most the remaining bytes, so it converts.
        Ok(count as usize)
    }

    /// A count on a line of its own, checked by [`Self::check_count`].
    fn read_count(
        &mut self,
        what: &'static str,
        min_bytes: usize,
        cap: u64,
    ) -> Result<usize, QueryDataError> {
        let line = self.read_line()?;
        let count: u64 = line.trim().parse().map_err(|_| QueryDataError::Parse {
            offset: self.pos,
            message: format!("Invalid {what} count: '{line}'"),
        })?;
        self.check_count(what, count, min_bytes, cap)
    }

    /// Read the next line (up to \n). Returns the line content without the newline.
    fn read_line(&mut self) -> Result<String, QueryDataError> {
        let start = self.pos;
        let remaining = &self.data[self.pos..];
        let nl_pos = remaining
            .iter()
            .position(|&b| b == b'\n')
            .ok_or(QueryDataError::Parse {
                offset: start,
                message: "Unexpected end of header (no newline found)".into(),
            })?;
        let line_bytes = &remaining[..nl_pos];
        self.pos += nl_pos + 1;
        Ok(header_text(line_bytes))
    }

    /// Read an NFmiString: `<length> <raw_bytes>` where length is followed by
    /// a space and then exactly `length` bytes (which may include newlines).
    fn read_nfmi_string(&mut self) -> Result<String, QueryDataError> {
        let start = self.pos;
        // Read until we find a space — that gives us the length
        let remaining = &self.data[self.pos..];
        let space_pos = remaining
            .iter()
            .position(|&b| b == b' ')
            .ok_or(QueryDataError::Parse {
                offset: start,
                message: "Expected space after string length".into(),
            })?;
        let len_str =
            std::str::from_utf8(&remaining[..space_pos]).map_err(|_| QueryDataError::Parse {
                offset: start,
                message: "Invalid string length".into(),
            })?;
        let len: usize = len_str.parse().map_err(|_| QueryDataError::Parse {
            offset: start,
            message: format!("Invalid string length: '{len_str}'"),
        })?;
        self.pos += space_pos + 1; // skip past the space

        if len > self.remaining() {
            return Err(QueryDataError::Parse {
                offset: self.pos,
                message: format!("String length {len} exceeds remaining data"),
            });
        }

        let bytes = &self.data[self.pos..self.pos + len];
        self.pos += len;

        // The string content followed by \n
        Ok(header_text(bytes))
    }
}

/// A header string, as newbase writes it: 8-bit text, ISO-8859-1 in FMI's
/// files (`Lämpötila` is `4c e4 6d 70 f6 74 69 6c 61`). Valid UTF-8 reads
/// as UTF-8, anything else as ISO-8859-1, each byte the code point of its
/// value, so no string fails the load (#1251). Names are labels: a
/// parameter is its number.
fn header_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().copied().map(char::from).collect(),
    }
}

/// Bytes of the file every entry of a header list takes at least, as the
/// parser reads it, which [`TextReader::check_count`] divides the rest of
/// the file by:
///
/// - a string list item, a line: its newline;
/// - a parameter or sub-parameter (`NFmiDataIdent`): an identifier line
///   (`0\n`), a name and a producer name (`0 ` each), and the values,
///   producer identifier, type flags and secondary producer count lines;
/// - a secondary producer: an identifier line and a name;
/// - a level: its type line, a name and its value line;
/// - a valid time of a time list: `Y M D h m s\n`, six numbers;
/// - a valid time of a time bag: its activity flag, `1 `, which newbase
///   writes for every valid time after the origin time bag.
const STRING_BYTES: usize = 1;
const PARAM_BYTES: usize = 10;
const PRODUCER_BYTES: usize = 3;
const LEVEL_BYTES: usize = 4;
const TIME_LINE_BYTES: usize = 12;
const TIME_STEP_BYTES: usize = 2;

/// The most levels of sub-parameters a parameter may hold, one inside
/// another. newbase nests one level: a combined parameter such as total
/// wind holds sub-parameters that hold none. Each level is a call of
/// [`read_data_ident`], so the limit bounds its recursion, which the
/// file's length alone would leave deep enough to exhaust a thread's stack.
const MAX_PARAM_NESTING: usize = 4;

/// Read an NFmiStringList (headerText or postProc).
fn read_string_list(r: &mut TextReader) -> Result<Vec<String>, QueryDataError> {
    let count = r.read_count("string list entries", STRING_BYTES, MAX_LIST_ENTRIES)?;
    let mut strings = Vec::with_capacity(count);
    for _ in 0..count {
        // Each item: "<classId> <NFmiString>"
        // classId is on the same logical unit but for simplicity we just read the line
        let _class_and_string = r.read_line()?;
        strings.push(_class_and_string);
    }
    Ok(strings)
}

/// Read NFmiParamDescriptor → returns Vec<ParamInfo>.
fn read_param_descriptor(r: &mut TextReader) -> Result<Vec<ParamInfo>, QueryDataError> {
    // "<classId> NFmiParamDescriptor"
    let _class_line = r.read_line()?;
    // "<interpolate> 0 0 0 "
    let _flags = r.read_line()?;

    // NFmiParamBag: <size>\n then that many NFmiDataIdent entries
    let size = r.read_count("parameters", PARAM_BYTES, MAX_LIST_ENTRIES)?;

    let mut params = Vec::with_capacity(size);
    for _ in 0..size {
        let param = read_data_ident(r, 0)?;
        params.push(param);
    }

    // Activity flags: "1 1 1 ... \n"
    let _activity = r.read_line()?;

    Ok(params)
}

/// Read a single NFmiDataIdent (parameter entry), `depth` levels of
/// sub-parameters below a top-level parameter ([`MAX_PARAM_NESTING`]).
fn read_data_ident(r: &mut TextReader, depth: usize) -> Result<ParamInfo, QueryDataError> {
    // NFmiParam (extends NFmiIndividual):
    // <ident>\n
    let id_line = r.read_line()?;
    let id: u32 = id_line.trim().parse().map_err(|_| QueryDataError::Parse {
        offset: r.pos,
        message: format!("Invalid param id: '{id_line}'"),
    })?;

    // NFmiString: <length> <name>
    let name = r.read_nfmi_string()?;

    // Skip trailing newline after string if present
    if r.pos < r.data.len() && r.data[r.pos] == b'\n' {
        r.pos += 1;
    }

    // <minValue> <maxValue> <interpolationMethod> <scale> <base> <precision> <formatString>
    // This is on one line: "32700 32700 1 32700 32700 4 %.1f"
    let values_line = r.read_line()?;
    let parts: Vec<&str> = values_line.split_whitespace().collect();
    let min_value: f32 = parts
        .first()
        .and_then(|s| s.parse().ok())
        .unwrap_or(MISSING_VALUE);
    let max_value: f32 = parts
        .get(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(MISSING_VALUE);

    // NFmiProducer (extends NFmiIndividual):
    // <ident>\n
    let _producer_id = r.read_line()?;
    // NFmiString: <length> <name>
    let producer = r.read_nfmi_string()?;
    if r.pos < r.data.len() && r.data[r.pos] == b'\n' {
        r.pos += 1;
    }

    // Type flags: "<type> <isGroup> <isActive> <containsIndividualParams> <isDataParam> <hasDataParams> 0 0 "
    let flags_line = r.read_line()?;
    let flag_parts: Vec<&str> = flags_line.split_whitespace().collect();
    let has_data_params = flag_parts
        .get(5)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);

    // Sub-parameters count
    if has_data_params != 0 {
        // NFmiParamBag of sub-params — skip them.
        // Note: NFmiParamBag does NOT have activity flags; those belong to
        // NFmiParamDescriptor which wraps the top-level bag only.
        let sub_count_line = r.read_line()?;
        let sub_count = sub_count_line.trim().parse().unwrap_or(0);
        let sub_count =
            r.check_count("sub-parameters", sub_count, PARAM_BYTES, MAX_LIST_ENTRIES)?;
        if sub_count > 0 && depth >= MAX_PARAM_NESTING {
            return Err(QueryDataError::Parse {
                offset: r.pos,
                message: format!("Sub-parameters nest more than {MAX_PARAM_NESTING} levels deep"),
            });
        }
        for _ in 0..sub_count {
            let _sub = read_data_ident(r, depth + 1)?;
        }
    }

    // Number of secondary producers
    let secondary_line = r.read_line()?;
    let secondary_count = secondary_line.trim().parse().unwrap_or(0);
    let secondary_count = r.check_count(
        "secondary producers",
        secondary_count,
        PRODUCER_BYTES,
        MAX_LIST_ENTRIES,
    )?;
    for _ in 0..secondary_count {
        // Skip each secondary producer (NFmiIndividual: id + string)
        let _id = r.read_line()?;
        let _name = r.read_nfmi_string()?;
        if r.pos < r.data.len() && r.data[r.pos] == b'\n' {
            r.pos += 1;
        }
    }

    Ok(ParamInfo {
        id,
        name,
        min_value,
        max_value,
        producer,
    })
}

/// Read NFmiHPlaceDescriptor → returns GridInfo.
fn read_hplace_descriptor(r: &mut TextReader) -> Result<GridInfo, QueryDataError> {
    // "<selectedType> <maxNumberOfSources> 0 0"
    let _header = r.read_line()?;

    // Location bag section: "<classId> NFmiLocationBag" or "0 ..."
    let loc_class_line = r.read_line()?;
    let loc_class_id: u32 = loc_class_line
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if loc_class_id != 0 {
        // Skip location bag (station data — not supported for now)
        return Err(QueryDataError::Parse {
            offset: r.pos,
            message: "Station-based querydata not supported (only gridded data)".into(),
        });
    }

    // Area section: "<classId> NFmiArea" or "0 ..."
    let area_class_line = r.read_line()?;
    let _area_class_id: u32 = area_class_line
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    // Standalone area is typically 0 for grid data (area is inside the grid)

    // Grid section: "41 NFmiGrid" or "0 ..."
    let grid_class_line = r.read_line()?;
    let grid_class_id: u32 = grid_class_line
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if grid_class_id != 41 {
        return Err(QueryDataError::Parse {
            offset: r.pos,
            message: format!("Expected NFmiGrid (classId=41), got classId={grid_class_id}"),
        });
    }

    // NFmiGrid contains: area + grid base + data pool
    let area = read_grid_area(r)?;

    // GridBase: interpolationMethod, startingCorner, xNumber yNumber
    let _interp = r.read_line()?;
    let _starting_corner = r.read_line()?;
    let dims_line = r.read_line()?;
    let dims: Vec<u32> = dims_line
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    if dims.len() < 2 {
        return Err(QueryDataError::Parse {
            offset: r.pos,
            message: format!("Invalid grid dimensions: '{dims_line}'"),
        });
    }
    let nx = dims[0];
    let ny = dims[1];

    // DataPool (grid's own data — usually empty)
    let _data_type = r.read_line()?; // "6"
    let binary_flag_line = r.read_line()?; // "0" or "1"
    let pool_size_line = r.read_line()?;
    let pool_size: u64 = pool_size_line.trim().parse().unwrap_or(0);
    if pool_size > 0 {
        // Skip embedded data, which the rest of the file must hold.
        let binary = binary_flag_line.trim() == "1";
        if binary {
            r.pos += r.check_count("grid data bytes", pool_size, 1, u64::MAX)?;
        } else {
            // Text floats — skip lines
            let values = r.check_count("grid data values", pool_size / 4, 1, u64::MAX)?;
            for _ in 0..values {
                let _ = r.read_line()?;
            }
        }
    }

    Ok(GridInfo::new(nx, ny, area))
}

/// Read the area definition inside an NFmiGrid.
fn read_grid_area(r: &mut TextReader) -> Result<GridArea, QueryDataError> {
    // "<classId> <className>"
    let class_line = r.read_line()?;
    let class_id: u32 = class_line
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    match class_id {
        10 => read_latlon_area(r),
        11 => read_rotated_latlon_area(r),
        13 => read_stereographic_area(r),
        84 => read_lcc_area(r),
        _ => Err(QueryDataError::UnsupportedArea(class_id)),
    }
}

/// Read NFmiLatLonArea (classId=10).
fn read_latlon_area(r: &mut TextReader) -> Result<GridArea, QueryDataError> {
    // NFmiArea base: NFmiRect (XY rect) — 2 points
    let _xy_p1 = r.read_line()?; // place point
    let _xy_p2 = r.read_line()?; // size point

    // Bottom-left (lon, lat)
    let bl_line = r.read_line()?;
    let bl = parse_point(&bl_line)?;

    // Top-right (lon, lat)
    let tr_line = r.read_line()?;
    let tr = parse_point(&tr_line)?;

    // 4 dummy doubles (old removed variables): "0 0\n0 0\n"
    let _dummy1 = r.read_line()?;
    let _dummy2 = r.read_line()?;

    // Scale factors: "xScale yScale"
    let _scale = r.read_line()?;

    Ok(GridArea {
        bottom_left: bl,
        top_right: tr,
        crs: Crs::Wgs84,
    })
}

/// Read NFmiRotatedLatLonArea (classId=11).
fn read_rotated_latlon_area(r: &mut TextReader) -> Result<GridArea, QueryDataError> {
    // First, the full NFmiLatLonArea serialization
    let base = read_latlon_area(r)?;

    // Then south pole position: "lon lat"
    let sp_line = r.read_line()?;
    let sp = parse_point(&sp_line)?;

    Ok(GridArea {
        bottom_left: base.bottom_left,
        top_right: base.top_right,
        crs: Crs::RotatedLatLon {
            south_pole_lat: sp.1.to_radians(),
            south_pole_lon: sp.0.to_radians(),
        },
    })
}

/// Read NFmiStereographicArea (classId=13, extends NFmiAzimuthalArea).
fn read_stereographic_area(r: &mut TextReader) -> Result<GridArea, QueryDataError> {
    // NFmiArea base: NFmiRect (XY rect)
    let _xy_p1 = r.read_line()?;
    let _xy_p2 = r.read_line()?;

    // Bottom-left (lon, lat)
    let bl_line = r.read_line()?;
    let bl = parse_point(&bl_line)?;

    // Top-right (lon, lat)
    let tr_line = r.read_line()?;
    let tr = parse_point(&tr_line)?;

    // Central longitude
    let clon_line = r.read_line()?;
    let central_lon: f64 = clon_line
        .trim()
        .parse()
        .map_err(|_| QueryDataError::Parse {
            offset: r.pos,
            message: format!("Invalid central longitude: '{clon_line}'"),
        })?;

    // Central latitude
    let clat_line = r.read_line()?;
    let central_lat: f64 = clat_line
        .trim()
        .parse()
        .map_err(|_| QueryDataError::Parse {
            offset: r.pos,
            message: format!("Invalid central latitude: '{clat_line}'"),
        })?;

    // True latitude
    let true_lat_line = r.read_line()?;
    let true_lat: f64 = true_lat_line
        .trim()
        .parse()
        .map_err(|_| QueryDataError::Parse {
            offset: r.pos,
            message: format!("Invalid true latitude: '{true_lat_line}'"),
        })?;

    // "radialRange 0 0"
    let _radial = r.read_line()?;

    // World rect (4 doubles as 2 points)
    let _wr_p1 = r.read_line()?;
    let _wr_p2 = r.read_line()?;

    Ok(GridArea {
        bottom_left: bl,
        top_right: tr,
        crs: newbase_stereographic(central_lon, central_lat, true_lat),
    })
}

/// newbase's earth radius, `kRearth` (`NFmiGlobals.h`, `const double
/// kRearth = 6371220.;`): the sphere its stereographic areas are computed
/// on (#1243).
const NEWBASE_EARTH_RADIUS: f64 = 6_371_220.0;

/// The stereographic projection newbase master computes an
/// `NFmiStereographicArea` with (#1243): on the [`NEWBASE_EARTH_RADIUS`]
/// sphere, its PROJ string `+proj=stere +lat_0={} +lat_ts={} +lon_0={}
/// +R={}` with `kRearth`, and scaled by `itsTrueLatScaleFactor`, `(D +
/// kRearth·sin φts) / (D + kRearth)` with `D = kRearth`: `(1 + sin φts) /
/// 2`, the scale true at the true latitude. The record states no figure,
/// but the world rect newbase stores in it is this projection's corners
/// to a millimetre, and kilometres off them on WGS84, on which newbase's
/// unmerged `WGS84` branch reads the record.
fn newbase_stereographic(central_lon: f64, central_lat: f64, true_lat: f64) -> Crs {
    Crs::Stereographic {
        lat0: central_lat.to_radians(),
        lon0: central_lon.to_radians(),
        k0: (1.0 + true_lat.to_radians().sin()) / 2.0,
        false_e: 0.0,
        false_n: 0.0,
        figure: Ellipsoid::sphere(NEWBASE_EARTH_RADIUS),
    }
}

/// Read NFmiLambertConformalConicArea (classId=84, extends NFmiArea directly).
///
/// Format (9 lines + possible empty lines between sections):
///   XY rect place, XY rect size, BL lon/lat, TR lon/lat,
///   [empty], central lon+lat, true lat1+lat2, radius,
///   world rect place, world rect size, [empty]
fn read_lcc_area(r: &mut TextReader) -> Result<GridArea, QueryDataError> {
    // NFmiArea base: NFmiRect (XY rect)
    let _xy_p1 = r.read_line()?;
    let _xy_p2 = r.read_line()?;

    // Bottom-left (lon, lat)
    let bl_line = r.read_line()?;
    let bl = parse_point(&bl_line)?;

    // Top-right (lon, lat)
    let tr_line = r.read_line()?;
    let tr = parse_point(&tr_line)?;

    // Skip empty lines between sections
    let mut central_line = r.read_line()?;
    while central_line.trim().is_empty() {
        central_line = r.read_line()?;
    }

    // "centralLon centralLat" on one line
    let central = parse_point(&central_line)?;
    let central_lon = central.0;
    let central_lat = central.1;

    // "trueLat1 trueLat2" on one line
    let true_lats_line = r.read_line()?;
    let true_lats = parse_point(&true_lats_line)?;
    let true_lat1 = true_lats.0;
    let true_lat2 = true_lats.1;

    // Earth radius, e.g. 6371220: newbase master computes the cone on this
    // sphere (`+proj=lcc … +R={}` with `itsRadius`), so a record without a
    // usable one is an error, never a WGS84 guess (#1243).
    let radius_line = r.read_line()?;
    let radius = radius_line
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|r| r.is_finite() && *r > 0.0)
        .ok_or_else(|| QueryDataError::Parse {
            offset: r.pos,
            message: format!("Invalid earth radius: '{radius_line}'"),
        })?;

    // World rect (4 doubles as 2 points, precision 15)
    let _wr_p1 = r.read_line()?;
    let _wr_p2 = r.read_line()?;

    // Skip trailing empty line if present
    if r.pos < r.data.len() && r.data[r.pos] == b'\n' {
        r.pos += 1;
    }

    Ok(GridArea {
        bottom_left: bl,
        top_right: tr,
        crs: Crs::LambertConformalConic {
            lat1: true_lat1.to_radians(),
            lat2: true_lat2.to_radians(),
            lat0: central_lat.to_radians(),
            lon0: central_lon.to_radians(),
            false_e: 0.0,
            false_n: 0.0,
            radius: Some(radius),
        },
    })
}

/// Read NFmiVPlaceDescriptor → returns Vec<f32> of level values.
fn read_vplace_descriptor(r: &mut TextReader) -> Result<Vec<f32>, QueryDataError> {
    // NFmiLevelBag: <size>\n
    let size = r.read_count("levels", LEVEL_BYTES, MAX_LIST_ENTRIES)?;

    let mut levels = Vec::with_capacity(size);
    for _ in 0..size {
        // NFmiLevel: <ident>\n <NFmiString>\n <levelValue>\n
        let _level_type = r.read_line()?;
        let _level_name = r.read_nfmi_string()?;
        if r.pos < r.data.len() && r.data[r.pos] == b'\n' {
            r.pos += 1;
        }
        let val_line = r.read_line()?;
        let val: f32 = val_line.trim().parse().unwrap_or(0.0);
        levels.push(val);
    }

    // Step
    let _step = r.read_line()?;

    Ok(levels)
}

/// Read NFmiTimeDescriptor → returns (times, origin_time).
/// Parsed time descriptor result: (times, origin_time, is_binary, pool_size_bytes).
type TimeDescriptorResult = (Vec<DateTime<Utc>>, DateTime<Utc>, bool, usize);

/// Parses through the raw data header as well since the time descriptor
/// footer blends into it.
fn read_time_descriptor(r: &mut TextReader) -> Result<TimeDescriptorResult, QueryDataError> {
    // "<timeListIdent> NFmiTimeDescriptor"
    let header_line = r.read_line()?;
    let time_list_ident: u32 = header_line
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let times = if time_list_ident == 1 {
        // NFmiTimeList: <count>\n then <year month day hour min sec>\n per item
        let count = r.read_count("valid times", TIME_LINE_BYTES, MAX_TIME_STEPS)?;
        let mut times = Vec::with_capacity(count);
        for _ in 0..count {
            let time_line = r.read_line()?;
            times.push(parse_time(&time_line)?);
        }
        times
    } else {
        // NFmiTimeBag: first_time, last_time, resolution
        let first_line = r.read_line()?;
        let first = parse_time(&first_line)?;
        let last_line = r.read_line()?;
        let last = parse_time(&last_line)?;
        let res_line = r.read_line()?;
        let res_minutes: i64 = res_line.trim().parse().unwrap_or(60);
        time_bag(r, first, last, res_minutes)?
    };

    // Origin time bag (always NFmiTimeBag): first_time, last_time
    let origin_first_line = r.read_line()?;
    let origin_time = parse_time(&origin_first_line)?;
    let _origin_last = r.read_line()?;

    // Origin time bag resolution + descriptor flags + activity flags.
    // The exact structure varies by version but always ends before the raw
    // data section which starts with "6\n1\n<poolsize>\n". Consume lines
    // until we hit the raw data marker.
    loop {
        let line = r.read_line()?;
        let trimmed = line.trim();
        if trimmed == "6" {
            // Peek: next line should be "0" or "1" (binary flag)
            let next = r.read_line()?;
            let flag = next.trim();
            if flag == "0" || flag == "1" {
                // This is the raw data header — put the binary flag back
                // by rewinding past it. We'll re-read it in the caller.
                // Actually, easier to just return early with the flag info.
                let pool_size_str = r.read_line()?;
                let pool_size: usize =
                    pool_size_str
                        .trim()
                        .parse()
                        .map_err(|_| QueryDataError::Parse {
                            offset: r.pos,
                            message: format!("Invalid pool size: '{pool_size_str}'"),
                        })?;
                return Ok((times, origin_time, flag == "1", pool_size));
            }
            // Not the raw data marker — continue scanning
        }
    }
}

/// The valid times of an `NFmiTimeBag`: `first`, then one every
/// `res_minutes` up to `last` (`first` alone when `last` is not after it).
/// The step count is worked out before anything is allocated and checked
/// like a header count ([`TIME_STEP_BYTES`], [`MAX_TIME_STEPS`]); a bag
/// reaching past `first` needs a positive step.
fn time_bag(
    r: &TextReader,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    res_minutes: i64,
) -> Result<Vec<DateTime<Utc>>, QueryDataError> {
    let span = (last - first).num_seconds().max(0);
    let (step, after) = if span == 0 {
        (chrono::TimeDelta::zero(), 0)
    } else {
        let step = chrono::TimeDelta::try_minutes(res_minutes)
            .filter(|step| *step > chrono::TimeDelta::zero())
            .ok_or_else(|| QueryDataError::Parse {
                offset: r.pos,
                message: format!("Invalid time bag resolution: {res_minutes} minutes"),
            })?;
        (step, span / step.num_seconds())
    };
    let count = r.check_count(
        "valid times",
        (after as u64).saturating_add(1),
        TIME_STEP_BYTES,
        MAX_TIME_STEPS,
    )?;
    // `count` is at most MAX_TIME_STEPS, and `first + step * k` at most `last`.
    Ok((0..count as i32).map(|k| first + step * k).collect())
}

/// Parse "x y" as (f64, f64).
fn parse_point(line: &str) -> Result<(f64, f64), QueryDataError> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(QueryDataError::Parse {
            offset: 0,
            message: format!("Expected 2 values in point, got: '{line}'"),
        });
    }
    let x: f64 = parts[0].parse().map_err(|_| QueryDataError::Parse {
        offset: 0,
        message: format!("Invalid x coordinate: '{}'", parts[0]),
    })?;
    let y: f64 = parts[1].parse().map_err(|_| QueryDataError::Parse {
        offset: 0,
        message: format!("Invalid y coordinate: '{}'", parts[1]),
    })?;
    Ok((x, y))
}

/// Parse "year month day hour min sec" as DateTime<Utc>.
fn parse_time(line: &str) -> Result<DateTime<Utc>, QueryDataError> {
    let parts: Vec<i32> = line
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    if parts.len() < 6 {
        return Err(QueryDataError::Parse {
            offset: 0,
            message: format!("Expected 6 time components, got: '{line}'"),
        });
    }
    let dt = NaiveDateTime::new(
        chrono::NaiveDate::from_ymd_opt(parts[0], parts[1] as u32, parts[2] as u32).ok_or_else(
            || QueryDataError::Parse {
                offset: 0,
                message: format!("Invalid date: {}-{}-{}", parts[0], parts[1], parts[2]),
            },
        )?,
        chrono::NaiveTime::from_hms_opt(parts[3] as u32, parts[4] as u32, parts[5] as u32)
            .ok_or_else(|| QueryDataError::Parse {
                offset: 0,
                message: format!("Invalid time: {}:{}:{}", parts[3], parts[4], parts[5]),
            })?,
    );
    Ok(DateTime::from_naive_utc_and_offset(dt, Utc))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_file() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/ecmwf-kenya/202604042019_202604040600_ecmwf_kenya_surface.sqd")
    }

    #[test]
    fn parse_ecmwf_kenya() {
        let path = test_file();
        assert!(
            path.exists(),
            "ecmwf-kenya fixture missing: {}",
            path.display()
        );

        let qd = QueryData::open(&path).unwrap();

        // Verify parameters. The committed fixture is a qdcrop subset of the
        // original (msl/2t/precip kept, in that order) — see testdata README.
        assert_eq!(qd.params.len(), 3, "Expected 3 parameters");
        assert_eq!(qd.params[0].name, "Mean Sea Level Pressure (msl)");
        assert_eq!(qd.params[1].name, "2 Metre Temperature (2t)");

        // Verify grid (cropped Kenya box, decimated 2×)
        assert_eq!(qd.grid.nx, 16);
        assert_eq!(qd.grid.ny, 21);
        assert!(matches!(qd.grid.area.crs, Crs::Wgs84));
        assert!((qd.grid.area.bottom_left.0 - 34.0).abs() < 0.01);
        assert!((qd.grid.area.bottom_left.1 - 4.75).abs() < 0.01);
        assert!((qd.grid.area.top_right.0 - 41.5).abs() < 0.01);
        assert!((qd.grid.area.top_right.1 - (-5.25)).abs() < 0.01);

        // Verify levels
        assert_eq!(qd.levels.len(), 1, "Expected 1 level (surface)");

        // Verify times (cropped to +0/+3/+6/+9h)
        assert_eq!(qd.times.len(), 4, "Expected 4 time steps");
        assert_eq!(
            qd.times[0].format("%Y-%m-%dT%H:%M").to_string(),
            "2026-04-04T06:00"
        );

        // Verify origin time
        assert_eq!(
            qd.origin_time.format("%Y-%m-%dT%H:%M").to_string(),
            "2026-04-04T06:00"
        );

        // Verify data access — first grid point, first param, first time
        // Should be a valid MSLP value (typically 900-1100 hPa)
        let val = qd.value(0, 0, 0, 0);
        if let Some(v) = val {
            assert!(v > 800.0 && v < 1200.0, "MSLP value {v} out of range");
        }

        // Verify temperature (param 1) at some grid point — ECMWF Kenya uses Celsius
        let temp = qd.value(1, qd.grid_size() / 2, 0, 0);
        if let Some(t) = temp {
            assert!(
                t > -100.0 && t < 100.0,
                "Temperature {t} out of range (Celsius)"
            );
        }
    }

    /// `bytes` as one gzip member or bzip2 stream.
    pub(crate) fn packed(bytes: &[u8], packing: Packing) -> Vec<u8> {
        match packing {
            Packing::Gzip => {
                let level = flate2::Compression::fast();
                let mut encoder = flate2::write::GzEncoder::new(Vec::new(), level);
                encoder.write_all(bytes).unwrap();
                encoder.finish().unwrap()
            }
            Packing::Bzip2 => {
                let level = bzip2::Compression::fast();
                let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), level);
                encoder.write_all(bytes).unwrap();
                encoder.finish().unwrap()
            }
        }
    }

    /// #39: unpacking gives the file's bytes, from several members too
    /// (`cat a.gz b.gz`, pigz, pbzip2), and refuses what is not querydata, a
    /// truncated or damaged stream, and more than the cap.
    #[test]
    fn a_compressed_file_unpacks_within_its_cap() {
        for packing in [Packing::Gzip, Packing::Bzip2] {
            unpacks_within_its_cap(packing);
        }
        // A read or write that fails for another reason may work next time.
        let transient = || std::io::Error::from(ErrorKind::TimedOut);
        assert!(!QueryDataError::Unpack(transient()).is_in_the_file());
        assert!(!QueryDataError::UnpackTo(transient()).is_in_the_file());
    }

    fn unpacks_within_its_cap(packing: Packing) {
        let bytes = std::fs::read(test_file()).unwrap();
        let unpacked = |stream: &[u8], most: u64| -> Result<Vec<u8>, QueryDataError> {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(stream).unwrap();
            let out = unpack(File::open(file.path()).unwrap(), packing, most)?;
            // SAFETY: the file has no name and nothing writes it again.
            Ok(unsafe { Mmap::map(&out) }.unwrap().to_vec())
        };
        let len = bytes.len() as u64;
        let whole = packed(&bytes, packing);
        assert!(unpacked(&whole, len).unwrap() == bytes);
        let (head, tail) = bytes.split_at(1000);
        let members = [packed(head, packing), packed(tail, packing)].concat();
        assert!(unpacked(&members, len).unwrap() == bytes);

        let failure = |stream: &[u8], most| {
            let e = unpacked(stream, most).expect_err("refused");
            assert!(e.is_in_the_file(), "{packing:?}: {e}");
            e
        };
        assert!(matches!(
            failure(&whole, len - 1),
            QueryDataError::UnpackedTooLarge { most } if most == len - 1
        ));
        assert!(matches!(
            failure(&whole[..whole.len() / 2], len),
            QueryDataError::Unpack(_)
        ));
        let mut damaged = whole.clone();
        // In gzip's trailing checksum; in bzip2's last compressed block.
        let at = damaged.len() - if packing == Packing::Gzip { 8 } else { 40 };
        damaged[at] ^= 1;
        assert!(matches!(failure(&damaged, len), QueryDataError::Unpack(_)));
        assert!(matches!(
            failure(&packed(&[0; 4096], packing), len),
            QueryDataError::BadMagic
        ));
        assert!(matches!(failure(&bytes, len), QueryDataError::Unpack(_)));
    }

    /// A header string is UTF-8 when it is valid UTF-8, else ISO-8859-1,
    /// every byte the code point of its value (#1251).
    #[test]
    fn header_text_is_utf8_else_latin1() {
        assert_eq!(header_text(b"L\xe4mp\xf6tila"), "Lämpötila");
        assert_eq!(header_text("Lämpötila".as_bytes()), "Lämpötila");
        assert_eq!(
            header_text(b"2 Metre Temperature (2t)"),
            "2 Metre Temperature (2t)"
        );
        let every_byte: Vec<u8> = (0..=255).collect();
        assert!(header_text(&every_byte).chars().map(u32::from).eq(0..=255));
    }

    /// The Kenya fixture with `renames` spliced into its header, parsed
    /// from memory.
    fn kenya_renamed(renames: &[(&[u8], &[u8])]) -> Result<QueryData, QueryDataError> {
        spliced(&test_file(), renames)
    }

    /// The MEPS fixture, 277 KB, with `renames` spliced into its header,
    /// parsed from memory.
    fn meps_renamed(renames: &[(&[u8], &[u8])]) -> Result<QueryData, QueryDataError> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/meps/20260405T180000Z_meps_northeurope_surface.sqd");
        spliced(&path, renames)
    }

    /// The file at `path` with `renames` spliced into its header, parsed
    /// from memory.
    fn spliced(path: &Path, renames: &[(&[u8], &[u8])]) -> Result<QueryData, QueryDataError> {
        let mut bytes = std::fs::read(path).unwrap();
        for (from, to) in renames {
            let at = bytes
                .windows(from.len())
                .position(|w| w == *from)
                .expect("text in the fixture header");
            bytes.splice(at..at + from.len(), to.iter().copied());
        }
        let mut map = memmap2::MmapMut::map_anon(bytes.len()).unwrap();
        map.copy_from_slice(&bytes);
        QueryData::from_mmap(map.make_read_only().unwrap())
    }

    /// The header count error of `result`, as `(what, count, most)`.
    fn header_count(result: Result<QueryData, QueryDataError>) -> (&'static str, u64, u64) {
        match result {
            Err(QueryDataError::HeaderCount {
                what, count, most, ..
            }) => (what, count, most),
            Err(e) => panic!("expected a header count error, got {e}"),
            Ok(_) => panic!("expected a header count error, the file loaded"),
        }
    }

    /// A count in the header that the rest of the file cannot hold is
    /// refused before anything is allocated or read for it: each list, the
    /// grid's embedded data, and a time bag reaching further than the
    /// activity flags after it.
    #[test]
    fn header_counts_past_the_file_are_refused() {
        let size = std::fs::metadata(test_file()).unwrap().len();
        for (what, from, to, count) in [
            (
                "string list entries",
                &b"\n0\n0\n34 NFmiParamDescriptor\n"[..],
                &b"\n1000000000000000\n0\n34 NFmiParamDescriptor\n"[..],
                1_000_000_000_000_000,
            ),
            (
                "parameters",
                b"NFmiParamDescriptor\n0 0 0 0 \n3\n",
                b"NFmiParamDescriptor\n0 0 0 0 \n18446744073709551615\n",
                u64::MAX,
            ),
            (
                "grid data bytes",
                b"16 21\n6\n0\n0\n",
                b"16 21\n6\n1\n100000000\n",
                100_000_000,
            ),
            (
                "levels",
                b"16 21\n6\n0\n0\n1\n",
                b"16 21\n6\n0\n0\n4000000000\n",
                4_000_000_000,
            ),
            (
                "valid times",
                b"1 NFmiTimeDescriptor\n4\n",
                b"1 NFmiTimeDescriptor\n1000000000000\n",
                1_000_000_000_000,
            ),
            (
                "valid times",
                b"1 NFmiTimeDescriptor\n4\n2026 4 4 6 0 0\n2026 4 4 9 0 0\n\
                  2026 4 4 12 0 0\n2026 4 4 15 0 0\n",
                // A year of hourly steps, two bytes of activity flags each.
                b"0 NFmiTimeDescriptor\n2025 4 4 15 0 0\n2026 4 4 15 0 0\n60\n",
                365 * 24 + 1,
            ),
        ] {
            let (refused, declared, most) = header_count(kenya_renamed(&[(from, to)]));
            assert_eq!((refused, declared), (what, count));
            assert!(most < size, "{what}: at most {most}");
        }

        // A string longer than the rest of the file, and a data size whose
        // product overflows.
        for (from, to) in [
            (
                &b"\n29 Mean Sea Level Pressure (msl)\n"[..],
                &b"\n18446744073709551615 Mean Sea Level Pressure (msl)\n"[..],
            ),
            (b"\n16 21\n", b"\n4294967295 4294967295\n"),
        ] {
            assert!(matches!(
                kenya_renamed(&[(from, to)]),
                Err(QueryDataError::Parse { .. })
            ));
        }
    }

    /// A count the file could hold is still refused past the cap of its
    /// list: the MEPS fixture has room for 277 k one-byte header lines.
    #[test]
    fn header_counts_past_the_cap_are_refused() {
        let declared = MAX_LIST_ENTRIES + 1;
        let to = format!("\n{declared}\n0\n34 NFmiParamDescriptor\n");
        let result = meps_renamed(&[(b"\n0\n0\n34 NFmiParamDescriptor\n", to.as_bytes())]);
        assert_eq!(
            header_count(result),
            ("string list entries", declared, MAX_LIST_ENTRIES)
        );
    }

    /// The Kenya fixture with its 2 m temperature holding sub-parameters
    /// `levels` deep, one per level, the deepest holding none: its type
    /// flags' `hasDataParams` set, then a count of one and the next.
    fn nested(levels: usize) -> Result<QueryData, QueryDataError> {
        const T2M: &[u8] = b"\n4\n24 2 Metre Temperature (2t)\n\
            32700 32700 1 32700 32700 4 %.1f\n240\n13 ECMWF Surface\n\
            1 1 1 1 1 0 0 0 \n0\n353\n";
        let mut entry = String::from("\n");
        for level in 0..=levels {
            entry += if level == 0 {
                "4\n24 2 Metre Temperature (2t)\n"
            } else {
                "40\n3 sub\n"
            };
            entry += "32700 32700 1 32700 32700 4 %.1f\n240\n13 ECMWF Surface\n";
            entry += if level < levels {
                "1 1 1 1 1 1 0 0 \n1\n"
            } else {
                "1 1 1 1 1 0 0 0 \n"
            };
        }
        // Each level's secondary producer count, the deepest's first.
        entry += &"0\n".repeat(levels + 1);
        entry += "353\n";
        kenya_renamed(&[(T2M, entry.as_bytes())])
    }

    /// Sub-parameters nest at most `MAX_PARAM_NESTING` levels deep: the
    /// parameter holding them reads as before, and one level more is
    /// refused.
    #[test]
    fn sub_parameters_nest_at_most_the_limit() {
        let original = QueryData::open(&test_file()).unwrap();
        let qd = nested(MAX_PARAM_NESTING).unwrap();
        assert_eq!(qd.params.len(), 3);
        assert_eq!(qd.params[1].name, original.params[1].name);
        assert_eq!(qd.params[2].name, original.params[2].name);
        assert_eq!(qd.grid_values(1, 0, 0), original.grid_values(1, 0, 0));
        assert!(matches!(
            nested(MAX_PARAM_NESTING + 1),
            Err(QueryDataError::Parse { .. })
        ));
    }

    /// A time bag lists `first`, then one time per step up to `last`, as the
    /// time list it stands for; a bag reaching past `first` without a
    /// positive step, or with a step no duration holds, is refused.
    #[test]
    fn time_bags_list_their_steps() {
        const LIST: &[u8] = b"1 NFmiTimeDescriptor\n4\n2026 4 4 6 0 0\n2026 4 4 9 0 0\n\
            2026 4 4 12 0 0\n2026 4 4 15 0 0\n";
        let bag =
            |step: &str| format!("0 NFmiTimeDescriptor\n2026 4 4 6 0 0\n2026 4 4 15 0 0\n{step}\n");
        let original = QueryData::open(&test_file()).unwrap();
        let qd = kenya_renamed(&[(LIST, bag("180").as_bytes())]).unwrap();
        assert_eq!(qd.times, original.times);
        assert_eq!(qd.grid_values(1, 0, 3), original.grid_values(1, 0, 3));
        for step in ["0", "-180", "9223372036854775807"] {
            assert!(
                matches!(
                    kenya_renamed(&[(LIST, bag(step).as_bytes())]),
                    Err(QueryDataError::Parse { .. })
                ),
                "step {step}"
            );
        }
    }

    /// newbase writes header strings as 8-bit text, ISO-8859-1 in FMI's
    /// files (#1251). The 2 m temperature named `Lämpötila` in it, its
    /// producer `ECMWF sää` and a header text line `Sääennuste` load,
    /// and so does the name in UTF-8. The parameter is still its number,
    /// its values the same; an ASCII name next to it is unchanged.
    #[test]
    fn latin1_header_strings_load() {
        const T2M: &[u8] = b"\n4\n24 2 Metre Temperature (2t)\n\
            32700 32700 1 32700 32700 4 %.1f\n240\n13 ECMWF Surface\n";
        const HEADER_TEXT: &[u8] = b"\n0\n0\n34 NFmiParamDescriptor\n";
        let original = QueryData::open(&test_file()).unwrap();
        for name in [&b"9 L\xe4mp\xf6tila"[..], b"11 L\xc3\xa4mp\xc3\xb6tila"] {
            let param = [
                b"\n4\n",
                name,
                b"\n32700 32700 1 32700 32700 4 %.1f\n240\n9 ECMWF s\xe4\xe4\n",
            ]
            .concat();
            let qd = kenya_renamed(&[
                (T2M, &param),
                (
                    HEADER_TEXT,
                    b"\n1\n0 10 S\xe4\xe4ennuste\n0\n34 NFmiParamDescriptor\n",
                ),
            ])
            .unwrap();
            assert_eq!(qd.params[1].name, "Lämpötila");
            assert_eq!(qd.params[1].producer, "ECMWF sää");
            assert_eq!(qd.params[1].id, 4);
            assert_eq!(qd.params[0].name, "Mean Sea Level Pressure (msl)");
            assert_eq!(qd.params[0].producer, "ECMWF Surface");
            for name in ["Lämpötila", "LÄMPÖTILA", "4"] {
                assert_eq!(qd.param_index_by_name(name), Some(1), "{name}");
            }
            assert_eq!(qd.param_index_by_name("msl"), Some(0));
            assert_eq!(qd.grid_values(1, 0, 0), original.grid_values(1, 0, 0));
        }
    }

    #[test]
    fn grid_lonlat_corners() {
        let path = test_file();
        assert!(path.exists(), "ecmwf-kenya fixture missing");

        let qd = QueryData::open(&path).unwrap();

        // The stored corners are grid-point centres: index 0 is exactly
        // (34, 4.75) — this fixture's *north*west corner, not a "bottom-left"
        // — the last index exactly (41.5, -5.25), and the 0.5° spacing is
        // span / (n - 1), not span / n.
        let last_idx = qd.grid_size() - 1;
        for (idx, want) in [
            (0, (34.0, 4.75)),
            (1, (34.5, 4.75)),
            (qd.grid.nx as usize, (34.0, 4.25)),
            (last_idx, (41.5, -5.25)),
        ] {
            let got = qd.grid_lonlat(idx);
            assert!(
                (got.0 - want.0).abs() < 1e-9 && (got.1 - want.1).abs() < 1e-9,
                "index {idx}: {got:?}, want {want:?}"
            );
        }
    }

    #[test]
    fn param_lookup() {
        let path = test_file();
        assert!(path.exists(), "ecmwf-kenya fixture missing");

        let qd = QueryData::open(&path).unwrap();
        // By numeric ID
        assert!(qd.param_index(1).is_some()); // MSLP
        assert!(qd.param_index(99999).is_none());

        // By full name
        assert!(qd.param_index_by_name("2 Metre Temperature (2t)").is_some());

        // By short name (content inside parentheses)
        assert_eq!(
            qd.param_index_by_name("2t"),
            qd.param_index_by_name("2 Metre Temperature (2t)")
        );
        assert_eq!(
            qd.param_index_by_name("msl"),
            qd.param_index_by_name("Mean Sea Level Pressure (msl)")
        );

        // By numeric ID as string
        assert_eq!(qd.param_index_by_name("1"), qd.param_index(1));

        // No match
        assert!(qd.param_index_by_name("nonexistent").is_none());
    }

    #[test]
    fn parse_meps_lcc() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/meps");
        let files: Vec<_> = std::fs::read_dir(&path)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "sqd"))
            .collect();
        assert!(!files.is_empty(), "meps fixture missing in {path:?}");

        let qd = QueryData::open(&files[0].path()).unwrap();

        assert!(matches!(
            qd.grid.area.crs,
            Crs::LambertConformalConic { .. }
        ));
        assert!(qd.grid.nx > 0);
        assert!(qd.grid.ny > 0);
        // Cropped fixture shape (see testdata/QUERYDATA_FIXTURES.md): 2 params,
        // 3 timesteps — assert exactly so a regression in the LCC parse path
        // can't pass with 0 params / 1 time.
        assert_eq!(qd.params.len(), 2, "meps fixture: expected 2 params");
        assert_eq!(qd.times.len(), 3, "meps fixture: expected 3 timesteps");

        // Grid points, against PROJ on the area's own sphere (`cs2cs
        // +proj=lcc +lat_1=63.3 +lat_2=63.3 +lat_0=63.3 +lon_0=15
        // +R=6371220`, PROJ 9.x). The stored corners are the north-west and
        // south-east grid points; index 0 is the south-west one (rows run
        // south to north, see `GridInfo::new`).
        assert!(matches!(
            qd.grid.area.crs,
            Crs::LambertConformalConic {
                radius: Some(r),
                ..
            } if r == 6_371_220.0
        ));
        let (nx, ny) = (qd.grid.nx as usize, qd.grid.ny as usize);
        for (col, qd_row, want) in [
            (0, ny - 1, (9.04369, 64.9579)),
            (nx - 1, 0, (19.134, 60.0194)),
            (0, 0, (9.96756804, 59.98724574)),
            (nx - 1, ny - 1, (19.89425131, 64.99599347)),
            (50, 60, (14.40866301, 62.78083790)),
        ] {
            let got = qd.grid_lonlat(qd_row * nx + col);
            assert!(
                (got.0 - want.0).abs() < 1e-6 && (got.1 - want.1).abs() < 1e-6,
                "col {col} row {qd_row}: {got:?}, PROJ {want:?}"
            );
        }

        // Against the producer's own grid: the file's world rect, (-280072.24,
        // -357576.50) + (509991.86 × 554975.39) m on the sphere, puts grid
        // point (57, 57) at (15.09635294, 62.64719351). Anchoring on the
        // stored corners, which carry only six significant digits, lands
        // within a few metres; on WGS84 it was 69 m off (#800).
        let (lon, lat) = qd.grid_lonlat(57 * nx + 57);
        let (d_east, d_north) = (
            (lon - 15.09635294) * 111_195.0 * lat.to_radians().cos(),
            (lat - 62.64719351) * 111_195.0,
        );
        assert!(
            d_east.hypot(d_north) < 10.0,
            "grid point (57, 57) is {:.1} m from the producer's",
            d_east.hypot(d_north)
        );
    }

    /// A stereographic area, newbase's polar aspect true at 60°N, on its
    /// sphere.
    fn polar_area(lon0: f64, bottom_left: (f64, f64), top_right: (f64, f64)) -> GridArea {
        GridArea {
            bottom_left,
            top_right,
            crs: newbase_stereographic(lon0, 90.0, 60.0),
        }
    }

    /// Two stereographic records as newbase master writes them, from
    /// qdtools' test data (`input/qdtogrib/smartmet.fqd` and
    /// `output/qdfilter_sum_griddata_a`): XY rect, corners, central
    /// longitude and latitude, true latitude, radial range, and the world
    /// rect, its projected corner and size in metres to 15 digits.
    const NEWBASE_STEREOGRAPHIC_RECORDS: [&str; 2] = [
        "13 kNFmiStereographicArea\n0 0\n1 1\n5.4211 52.6997\n45.3471 70.8257\n20\n90\n60\n0 0 0\n\
         -1010031.25495442 -3883432.02090379\n1869703.85148815 2068643.30449177\n",
        "13 kNFmiStereographicArea\n0 0\n1 1\n19 58\n40 71\n25\n90\n60\n0 0 0\n\
         -356345.400197232 -3390400.00861632\n871269.145981957 1468678.42758681\n",
    ];

    /// The world rect a record stores: its south-west corner and size, m.
    fn stored_world_rect(record: &str) -> [f64; 4] {
        let lines: Vec<&str> = record.lines().collect();
        let point = |line: &str| -> Vec<f64> {
            line.split_whitespace()
                .map(|v| v.parse().unwrap())
                .collect()
        };
        let (place, size) = (point(lines[9]), point(lines[10]));
        [place[0], place[1], size[0], size[1]]
    }

    /// The world rect `crs` gives the area's corners, as newbase computes
    /// it: the south-west corner and the size, m.
    fn world_rect(crs: &Crs, area: &GridArea) -> [f64; 4] {
        let (x0, y0) = crs.forward(area.bottom_left.0, area.bottom_left.1);
        let (x1, y1) = crs.forward(area.top_right.0, area.top_right.1);
        [x0, y0, x1 - x0, y1 - y0]
    }

    /// A stereographic area projects on newbase master's 6 371 220 m
    /// sphere, scaled true at its true latitude (#1243). The world rects
    /// newbase wrote into qdtools' test files are this projection's
    /// corners to a millimetre; on WGS84 they miss by kilometres. Pinned
    /// against `cs2cs +proj=longlat +R=6371220 +to +proj=stere +lat_0=90
    /// +lat_ts=60 +lon_0=20 +R=6371220`, forward `-f %.4f`, inverse `-I -f
    /// %.9f` (PROJ 9.8.1).
    #[test]
    fn stereographic_areas_are_on_newbase_sphere() {
        let areas: Vec<GridArea> = NEWBASE_STEREOGRAPHIC_RECORDS
            .iter()
            .map(|record| read_grid_area(&mut TextReader::new(record.as_bytes(), 0)).unwrap())
            .collect();
        let crs = &areas[0].crs;
        match *crs {
            Crs::Stereographic { k0, figure, .. } => {
                assert_eq!(figure, Ellipsoid::sphere(6_371_220.0));
                assert_eq!(k0, (1.0 + 60.0_f64.to_radians().sin()) / 2.0);
            }
            ref other => panic!("expected Stereographic, got {other:?}"),
        }
        for ((lon, lat), (x, y)) in [
            ((20.0, 60.0), (0.0, -3_185_610.0)),
            ((30.0, 65.0), (457_683.884_8, -2_595_654.294_8)),
        ] {
            let (fx, fy) = crs.forward(lon, lat);
            assert!((fx - x).abs() < 1e-3 && (fy - y).abs() < 1e-3, "{fx},{fy}");
        }
        for ((x, y), (lon, lat)) in [
            ((0.0, -3_000_000.0), (20.0, 61.675_594_113)),
            ((500_000.0, -2_500_000.0), (31.309_932_474, 65.793_002_496)),
        ] {
            let (ilon, ilat) = crs.inverse(x, y).unwrap();
            assert!(
                (ilon - lon).abs() < 1e-9 && (ilat - lat).abs() < 1e-9,
                "{ilon},{ilat}"
            );
        }
        for (record, area) in NEWBASE_STEREOGRAPHIC_RECORDS.iter().zip(&areas) {
            let stored = stored_world_rect(record);
            let on = |crs: &Crs| {
                let rect = world_rect(crs, area);
                (0..4)
                    .map(|i| (rect[i] - stored[i]).abs())
                    .fold(0.0, f64::max)
            };
            assert!(on(&area.crs) < 1e-3, "{record}: {} m", on(&area.crs));
            let Crs::Stereographic { lat0, lon0, .. } = area.crs else {
                unreachable!()
            };
            let on_wgs84 = Crs::Stereographic {
                lat0,
                lon0,
                k0: ds_core::geo::polar_stereographic_k0(60.0_f64.to_radians(), &Ellipsoid::WGS84),
                false_e: 0.0,
                false_n: 0.0,
                figure: Ellipsoid::WGS84,
            };
            assert!(on(&on_wgs84) > 1000.0, "{record}: {} m", on(&on_wgs84));
        }
    }

    /// An LCC record's radius is the sphere newbase master computes the
    /// cone on; one without a usable radius is an error, never WGS84
    /// (#1243). MEPS's record, as `parse_meps_lcc` reads it from the file.
    #[test]
    fn lcc_area_needs_its_radius() {
        let record = |radius: &str| {
            format!(
                "84 kNFmiLambertConformalConicArea\n0 0\n1 1\n9.04369 64.9579\n19.134 60.0194\n\n\
                 15 63.3\n63.3 63.3\n{radius}\n-280072.240243339 -357576.50374628\n\
                 509991.857955311 554975.392815288\n\n"
            )
        };
        let read =
            |radius: &str| read_grid_area(&mut TextReader::new(record(radius).as_bytes(), 0));
        match read("6.37122e+06").unwrap().crs {
            Crs::LambertConformalConic { radius, .. } => assert_eq!(radius, Some(6_371_220.0)),
            other => panic!("expected LCC, got {other:?}"),
        }
        for bad in ["", "abc", "0", "-6371220"] {
            assert!(
                matches!(read(bad), Err(QueryDataError::Parse { .. })),
                "radius '{bad}'"
            );
        }
    }

    /// The extents are pole- and seam-aware (#1194): an area around the
    /// North Pole reaches it at every longitude, which its edges circle
    /// and stay short of, and one across the antimeridian is `west >
    /// east`, never a longitude past 180°, which the CRS84 domain cut.
    #[test]
    fn extents_reach_the_pole_and_cross_the_antimeridian() {
        // Corners at 70°N on the 45°W and 135°E meridians: the pole is the
        // middle of the grid.
        let grid = GridInfo::new(41, 41, polar_area(0.0, (-45.0, 70.0), (135.0, 70.0)));
        let [w, s, e, n] = grid.lonlat_extent();
        assert_eq!((w, e, n), (-180.0, 180.0, 90.0), "{:?}", grid.bbox());
        assert!((69.0..70.0).contains(&s), "{s}");
        assert_eq!(grid.bbox(), grid.lonlat_extent());
        let [.., edges_n] = grid.geo_transform().bbox();
        assert!(edges_n < 76.0, "the edges stop at {edges_n}");
        // Centred on the antimeridian, 170°E to 170°W.
        let grid = GridInfo::new(21, 21, polar_area(180.0, (170.0, 55.0), (-170.0, 65.0)));
        let [w, s, e, n] = grid.lonlat_extent();
        assert!(
            (160.0..170.0).contains(&w) && (-170.0..-160.0).contains(&e),
            "{w}..{e}"
        );
        assert!(
            (50.0..55.0).contains(&s) && (65.0..70.0).contains(&n),
            "{s}..{n}"
        );
        let [.., edges_e, _] = grid.geo_transform().bbox();
        assert!(edges_e > 190.0, "the edges run on to {edges_e}");
        // Its cell size, as the area query samples it, is the 20° it spans
        // over its 21 columns, not the 340° the other way round.
        let (lon_span, _) = ds_core::geo::crs84_bbox_spans(grid.lonlat_extent());
        assert!((20.0..40.0).contains(&lon_span), "{lon_span}");
    }

    /// Both WGS84 extents are snapshots taken by `GridInfo::new` (#881): the
    /// per-request metadata reads them without re-projecting the edges.
    #[test]
    fn extents_are_sampled_once_at_load() {
        // A projected grid, MEPS's tangent LCC on its sphere: both are the
        // rectangle's edge envelope.
        let lat = 63.3_f64.to_radians();
        let mut grid = GridInfo::new(
            100,
            120,
            GridArea {
                bottom_left: (9.0, 60.0),
                top_right: (20.0, 65.0),
                crs: Crs::LambertConformalConic {
                    lat1: lat,
                    lat2: lat,
                    lat0: lat,
                    lon0: 15.0_f64.to_radians(),
                    false_e: 0.0,
                    false_n: 0.0,
                    radius: Some(6_371_220.0),
                },
            },
        );
        let bbox = grid.transform.bbox_with_poles();
        assert_eq!(grid.bbox(), bbox);
        assert_eq!(grid.lonlat_extent(), bbox);
        // Shift the transform behind the snapshots' back: an accessor that
        // re-projected per call would follow it.
        grid.transform.origin_x += 100_000.0;
        assert_ne!(grid.transform.bbox_with_poles(), bbox);
        assert_eq!(grid.bbox(), bbox);
        assert_eq!(grid.lonlat_extent(), bbox);

        // A lat/lon grid stored north corner first, like the Kenya fixture:
        // the extent is its corner points, the bbox its cell edges half a
        // 0.5° cell further out.
        let grid = GridInfo::new(
            16,
            21,
            GridArea {
                bottom_left: (34.0, 4.75),
                top_right: (41.5, -5.25),
                crs: Crs::Wgs84,
            },
        );
        assert_eq!(grid.lonlat_extent(), [34.0, -5.25, 41.5, 4.75]);
        assert_eq!(grid.bbox(), [33.75, -5.5, 41.75, 5.0]);
    }

    /// The length check reads the handle the run was mapped from: a file
    /// as long as the mapping passes, a shorter one is `Shortened`, naming
    /// both lengths. The shorter file is a second file whose handle stands
    /// in for the mapped one: no test changes a mapped file.
    #[test]
    fn a_file_shorter_than_its_mapping_fails_the_length_check() {
        let qd = QueryData::open(&test_file()).unwrap();
        qd.check_length().expect("the fixture is whole");
        let mapped = std::fs::metadata(test_file()).unwrap().len();

        let short = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(short.path(), [0u8; 100]).unwrap();
        let qd = qd.reading_length_from(File::open(short.path()).unwrap());
        match qd.check_length() {
            Err(QueryDataError::Shortened {
                path,
                mapped: m,
                now,
            }) => {
                assert_eq!((path, m, now), (test_file(), mapped, 100));
            }
            other => panic!("expected Shortened, got {other:?}"),
        }
        assert!(qd.first_shortened());
        assert!(!qd.first_shortened(), "reported once per run");
    }

    /// A run is the version its path names while the size, mtime and inode
    /// are the ones it was mapped with; a copy of the same bytes is another
    /// file, and a run mapped without a file is no file's version.
    #[test]
    fn a_run_is_the_version_of_the_file_it_was_mapped_from() {
        let qd = QueryData::open(&test_file()).unwrap();
        assert!(qd.is_version(&std::fs::metadata(test_file()).unwrap()));

        let copy = tempfile::NamedTempFile::new().unwrap();
        std::fs::copy(test_file(), copy.path()).unwrap();
        assert!(!qd.is_version(&std::fs::metadata(copy.path()).unwrap()));

        assert!(!kenya_renamed(&[])
            .unwrap()
            .is_version(&std::fs::metadata(test_file()).unwrap()));
    }
}
