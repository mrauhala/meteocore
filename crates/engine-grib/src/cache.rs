//! LRU cache for decoded GRIB grid data.
//!
//! Caches decoded f32 arrays keyed by (grib_url, offset) to avoid
//! repeated byte-range fetches and GRIB decoding.

use std::sync::Arc;

use ds_cache::{ByteBoundedCache, Joined};
use ds_core::map_engine::OutputCrs;

pub(crate) fn longitude_wrap_columns(ni: usize, lon_inc: f64) -> Option<f64> {
    let cols_per_360 = snap_to_node(360.0 / lon_inc);
    ((ni as f64) >= cols_per_360 - 0.5).then_some(cols_per_360)
}

/// How far a grid position may lie from a whole number and still name that
/// node: f64 rounding, never a real offset, which is a millimetre even on a
/// 0.01° grid. A bbox edge on a node of a 0.1° grid comes out as a position
/// like (−179.9 − 180) / 0.1 = −3598.9999999999995 (#1342).
const NODE_TOLERANCE: f64 = 1e-6;

/// A fractional grid `position` moved onto the node it names when it lies
/// within [`NODE_TOLERANCE`] of one, so `floor`/`ceil` of a bbox edge on a
/// node keep that node rather than step one cell past it.
fn snap_to_node(position: f64) -> f64 {
    let node = position.round();
    if (position - node).abs() <= NODE_TOLERANCE {
        node
    } else {
        position
    }
}

/// The coordinate of node `index` from `first` by `inc`, in degrees,
/// without f64 noise: on a grid of whole microdegrees, Section 3's default
/// unit, the f64 nearest that microdegree, so 180 − 1601 × 0.1 is 19.9 and
/// not 19.900000000000006 (#1342). A coordinate more than a nanodegree
/// from a whole microdegree (a grid in basic-angle units) is left as is.
fn node_coordinate(first: f64, index: f64, inc: f64) -> f64 {
    let degrees = first + index * inc;
    let micro = degrees * 1e6;
    let whole = micro.round();
    if (micro - whole).abs() <= 1e-3 {
        // `+ 0.0` turns a −0.0 node (0° as 359.9 − 3599 × 0.1) into 0.
        whole / 1e6 + 0.0
    } else {
        degrees
    }
}

/// Cache key: identifies a specific GRIB message.
/// Uses `Arc<str>` instead of `String` for a smaller allocation (no capacity field).
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct GridKey {
    /// URL or path to the GRIB file.
    url: Arc<str>,
    /// Byte offset of the message within the file.
    offset: u64,
}

/// Weight function: count the byte size of each cached grid.
fn weigh_grid(key: &GridKey, val: &Arc<DecodedGrid>) -> u64 {
    entry_weight(val.size_bytes(), key.url.len())
}

/// A cached grid's weight: its `grid_bytes` ([`DecodedGrid::size_bytes`])
/// plus the key, its Arc header and a small cache-node allowance.
fn entry_weight(grid_bytes: usize, url_len: usize) -> u64 {
    (grid_bytes + size_of::<GridKey>() + url_len + 2 * size_of::<usize>() + 64) as u64
}

/// The URL length [`GridCache::holds`] assumes for a field it has not read:
/// a long object key. Only small grids notice it.
pub(crate) const URL_ALLOWANCE: usize = 128;

/// The nodes of the largest grid a source decodes, a 0.1° global field,
/// which the caches' cold rings are sized to hold (#1332). A cache is built
/// before the first decode tells its source's geometry.
pub(crate) const LARGEST_GRID_NODES: u64 = 3600 * 1801;

/// A decoded grid with its metadata.
#[derive(Debug, Clone)]
pub struct DecodedGrid {
    /// Number of points along the longitude axis.
    pub ni: usize,
    /// Number of points along the latitude axis.
    pub nj: usize,
    /// First longitude (westernmost).
    pub lon_first: f64,
    /// First latitude (northernmost, typically 90.0).
    pub lat_first: f64,
    /// Longitude increment (positive eastward).
    pub lon_inc: f64,
    /// Latitude increment (positive northward, but stored negative for N→S grids).
    pub lat_inc: f64,
    /// Decoder-native values in row-major order (north to south, west to east).
    /// Widen only sampled values; interpolation and EDR outputs stay f64, map
    /// tiles store the f64 result narrowed back to f32 (#475).
    pub values: Arc<Vec<f32>>,
    /// WMO GRIB2 parameter identification triple `(discipline, category, number)`
    /// extracted from the decoded message. Used for unit resolution.
    pub triple: (u8, u8, u8),
    /// Originating centre ID from GRIB2 Section 1 (Common Code Table C-11).
    /// Used to resolve local parameter extensions (numbers 192-254).
    pub centre: u16,
    /// Type of first fixed surface from GRIB2 Code Table 4.5, e.g.
    /// 1 = ground or water surface, 100 = isobaric level,
    /// 101 = mean sea level, 103 = specified height above ground.
    /// 255 = missing / not set.
    pub first_surface_type: u8,
    /// Numeric value of the first fixed surface after scale_factor has been
    /// applied. `None` if not set (scale_factor == -127 or equivalent).
    /// Units depend on `first_surface_type` (see WMO Code Table 4.5):
    /// 100 → Pa, 103 → m, 107 → K, etc.
    pub first_surface_value: Option<f64>,
    /// Code Table 4.10 statistical process over the product's time interval
    /// (templates 4.8/4.11, one time range); `None` for an instantaneous
    /// product. An accumulated rate is an amount (#886).
    pub statistic: Option<u8>,
    /// Which way the message's vector components point: GRIB2 flag table
    /// 3.3 bit 5 of Section 3 (#897).
    pub uv_frame: ds_core::wind::VectorFrame,
}

/// Native grid selection without allocating its values. Area queries validate
/// the combined output/mask budget before extracting any field's subset.
pub(crate) struct GridSubset {
    pub x: Vec<f64>,
    pub y: Vec<f64>,
    /// `x` split where the axis may step past columns the bbox leaves out:
    /// the ones a regional grid stores a turn past the bbox, then the rest.
    /// Either may be empty.
    x_runs: [std::ops::Range<usize>; 2],
    cols: Vec<usize>,
    rows: std::ops::Range<usize>,
}

impl GridSubset {
    /// The runs of evenly spaced nodes along `x`: one, or two for a bbox
    /// that meets both ends of a regional grid across the antimeridian and
    /// not its middle.
    pub(crate) fn x_runs(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        self.x_runs.iter().filter(|run| !run.is_empty()).cloned()
    }
}

/// A regular latitude/longitude grid in storage order: rows run from
/// `lat_first` by `lat_inc` (negative north to south), columns east from
/// `lon_first`. A [`DecodedGrid`] samples its values on it, and a CCSDS
/// point read ([`crate::ccsds`], #1300) samples a field's packed values on
/// it without decoding the grid; both through [`Self::bilinear_at`] and
/// [`Bilinear::interpolate`], so the two cannot drift.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Lattice {
    pub ni: usize,
    pub nj: usize,
    pub lon_first: f64,
    pub lat_first: f64,
    pub lon_inc: f64,
    pub lat_inc: f64,
}

/// The four storage indices one bilinear sample reads and its weights, from
/// [`Lattice::bilinear_at`]. `nodes` is `[v00, v10, v01, v11]`: the node at
/// or west and north of the point, its eastern neighbour, the node below it
/// and that node's eastern neighbour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bilinear {
    pub nodes: [usize; 4],
    dx: f64,
    dy: f64,
}

impl Lattice {
    /// The column count of one full turn when this grid spans 360° (so a
    /// column index wraps), `None` for regional grids. The ONE home for
    /// the global-grid test and modulus: `wrap_col` (sampling) and
    /// `extract_bbox` (area queries) both use it, so they cannot disagree
    /// on which storage column a longitude names — including on grids that
    /// store a duplicate seam column (`ni == cols_per_360 + 1`), where a
    /// modulo-`ni` wrap would name the duplicate for some longitudes.
    pub(crate) fn wrap_modulus(&self) -> Option<f64> {
        longitude_wrap_columns(self.ni, self.lon_inc)
    }

    /// Wrap a fractional column into `[0, ni)` for (near-)global grids — a
    /// column outside the grid on a 360°-spanning grid names the same meridian
    /// one wrap away. Regional grids (span < 360°) don't wrap, so an
    /// out-of-range column stays out of range (genuine nodata).
    ///
    /// The wrap lives here (and is idempotent via `rem_euclid`) rather than in
    /// [`Self::lonlat_to_src_px`], so the lon→col mapping stays continuous for
    /// [`ProjectionGrid::build_2d`]'s node interpolation while
    /// [`DecodedGrid::nearest_value`] and [`Self::bilinear_at`] still resolve
    /// wrapped meridians.
    ///
    /// [`ProjectionGrid::build_2d`]: ds_core::resample::ProjectionGrid::build_2d
    pub(crate) fn wrap_col(&self, col_f: f64) -> f64 {
        if let Some(cols_per_360) = self.wrap_modulus() {
            col_f.rem_euclid(cols_per_360)
        } else {
            col_f
        }
    }

    /// Map (lon, lat) to fractional source-grid pixel `(col_f, row_f)` — the
    /// cheap affine inverse of the grid's regular lat/lon spacing.
    ///
    /// **No longitude wrap here.** The wrap is applied in [`Self::bilinear_at`]
    /// instead, so this mapping stays *continuous* in longitude. That matters
    /// because [`ProjectionGrid::build_2d`] bilinearly interpolates the `col_f`
    /// values between coarse nodes: if this wrapped, two adjacent nodes
    /// straddling `lon_first` (e.g. a projected viewport crossing Greenwich on a
    /// 0–360° global grid) would get `col_f` like 1428 and 12, and the midpoint
    /// would interpolate to ~720 — sampling ~180° away. No bounds/finiteness
    /// check: that is [`Self::bilinear_at`]'s job.
    ///
    /// [`ProjectionGrid::build_2d`]: ds_core::resample::ProjectionGrid::build_2d
    pub(crate) fn lonlat_to_src_px(&self, lon: f64, lat: f64) -> (f64, f64) {
        (
            (lon - self.lon_first) / self.lon_inc,
            (lat - self.lat_first) / self.lat_inc,
        )
    }

    /// `lon` moved by whole turns into the grid's own longitude frame,
    /// `[lon_first, lon_first + 360)`: the one home of that shift, for the
    /// EDR point readers ([`Self::bilinear`]) and the map sampler. A grid
    /// across the antimeridian stores its columns east of it past 180°,
    /// which EDR names by western longitudes, and a map viewport may reach
    /// past ±180° too: OGC API Maps unwraps a bbox crossing the
    /// antimeridian (#828), and WMS CRS:84 boxes can. On a regional grid,
    /// which [`Self::wrap_col`] leaves unwrapped, that meridian is one turn
    /// away: 185° is 175°W on a grid stored from 179.5°W, and 170°W is 190°
    /// on one stored from 160°E. A longitude west of `lon_first` lands a
    /// turn east, still off a regional grid. Global grids wrap in
    /// [`Self::wrap_col`] instead, and a longitude already in the frame is
    /// returned as is, so neither sample moves by a rounding error.
    /// Non-finite input stays non-finite.
    pub(crate) fn lon_in_frame(&self, lon: f64) -> f64 {
        if (self.lon_first..self.lon_first + 360.0).contains(&lon) || self.wrap_modulus().is_some()
        {
            return lon;
        }
        let from_first = lon - self.lon_first;
        let offset = from_first.rem_euclid(360.0);
        // A longitude a turn from the first node can round to a hair less
        // than the turn, which is that node and not the far end of the
        // frame. One a hair west of the node in its own turn stays off.
        if from_first.abs() > 180.0 && (360.0 - offset) / self.lon_inc <= NODE_TOLERANCE {
            return self.lon_first;
        }
        self.lon_first + offset
    }

    /// [`Self::lon_in_frame`] for a source column: moved by whole turns into
    /// `[0, one turn)` on a regional grid. A projected map's columns come
    /// from a periodic projection grid, in whichever turn the output
    /// inverse's longitudes put them.
    fn col_in_frame(&self, col_f: f64) -> f64 {
        let period = self.turn_columns();
        if (0.0..period).contains(&col_f) || self.wrap_modulus().is_some() {
            return col_f;
        }
        let col = col_f.rem_euclid(period);
        // As in `lon_in_frame`: a hair less than a turn is the first node,
        // named from another turn.
        if col_f.abs() > period / 2.0 && period - col <= NODE_TOLERANCE {
            return 0.0;
        }
        col
    }

    /// The columns in one full turn at this grid's spacing, whether or not
    /// it has that many.
    fn turn_columns(&self) -> f64 {
        snap_to_node(360.0 / self.lon_inc)
    }

    /// The bilinear neighbours of (lon, lat), `lon` in any turn:
    /// [`Self::bilinear_at`] its pixel in the grid's frame.
    pub(crate) fn bilinear(&self, lon: f64, lat: f64) -> Option<Bilinear> {
        let (col_f, row_f) = self.lonlat_to_src_px(self.lon_in_frame(lon), lat);
        self.bilinear_at(col_f, row_f)
    }

    /// The nodes and weights of a bilinear sample at fractional source pixel
    /// `(col_f, row_f)`.
    ///
    /// Returns `None` (transparent) for non-finite inputs or points outside the
    /// grid. Non-finite is the out-of-domain projected pixel case (`project_node`
    /// → NaN): it must be rejected up front because `NaN` comparisons are false
    /// and `NaN as isize` saturates to 0, so the bounds guard would otherwise
    /// pass and return grid-origin data rendered as a colour.
    pub(crate) fn bilinear_at(&self, col_f: f64, row_f: f64) -> Option<Bilinear> {
        if !col_f.is_finite() || !row_f.is_finite() {
            return None;
        }
        // Apply the deferred ±360° longitude wrap here (once, idempotently —
        // replacing the old sequential-`if` that could double-adjust).
        let col_f = self.wrap_col(col_f);
        let col = col_f.floor() as isize;
        let row = row_f.floor() as isize;
        if col < 0 || col >= self.ni as isize || row < 0 || row >= self.nj as isize {
            return None;
        }
        let (col, row) = (col as usize, row as usize);
        let dx = col_f - col as f64;
        let dy = row_f - row as f64;

        // Global longitude is cyclic, including grids with a duplicate seam
        // column. Only a regional grid clamps its right neighbor.
        let col1 = match self.wrap_modulus() {
            Some(period) if col + 1 >= self.ni || (col + 1) as f64 >= period => 0,
            _ => (col + 1).min(self.ni - 1),
        };
        let row1 = (row + 1).min(self.nj - 1);
        Some(Bilinear {
            nodes: [
                row * self.ni + col,
                row * self.ni + col1,
                row1 * self.ni + col,
                row1 * self.ni + col1,
            ],
            dx,
            dy,
        })
    }
}

impl Bilinear {
    /// The same sample over other storage: `nodes` replaced by `node(n)`,
    /// such as positions in a compact array of just the nodes a query reads.
    pub(crate) fn map_nodes(self, node: impl FnMut(usize) -> usize) -> Self {
        Self {
            nodes: self.nodes.map(node),
            ..self
        }
    }

    /// Interpolate the node values `value(node)` returns, already widened
    /// from the decoder's `f32`: converting BEFORE arithmetic preserves the
    /// original f64 interpolation exactly, including values between the
    /// decoder's representable nodes.
    pub(crate) fn interpolate(&self, value: impl Fn(usize) -> f64) -> Option<f64> {
        let [v00, v10, v01, v11] = self.nodes.map(value);
        let (dx, dy) = (self.dx, self.dy);

        // Skip interpolation if any neighbor is NaN
        if v00.is_nan() || v10.is_nan() || v01.is_nan() || v11.is_nan() {
            // Fall back to the nearest non-NaN of the four neighbours (not just
            // v00 — otherwise a NaN at v00 with valid v10/v01/v11 would widen the
            // nodata hole by one source pixel).
            return [v00, v10, v01, v11].into_iter().find(|v| !v.is_nan());
        }

        let val = v00 * (1.0 - dx) * (1.0 - dy)
            + v10 * dx * (1.0 - dy)
            + v01 * (1.0 - dx) * dy
            + v11 * dx * dy;
        Some(val)
    }
}

impl DecodedGrid {
    /// Memory size estimate in bytes.
    fn size_bytes(&self) -> usize {
        // Both the grid and its Vec are Arc allocations. Count capacity rather
        // than length so a decoder's allocation slack stays inside the budget.
        Self::size_for(self.values.capacity())
    }

    /// [`Self::size_bytes`] of a grid holding `values` values.
    fn size_for(values: usize) -> usize {
        values.saturating_mul(size_of::<f32>())
            + size_of::<Self>()
            + size_of::<Vec<f32>>()
            + 4 * size_of::<usize>()
    }

    /// Get the value at the grid point nearest to (lon, lat).
    /// Returns None if the point is outside the grid (or non-finite).
    pub fn nearest_value(&self, lon: f64, lat: f64) -> Option<f64> {
        let (col_f, row_f) = self.lonlat_to_src_px(self.lon_in_frame(lon), lat);
        if !col_f.is_finite() || !row_f.is_finite() {
            return None;
        }
        let col = self.wrap_col(col_f).floor() as isize;
        let row = row_f.floor() as isize;
        if col < 0 || col >= self.ni as isize || row < 0 || row >= self.nj as isize {
            return None;
        }
        Some(f64::from(
            self.values[row as usize * self.ni + col as usize],
        ))
    }

    /// The grid's regular lat/lon geometry, for the sampling helpers shared
    /// with the CCSDS point path (#1300).
    pub(crate) fn lattice(&self) -> Lattice {
        Lattice {
            ni: self.ni,
            nj: self.nj,
            lon_first: self.lon_first,
            lat_first: self.lat_first,
            lon_inc: self.lon_inc,
            lat_inc: self.lat_inc,
        }
    }

    /// [`Lattice::wrap_modulus`].
    fn wrap_modulus(&self) -> Option<f64> {
        self.lattice().wrap_modulus()
    }

    /// [`Lattice::wrap_col`].
    fn wrap_col(&self, col_f: f64) -> f64 {
        self.lattice().wrap_col(col_f)
    }

    /// [`Lattice::lon_in_frame`].
    fn lon_in_frame(&self, lon: f64) -> f64 {
        self.lattice().lon_in_frame(lon)
    }

    /// Bilinear interpolation at (lon, lat).
    /// Interpolates between the 4 surrounding grid points.
    /// Returns None if the point is outside the grid.
    pub fn bilinear_value(&self, lon: f64, lat: f64) -> Option<f64> {
        self.lattice()
            .bilinear(lon, lat)?
            .interpolate(|node| f64::from(self.values[node]))
    }

    /// [`Lattice::lonlat_to_src_px`].
    fn lonlat_to_src_px(&self, lon: f64, lat: f64) -> (f64, f64) {
        self.lattice().lonlat_to_src_px(lon, lat)
    }

    /// Bilinearly sample the grid at fractional source pixel `(col_f, row_f)`:
    /// [`Lattice::bilinear_at`]'s neighbours, [`Bilinear::interpolate`]d over
    /// the decoded values. `None` (transparent) off the grid or for
    /// non-finite input.
    fn bilinear_at(&self, col_f: f64, row_f: f64) -> Option<f64> {
        self.lattice()
            .bilinear_at(col_f, row_f)?
            .interpolate(|node| f64::from(self.values[node]))
    }

    /// Whether `(lon, lat)`, `lon` in any turn, is in the native cell of a
    /// node: within half a spacing of it, as an area masks its nodes.
    pub(crate) fn holds_cell(&self, lon: f64, lat: f64) -> bool {
        let column = (lon - self.lon_first + self.lon_inc / 2.0).rem_euclid(360.0) / self.lon_inc;
        let row = (lat - self.lat_first) / self.lat_inc + 0.5;
        column <= self.ni as f64 && (0.0..=self.nj as f64).contains(&row)
    }

    /// Extract a grid subset for the given bbox [west, south, east, north].
    /// Returns (x_coords, y_coords, values) for a Grid domain.
    #[allow(clippy::type_complexity)]
    pub fn extract_bbox(&self, bbox: [f64; 4]) -> Option<(Vec<f64>, Vec<f64>, Vec<Option<f64>>)> {
        let subset = self.bbox_subset(bbox)?;
        let values = self.subset_values(&subset);
        Some((subset.x, subset.y, values))
    }

    /// The nodes enclosing `bbox`, longitudes ascending in the requester's
    /// frame. On a regional grid stored across the antimeridian they are
    /// the bbox's own turn and the one after it, each column once: a bbox
    /// wholly east of 180° finds its cells. One around the world takes the
    /// grid whole, in its own order and longitudes (160…200), so the axis
    /// ascends by the grid's spacing: in the requester's, −179…−160 and then
    /// 160…180, it would step over the part of the world the grid lacks. A
    /// bbox that meets both ends of the grid and not its middle has two
    /// sides in any order and keeps the requester's longitudes
    /// ([`GridSubset::x_runs`]).
    pub(crate) fn bbox_subset(&self, bbox: [f64; 4]) -> Option<GridSubset> {
        let [west, south, east, north] = bbox;
        if self.ni == 0 || self.nj == 0 || self.lon_inc <= 0.0 || self.lat_inc == 0.0 {
            return None;
        }
        // An inverted bbox is a caller error (400 upstream), not a
        // one-cell slice; this engine has never served antimeridian-
        // crossing (`west > east`) boxes and still does not.
        if !(west <= east && south <= north) {
            return None;
        }

        // Column range in grid units, relative to `lon_first`. On a
        // 360°-spanning grid the bbox may sit a whole turn away from
        // `lon_first` (ECMWF open data starts at 180°, a Finnish bbox at
        // 24° is at column −624): shift the range by whole turns so it
        // starts inside the grid, then walk columns modulo one turn — the same
        // wrap `wrap_col` applies on the sampling path (#663). Every cast
        // happens AFTER clamping; a negative `isize as usize` once turned a
        // Finnish bbox into a ~1.8e19-element allocation and a 502.
        let wrap = self.wrap_modulus();
        let mut c0 = snap_to_node((west - self.lon_first) / self.lon_inc).floor();
        let mut c1 = snap_to_node((east - self.lon_first) / self.lon_inc).ceil();
        if !(c0.is_finite() && c1.is_finite()) {
            return None;
        }
        // Both ends inclusive: a bbox edge exactly on a node keeps that
        // node, and a bbox narrower than one cell still returns the cell it
        // sits in.
        if c1 < c0 {
            c1 = c0;
        }
        // `cols` are storage columns (wrapped on a global grid); `positions`
        // are the same columns as unwrapped offsets from `lon_first`, which
        // is what the longitude axis is computed from — on a global grid a
        // wrapped column has lost its turn count, on a regional grid a
        // clamped column is not the unclamped `c0`. `turned` counts the
        // leading columns a regional grid stores a turn past the bbox.
        let mut column_shift = 0.0;
        let mut turned = 0;
        let (cols, positions): (Vec<usize>, Vec<f64>) = if let Some(cols_per_360) = wrap {
            let shift = c0.rem_euclid(cols_per_360) - c0;
            column_shift = shift;
            c0 += shift;
            c1 += shift;
            // Cap at one full turn (in f64, BEFORE the cast — an unbounded
            // `coords=` can make `c1 - c0` astronomically large) so a ±180°
            // bbox is the whole grid once. Wrap with the sampler's modulus,
            // not `ni`, so a duplicate seam column is never named twice.
            let n = (c1 - c0 + 1.0).min(cols_per_360) as usize;
            (0..n)
                .map(|k| {
                    let pos = c0 + k as f64;
                    (
                        (pos.rem_euclid(cols_per_360) as usize).min(self.ni - 1),
                        pos,
                    )
                })
                .unzip()
        } else {
            let clamped = |c0: f64, c1: f64| {
                let start = c0.max(0.0).min(self.ni as f64) as usize;
                let end = (c1 + 1.0).max(0.0).min(self.ni as f64) as usize;
                start..end
            };
            let mut own = clamped(c0, c1);
            // The columns from 180° on hold the western longitudes a bbox
            // names them by (its edges are within ±180°), a turn away.
            let column = |lon: f64| snap_to_node((lon - self.lon_first) / self.lon_inc);
            let mut east = if column(180.0) <= (self.ni - 1) as f64 {
                clamped(column(west + 360.0).floor(), column(east + 360.0).ceil())
            } else {
                0..0
            };
            // Both sides, and no column missing between them: one run.
            if !own.is_empty() && east.start <= own.end && east.end > own.end {
                own.end = east.end;
                east = 0..0;
            }
            let cols: Vec<usize> = east.filter(|c| !own.contains(c)).collect();
            turned = cols.len();
            cols.into_iter().chain(own).map(|c| (c, c as f64)).unzip()
        };

        // Row range (lat_inc is negative for N→S grids), clamped before cast.
        let row = |lat: f64| snap_to_node((lat - self.lat_first) / self.lat_inc);
        let (r0, r1) = if self.lat_inc < 0.0 {
            (row(north).floor(), row(south).ceil())
        } else {
            (row(south).floor(), row(north).ceil())
        };
        if !(r0.is_finite() && r1.is_finite()) {
            return None;
        }
        let row_start = r0.max(0.0).min(self.nj as f64) as usize;
        let row_end = (r1 + 1.0).max(0.0).min(self.nj as f64) as usize;

        if cols.is_empty() || row_start >= row_end {
            return None;
        }

        // Undo the SAME whole-turn shift for every coordinate. The first
        // node may lie just west of an unaligned bbox edge; wrapping it
        // independently would move it 360° ahead of the remaining axis.
        let x_coords: Vec<f64> = positions
            .iter()
            .enumerate()
            .map(|(i, &pos)| {
                let first = if i < turned {
                    self.lon_first - 360.0
                } else {
                    self.lon_first
                };
                node_coordinate(first, pos - column_shift, self.lon_inc)
            })
            .collect();

        let ny = row_end - row_start;
        let mut y_coords = Vec::with_capacity(ny);
        for r in row_start..row_end {
            y_coords.push(node_coordinate(self.lat_first, r as f64, self.lat_inc));
        }
        // y_coords should be in ascending order for CoverageJSON
        if self.lat_inc < 0.0 {
            y_coords.reverse();
        }

        Some(GridSubset {
            x_runs: [0..turned, turned..x_coords.len()],
            x: x_coords,
            y: y_coords,
            cols,
            rows: row_start..row_end,
        })
    }

    pub(crate) fn subset_values(&self, subset: &GridSubset) -> Vec<Option<f64>> {
        let mut values = Vec::with_capacity(subset.cols.len() * subset.rows.len());
        // Output in y-ascending order (south to north)
        let row_iter: Box<dyn Iterator<Item = usize>> = if self.lat_inc < 0.0 {
            Box::new(subset.rows.clone().rev())
        } else {
            Box::new(subset.rows.clone())
        };
        for r in row_iter {
            for &c in &subset.cols {
                values.push(Some(f64::from(self.values[r * self.ni + c])));
            }
        }

        values
    }

    /// Values of the subset at `(ys[j], xs[i])`, indices into its ascending
    /// `y`/`x` axes, row-major `[y][x]` — the nearest-neighbour resampling of
    /// a cube query (#925); identity maps reproduce [`Self::subset_values`].
    /// Reads the decoded grid in place, so a resampled request never
    /// allocates the native subset. `None` indices and NaN are missing.
    pub(crate) fn sample_subset(
        &self,
        subset: &GridSubset,
        ys: &[Option<usize>],
        xs: &[Option<usize>],
    ) -> Vec<Option<f64>> {
        let mut values = Vec::with_capacity(ys.len() * xs.len());
        for iy in ys {
            // Storage rows run north to south when `lat_inc < 0`; the axis
            // (like `subset_values`) ascends south to north.
            let row = iy.filter(|&iy| iy < subset.rows.len()).map(|iy| {
                if self.lat_inc < 0.0 {
                    subset.rows.end - 1 - iy
                } else {
                    subset.rows.start + iy
                }
            });
            for ix in xs {
                let column = ix.and_then(|ix| subset.cols.get(ix));
                values.push(match (row, column) {
                    (Some(row), Some(&column)) => {
                        Some(f64::from(self.values[row * self.ni + column])).filter(|v| !v.is_nan())
                    }
                    _ => None,
                });
            }
        }
        values
    }

    /// Resample grid to output dimensions for map rendering.
    ///
    /// `bbox` is the WGS84 bounding box `[west, south, east, north]`. Each output
    /// pixel's lon/lat comes from the shared [`OutputCrs::project_node`], so the
    /// output axes follow the requested CRS.
    ///
    /// - `Wgs84` / `WebMercator`: a pixel's longitude depends only on its
    ///   column and its latitude only on its row, so the output column's
    ///   source column and the output row's source row are mapped once each,
    ///   never per pixel (#1331), and every pixel is sampled exactly where
    ///   they cross. This path also keeps the ±360° longitude wrap that a
    ///   global grid needs for viewports crossing the antimeridian.
    /// - `Projected` (EPSG:3067/3035): `project_node` runs `Crs::inverse` per
    ///   node — so map output→source through a [`ProjectionGrid`] (coarse
    ///   grid + bilinear) rather than per pixel, per the CLAUDE.md "never project
    ///   per output pixel" rule (matches engine-geotiff/odim-COMP). It takes
    ///   the column period of any grid, global or not, so cells across the
    ///   output inverse's longitude cut or around a pole — both inside any
    ///   projected view of the Arctic — stay registered (#323), and a
    ///   regional grid's columns are found in whichever turn the inverse's
    ///   longitudes put them ([`Lattice::col_in_frame`]).
    ///
    /// This is not the shared [`SourceGrid`] sampler, which would change
    /// pixels (#1172): it maps EPSG:3857 through a projection grid, not
    /// exactly per pixel; it draws a regional grid half a cell past its
    /// first node and row, where this draws nothing; it reads the nearest
    /// cell where a neighbour is NaN, where this reads the first valid
    /// corner; and it narrows before [`Self::resample_f32`]'s display
    /// conversion could run. `cache/sampler_tests.rs` pins the two equal
    /// where they agree: a global grid on CRS84 and projected output.
    ///
    /// [`ProjectionGrid`]: ds_core::resample::ProjectionGrid
    /// [`SourceGrid`]: ds_core::resample::SourceGrid
    pub fn resample(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        output_crs: &OutputCrs,
    ) -> Vec<Option<f64>> {
        let mut out = Vec::with_capacity(width as usize * height as usize);
        self.resample_each(bbox, width, height, output_crs, |v| out.push(v));
        out
    }

    /// The map-tile form of [`Self::resample`] (#475): the same f64 samples,
    /// passed through `convert` (the display-unit conversion) and narrowed
    /// to `f32`, nodata as NaN — the `RasterValues::F32` layout, 4 bytes per
    /// pixel instead of the 16 of a boxed `Option<f64>`. Each value is
    /// exactly `convert(sample) as f32`: interpolation and conversion stay
    /// f64, only the stored result is narrowed.
    pub fn resample_f32(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        output_crs: &OutputCrs,
        convert: impl Fn(f64) -> f64,
    ) -> Vec<f32> {
        let mut out = Vec::with_capacity(width as usize * height as usize);
        self.resample_each(bbox, width, height, output_crs, |v| {
            out.push(v.map_or(f32::NAN, |raw| convert(raw) as f32));
        });
        out
    }

    /// Walk the output pixels in row-major order, emitting each resampled
    /// value — the one sampling implementation behind both collectors.
    fn resample_each(
        &self,
        bbox: [f64; 4],
        width: u32,
        height: u32,
        output_crs: &OutputCrs,
        mut emit: impl FnMut(Option<f64>),
    ) {
        let w = width as usize;
        let h = height as usize;

        match output_crs {
            OutputCrs::Projected { .. } => {
                let lattice = self.lattice();
                let grid = ds_core::resample::ProjectionGrid::build_2d_periodic(
                    width,
                    height,
                    self.ni as u32,
                    self.nj as u32,
                    Some(lattice.turn_columns()),
                    |fx, fy| output_crs.project_node(bbox, fx, fy),
                    |lon, lat| self.lonlat_to_src_px(lon, lat),
                );
                for oy in 0..height {
                    for ox in 0..width {
                        let (col_f, row_f) = grid.sample(ox, oy);
                        emit(self.bilinear_at(lattice.col_in_frame(col_f), row_f));
                    }
                }
            }
            OutputCrs::Wgs84 | OutputCrs::WebMercator => {
                // Separable (#1331): `project_node` spreads `fx` over the
                // bbox's longitudes and `fy` over its latitudes (or Mercator
                // northings), and `lonlat_to_src_px` maps a longitude to a
                // source column and a latitude to a source row, each axis
                // alone. So a column's source column and a row's source row
                // are computed once, by the expressions a per-pixel walk
                // evaluates on the same inputs: its bits
                // (`cache/sampler_tests.rs`) without its EPSG:3857
                // transcendentals at every pixel.
                let cols: Vec<f64> = (0..w)
                    .map(|col| {
                        let fx = (col as f64 + 0.5) / w as f64;
                        let lon = self.lon_in_frame(output_crs.project_node(bbox, fx, 0.5).0);
                        self.lonlat_to_src_px(lon, 0.0).0
                    })
                    .collect();
                for row in 0..h {
                    let fy = (row as f64 + 0.5) / h as f64;
                    let lat = output_crs.project_node(bbox, 0.5, fy).1;
                    let row_f = self.lonlat_to_src_px(0.0, lat).1;
                    for &col_f in &cols {
                        emit(self.bilinear_at(col_f, row_f));
                    }
                }
            }
        }
    }
}

/// LRU cache for decoded grids, weighted by byte size.
pub struct GridCache {
    cache: ByteBoundedCache<GridKey, Arc<DecodedGrid>>,
}

/// The least capacity in whole MiB a one-shard cache built with a hot
/// share holding an entry of `largest` takes in place, `in_place` its own
/// check: its capacity when it cannot shrink at all (#1312).
pub(crate) fn least_holding<K: Eq + std::hash::Hash, V: Clone>(
    cache: &ByteBoundedCache<K, V>,
    largest: u64,
    in_place: impl Fn(u64) -> bool,
) -> u64 {
    let capacity = cache.capacity_bytes();
    let floor = ds_cache::holding_floor(cache.hot_allocation(), largest)
        .max(cache.least_capacity())
        .div_ceil(ds_cache::MIB)
        .saturating_mul(ds_cache::MIB);
    if floor < capacity && in_place(floor) {
        floor
    } else {
        capacity
    }
}

impl GridCache {
    /// Create a new grid cache with the given size limit in MB.
    /// Returns None if size_mb is 0 (cache disabled).
    pub fn new(size_mb: u64) -> Option<Self> {
        (size_mb > 0).then(|| Self::with_capacity_bytes(size_mb.saturating_mul(ds_cache::MIB)))
    }

    /// Get a cached grid, or None if not cached.
    pub fn get(&self, url: &str, offset: u64) -> Option<Arc<DecodedGrid>> {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.get(&key)
    }

    /// A resident grid, without counting a hit or a miss: a lookup that
    /// may load no grid at all, as a CCSDS point read (#1300), which counts
    /// [`Self::record_hit`] when it finds one and [`Self::record_miss`] only
    /// when it decodes the field in full.
    pub(crate) fn get_untracked(&self, url: &str, offset: u64) -> Option<Arc<DecodedGrid>> {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.get_untracked(&key)
    }

    /// Whether the grid of the message at `url`, `offset` is resident,
    /// without touching its recency or a counter: the map read-ahead
    /// (#1335) fetches no message whose grid a map would find here.
    pub(crate) fn contains(&self, url: &str, offset: u64) -> bool {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.contains_key(&key)
    }

    /// Count one hit, for [`Self::get_untracked`] callers.
    pub(crate) fn record_hit(&self) {
        self.cache.record_hit();
    }

    /// Count one miss of the message at `url`, `offset`, for
    /// [`Self::get_untracked`] callers.
    pub(crate) fn record_miss(&self, url: &str, offset: u64) {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.record_miss_for(&key);
    }

    /// Count one read around the cache, for [`Self::get_untracked`]
    /// callers whose read keeps no grid: neither a hit nor a miss (#1308).
    pub(crate) fn record_bypass(&self) {
        self.cache.record_bypass();
    }

    /// A cache of `bytes`. [`Self::new`] counts whole MiB, and tests size it
    /// for windows of tiny synthetic grids.
    ///
    /// Estimate: each grid is ~4 MiB (1440*721*4 bytes). One shard:
    /// [`Self::holds`] plans which windows stay resident, and a sharded
    /// budget would evict fields of a window that fits the total. A hot
    /// share whose cold ring holds a 0.1° field ([`LARGEST_GRID_NODES`]):
    /// a meta-tiled map frame reads its field once per covering tile, and
    /// at `quick_cache`'s default a fill that size, once the hot ring is
    /// full, evicted itself before the next tile read it (#1332). A ghost
    /// ring: whether a larger cache would keep an animation's fields is
    /// what its size is set from (#1308).
    pub(crate) fn with_capacity_bytes(bytes: u64) -> Self {
        let largest = Self::estimated_weight(LARGEST_GRID_NODES);
        Self {
            cache: ByteBoundedCache::new_single_shard_with_hot_allocation(
                bytes,
                4 * ds_cache::MIB,
                weigh_grid,
                ds_cache::hot_allocation_holding(bytes, largest),
            )
            .with_ghosts(),
        }
    }

    /// Whether [`Self::resize`] to `bytes` leaves the cache a cache built
    /// at that size would be (#1311): one shard, and a hot share that
    /// keeps a 0.1° fill (#1332). The share stays what the cache was built
    /// with; a shrink below that size, or a growth from one too small to
    /// hold a fill, would leave the cold ring without room for one.
    pub(crate) fn resizes_in_place_to(&self, bytes: u64) -> bool {
        let largest = Self::estimated_weight(LARGEST_GRID_NODES);
        let hot = self.cache.hot_allocation();
        let fresh = ds_cache::hot_allocation_holding(bytes, largest);
        self.cache.resizes_in_place_to(bytes)
            && ((fresh - hot).abs() < 1e-6 || ds_cache::holding_keeps(hot, bytes, largest))
    }

    /// Resize to `bytes` in place, keeping the grids that fit (#1311). See
    /// [`Self::resizes_in_place_to`].
    pub(crate) fn resize(&self, bytes: u64) {
        self.cache.set_capacity(bytes);
    }

    /// The least size [`Self::resize`] can take the cache to in place now
    /// (#1312): where its hot share, kept from its build, still holds a
    /// 0.1° fill ([`ds_cache::holding_floor`]), in whole MiB. Its capacity
    /// when it cannot shrink at all.
    pub(crate) fn least_capacity(&self) -> u64 {
        let largest = Self::estimated_weight(LARGEST_GRID_NODES);
        least_holding(&self.cache, largest, |bytes| {
            self.resizes_in_place_to(bytes)
        })
    }

    /// Drop every grid, keeping the capacity ([`ByteBoundedCache::clear`]).
    pub(crate) fn clear(&self) {
        self.cache.clear();
    }

    /// Whether `fields` decoded grids of `nodes` values each fit this
    /// cache's budget together (#1297): their estimated weight, as
    /// [`weigh_grid`] would count each, against the budget of the one shard
    /// they share (the whole capacity: the cache is never sharded).
    /// A query whose fields do not fit reads them with [`Self::get_or_join`]
    /// instead of filling the cache, which would evict them, and every grid
    /// a map keeps there, before the query could reuse any of them.
    pub(crate) fn holds(&self, fields: usize, nodes: u64) -> bool {
        (fields as u64).saturating_mul(Self::estimated_weight(nodes))
            <= self.cache.shard_capacity_bytes()
    }

    /// The weight [`weigh_grid`] gives a decoded grid of `nodes` values
    /// whose key is [`URL_ALLOWANCE`] long.
    pub(crate) fn estimated_weight(nodes: u64) -> u64 {
        let values = usize::try_from(nodes).unwrap_or(usize::MAX);
        entry_weight(DecodedGrid::size_for(values), URL_ALLOWANCE)
    }

    /// A resident grid, or the grid another caller's fill of the same
    /// message produces, waiting up to `timeout` (`None`: as long as it
    /// takes); never claims or inserts one. [`Joined::Absent`] leaves the
    /// read to the caller, who does not offer its grid to the cache, and
    /// counts a bypass, not a miss: a one-pass read stays out of the map
    /// workload's hit ratio (#1308).
    pub(crate) fn get_or_join(
        &self,
        url: &str,
        offset: u64,
        timeout: Option<std::time::Duration>,
    ) -> Joined<Arc<DecodedGrid>> {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.get_or_join(&key, timeout)
    }

    /// Share one fetch/decode among concurrent requests for the same message.
    /// Failed fills remain retryable.
    pub fn get_or_insert_with<E>(
        &self,
        url: &str,
        offset: u64,
        load: impl FnOnce() -> Result<Arc<DecodedGrid>, E>,
    ) -> Result<Arc<DecodedGrid>, E> {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.get_or_insert_with(&key, load)
    }

    /// [`Self::get_or_insert_with`] for a reader with a deadline (#1399):
    /// another reader's fill of the message is waited on until `deadline`,
    /// then `expired()`, and that fill lands for the readers after it. No
    /// fill starts past the deadline. `None` waits as long as the fill
    /// takes ([`ByteBoundedCache::get_or_insert_with_until`]).
    pub fn get_or_insert_until<E>(
        &self,
        url: &str,
        offset: u64,
        deadline: Option<std::time::Instant>,
        load: impl FnOnce() -> Result<Arc<DecodedGrid>, E>,
        expired: impl FnOnce() -> E,
    ) -> Result<Arc<DecodedGrid>, E> {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache
            .get_or_insert_with_until(&key, deadline, load, expired)
    }

    /// Insert a decoded grid into the cache.
    pub fn insert(&self, url: &str, offset: u64, grid: Arc<DecodedGrid>) {
        let key = GridKey {
            url: Arc::from(url),
            offset,
        };
        self.cache.insert(key, grid);
    }

    /// Return (hits, misses) counters.
    pub fn stats(&self) -> (u64, u64) {
        self.cache.stats()
    }

    /// Current weight (bytes used) of the cache.
    pub fn weight(&self) -> u64 {
        self.cache.weight()
    }

    /// Maximum weight (bytes) the cache will hold.
    pub fn capacity(&self) -> u64 {
        self.cache.capacity_bytes()
    }

    /// Number of entries currently in the cache.
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Whether the cache is currently empty.
    pub fn is_empty(&self) -> bool {
        self.cache.len() == 0
    }

    /// Snapshot for `/metrics` and the memory plan.
    pub fn metrics(&self) -> ds_cache::CacheMetrics {
        self.cache.metrics()
    }
}

#[cfg(test)]
mod sampler_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// `holds` plans which windows stay resident (#1297), so the grid cache
    /// is one shard: its whole budget holds a window `holds` admits. At
    /// 256 MiB a sharded cache was two 128 MiB halves, each holding five
    /// 0.1° fields, while `holds` admitted ten.
    #[test]
    fn grid_cache_is_one_shard_so_admitted_windows_stay_resident() {
        let cache = GridCache::new(256).unwrap();
        assert_eq!(
            cache.cache.shard_capacity_bytes(),
            cache.cache.capacity_bytes()
        );
        let nodes = LARGEST_GRID_NODES;
        assert!(cache.holds(10, nodes));
        assert!(!cache.holds(11, nodes));
    }

    /// Whether the grid of `url`, `offset` is resident, without marking it
    /// read.
    fn resident(cache: &GridCache, url: &str, offset: u64) -> bool {
        cache.cache.contains_key(&GridKey {
            url: Arc::from(url),
            offset,
        })
    }

    /// `frames` frames of a map loop over fields of `ni` × `nj` nodes, each
    /// frame's field looked up once per covering meta-tile, as WMS reads
    /// it. Asserts each new field is resident after the lookup that
    /// decoded it; returns the decodes.
    fn map_loop(cache: &GridCache, ni: usize, nj: usize, frames: u64, tiles: u32) -> usize {
        // One allocation shared by every field: the cache weighs capacity.
        let values = Arc::new(vec![0.0_f32; ni * nj]);
        let mut decodes = 0;
        for frame in 0..frames {
            for _ in 0..tiles {
                cache
                    .get_or_insert_with("field", frame, || {
                        decodes += 1;
                        Ok::<_, ()>(Arc::new(DecodedGrid {
                            ni,
                            nj,
                            values: values.clone(),
                            ..grid_2x2()
                        }))
                    })
                    .unwrap();
                assert!(resident(cache, "field", frame), "frame {frame}");
            }
        }
        decodes
    }

    /// #1332: a full 256 MiB grid cache keeps a 0.1° field from the lookup
    /// that decoded it to the next. Its hot ring holds ten such fields;
    /// at `quick_cache`'s default share the cold ring then had 8.7 MiB, and
    /// each later field evicted itself on its fill, so its next tile
    /// decoded it again: 46 decodes. Each field now decodes once, the cache
    /// full from the tenth, and no miss is of a field evicted (#1308).
    #[test]
    fn a_full_grid_cache_keeps_a_tenth_degree_field_for_its_next_lookup() {
        let cache = GridCache::new(256).unwrap();
        assert_eq!(map_loop(&cache, 3600, 1801, 24, 25), 24);
        assert!(
            cache.weight() > cache.capacity() - 2 * GridCache::estimated_weight(LARGEST_GRID_NODES)
        );
        let churn = cache.metrics().churn;
        assert_eq!(churn.ghost_hits, Some([0; 3]));
        assert_eq!(churn.evictions(), 24 - cache.len() as u64);
    }

    /// #1311: a grid cache grown in place keeps its grids, and its share,
    /// built for its old size, keeps a 0.1° fill at the new one: a loop
    /// decodes each field once. A shrink below its build size, or a growth
    /// of a cache too small to have had a holding share, would leave the
    /// cold ring too small for one, so neither is in place.
    #[test]
    fn a_grid_cache_grown_in_place_keeps_a_tenth_degree_field() {
        let cache = GridCache::new(256).unwrap();
        cache.insert("kept", 0, Arc::new(grid_2x2()));
        assert!(cache.resizes_in_place_to(1024 * ds_cache::MIB));
        assert!(!cache.resizes_in_place_to(128 * ds_cache::MIB));
        cache.resize(1024 * ds_cache::MIB);
        assert_eq!(cache.capacity(), 1024 * ds_cache::MIB);
        assert!(resident(&cache, "kept", 0));
        assert_eq!(map_loop(&cache, 3600, 1801, 24, 25), 24);
        assert_eq!(cache.metrics().churn.ghost_hits, Some([0; 3]));

        let small = GridCache::new(32).unwrap();
        assert!(
            small.resizes_in_place_to(48 * ds_cache::MIB),
            "both too small"
        );
        assert!(!small.resizes_in_place_to(256 * ds_cache::MIB));
        let large = GridCache::new(1024).unwrap();
        assert!(large.resizes_in_place_to(2048 * ds_cache::MIB));
        assert!(!large.resizes_in_place_to(512 * ds_cache::MIB));
    }

    /// GFS 0.25° fields fit the cold ring at either share: a loop longer
    /// than the hot ring decodes each once, and a second pass over a loop
    /// the cache holds decodes none.
    #[test]
    fn quarter_degree_fields_decode_once_per_frame() {
        let cache = GridCache::new(256).unwrap();
        assert_eq!(map_loop(&cache, 1440, 721, 96, 25), 96);
        let cache = GridCache::new(256).unwrap();
        assert_eq!(map_loop(&cache, 1440, 721, 24, 25), 24);
        assert_eq!(map_loop(&cache, 1440, 721, 24, 1), 0);
    }

    #[test]
    fn compact_grid_fits_small_cache_without_redecoding() {
        let cache = GridCache::new(1).unwrap();
        let mut loads = 0;
        for _ in 0..3 {
            let grid = cache
                .get_or_insert_with("compact", 0, || {
                    loads += 1;
                    let mut grid = grid_2x2();
                    grid.ni = 600;
                    grid.nj = 400;
                    grid.values = Arc::new(vec![280.0; grid.ni * grid.nj]);
                    Ok::<_, ()>(Arc::new(grid))
                })
                .unwrap();
            assert_eq!(grid.nearest_value(10.0, 60.0), Some(280.0));
        }
        assert_eq!(loads, 1, "a 240k-cell grid must fit in the 1 MiB cache");
        assert_eq!(cache.len(), 1);
        assert!(cache.weight() >= 240_000 * 4);
        assert!(cache.weight() <= cache.capacity());
    }

    #[test]
    fn compact_samples_keep_f64_interpolation_and_response_precision() {
        let mut grid = grid_2x2();
        let raw = [0.1_f32, 12345.125, -98765.375, 0.0001];
        grid.values = Arc::new(raw.to_vec());
        let [nw, ne, sw, se] = raw.map(f64::from);
        let (dx, dy) = (0.37, 0.61);
        let expected = nw * (1.0 - dx) * (1.0 - dy)
            + ne * dx * (1.0 - dy)
            + sw * (1.0 - dx) * dy
            + se * dx * dy;
        assert_eq!(
            grid.bilinear_at(dx, dy).unwrap().to_bits(),
            expected.to_bits()
        );
        assert_ne!(
            expected,
            f64::from(expected as f32),
            "sample needs f64 precision"
        );
        assert_eq!(grid.nearest_value(10.0, 60.0), Some(nw));
        let (x, y, values) = grid.extract_bbox([10.0, 59.0, 11.0, 60.0]).unwrap();
        assert_eq!(x, [10.0, 11.0]);
        assert_eq!(y, [59.0, 60.0]);
        assert_eq!(values, [Some(sw), Some(se), Some(nw), Some(ne)]);
    }

    #[test]
    fn cache_budget_counts_allocated_capacity() {
        let cache = GridCache::new(1).unwrap();
        let mut grid = grid_2x2();
        grid.ni = 600;
        grid.nj = 400;
        let mut values = Vec::with_capacity(300_000);
        values.resize(grid.ni * grid.nj, 280.0);
        grid.values = Arc::new(values);
        // Used values fit in 1 MiB, but the allocated buffer does not.
        cache.insert("overallocated", 0, Arc::new(grid));
        assert!(cache.get("overallocated", 0).is_none());
        assert_eq!(cache.weight(), 0);
    }

    #[test]
    fn compact_samples_preserve_missing_values_and_signed_zero() {
        let mut grid = grid_2x2();
        grid.values = Arc::new(vec![f32::NAN, -0.0, f32::MAX, f32::MIN_POSITIVE]);
        // Missing NW still falls back to the first valid neighbour, including
        // the sign of zero. Widening must also retain the full f32 range.
        assert_eq!(
            grid.bilinear_at(0.5, 0.5).unwrap().to_bits(),
            (-0.0_f64).to_bits()
        );
        assert!(grid.nearest_value(10.0, 60.0).unwrap().is_nan());
        let (_, _, values) = grid.extract_bbox([10.0, 59.0, 11.0, 60.0]).unwrap();
        assert_eq!(values[0], Some(f64::from(f32::MAX)));
        assert_eq!(values[1], Some(f64::from(f32::MIN_POSITIVE)));
        assert!(values[2].unwrap().is_nan());
        assert_eq!(values[3].unwrap().to_bits(), (-0.0_f64).to_bits());
        grid.values = Arc::new(vec![f32::NAN; 4]);
        assert_eq!(grid.bilinear_at(0.5, 0.5), None);
    }

    #[test]
    fn cache_coalesces_concurrent_fills_and_retries_failures() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        };
        let cache = GridCache::new(1).unwrap();
        let fills = AtomicUsize::new(0);
        let start = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let grid = cache
                        .get_or_insert_with("same-message", 0, || {
                            fills.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            Ok::<_, ()>(Arc::new(grid_2x2()))
                        })
                        .unwrap();
                    assert_eq!(grid.values[0], 1.0);
                });
            }
        });
        assert_eq!(fills.load(Ordering::SeqCst), 1);
        let failed = cache.get_or_insert_with("retry", 0, || Err::<Arc<DecodedGrid>, _>("offline"));
        assert_eq!(failed.unwrap_err(), "offline");
        assert!(cache
            .get_or_insert_with("retry", 0, || Ok::<_, ()>(Arc::new(grid_2x2())))
            .is_ok());
    }

    #[test]
    fn interpolation_wraps_the_seam_but_clamps_regional_edges() {
        for duplicate in [false, true] {
            let mut grid = grid_2x2();
            grid.ni = if duplicate { 5 } else { 4 };
            grid.lon_first = 0.0;
            grid.lon_inc = 90.0;
            let row = if duplicate {
                vec![0.0, 10.0, 20.0, 30.0, 0.0]
            } else {
                vec![0.0, 10.0, 20.0, 30.0]
            };
            grid.values = Arc::new(row.repeat(2));
            assert_eq!(grid.bilinear_value(315.0, 59.5), Some(15.0));
            assert_eq!(grid.bilinear_value(-45.0, 59.5), Some(15.0));
        }
        assert_eq!(grid_2x2().bilinear_value(11.5, 60.0), Some(2.0));
    }

    /// #828: a map viewport reaching past ±180° samples a regional grid on
    /// the far side of the seam at the meridian each pixel shows. The seam
    /// test box 170,10,-170,20 arrives unwrapped as either 170..190 or
    /// −190..−170; a row at 15..16°N, one pixel per degree.
    #[test]
    fn map_viewport_past_180_samples_a_regional_grid_a_turn_away() {
        // Ten 1° columns valued by index, from `lon_first`, two rows.
        let regional = |lon_first: f64| DecodedGrid {
            ni: 10,
            nj: 2,
            lon_first,
            lat_first: 16.0,
            lon_inc: 1.0,
            lat_inc: -1.0,
            values: Arc::new((0..20).map(|i| (i % 10) as f32).collect()),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        };
        let row = |grid: &DecodedGrid, bbox: [f64; 4]| {
            grid.resample(bbox, 20, 1, &OutputCrs::Wgs84)
                .into_iter()
                .map(|v| v.map(|v| v as f32))
                .collect::<Vec<_>>()
        };
        // A grid west of the seam as stored, 179.5°W..170.5°W: pixel
        // centres 180.5°..189.5° are its columns 0..9, exactly.
        let alaska = regional(-179.5);
        let mut expected = vec![None; 10];
        expected.extend((0..10).map(|c| Some(c as f32)));
        assert_eq!(row(&alaska, [170.0, 15.0, 190.0, 16.0]), expected);
        // A grid stored across the seam, 175°E..184°E: pixel centres
        // −184.5°..−175.5° are 175.5°..184.5°, half a column in.
        let across = regional(175.0);
        let mut expected = vec![None; 5];
        expected.extend((0..9).map(|c| Some(c as f32 + 0.5)));
        expected.push(Some(9.0)); // the clamped east edge
        expected.extend(vec![None; 5]);
        assert_eq!(row(&across, [-190.0, 15.0, -170.0, 16.0]), expected);
        // Inside ±180° the same grid is still found at 175.5°W, 184.5°.
        assert_eq!(
            across.resample([-176.0, 15.0, -175.0, 16.0], 1, 1, &OutputCrs::Wgs84),
            vec![Some(9.0)]
        );
    }

    /// Every node of a 0.1° grid across the seam is found by its western
    /// longitude, the first one too: −179.9 is 180.1 less a turn, which
    /// rounds either side of it. A longitude just west of the first node
    /// in the node's own turn stays off the grid.
    #[test]
    fn western_longitudes_find_their_node_across_the_seam() {
        for first in [1755, 1799, 1800, 1801, 1815, 2000] {
            let lon_first = f64::from(first) / 10.0;
            let lattice = Lattice {
                ni: 50,
                nj: 2,
                lon_first,
                lat_first: 60.0,
                lon_inc: 0.1,
                lat_inc: -1.0,
            };
            for col in 0..50 {
                let east = f64::from(first + col) / 10.0;
                let west = f64::from(first + col - 3600) / 10.0;
                for lon in [east, west] {
                    let (col_f, _) = lattice.lonlat_to_src_px(lattice.lon_in_frame(lon), 60.0);
                    assert!(
                        (col_f - f64::from(col)).abs() < 1e-6,
                        "{first} {lon} {col_f}"
                    );
                    // The first node has nothing west of it to fall back on.
                    if col == 0 {
                        assert!(lattice.bilinear(lon, 60.0).is_some(), "{first} {lon}");
                    }
                }
            }
            assert_eq!(lattice.bilinear(lon_first - 1e-9, 60.0), None);
            assert_eq!(lattice.bilinear(lon_first - 0.5, 60.0), None);
        }
    }

    /// A bbox at ±180° on regional grids that end short of it, on it and
    /// past it: only a column on the meridian or past it is named from the
    /// west.
    #[test]
    fn bbox_west_of_the_seam_meets_only_grids_that_reach_it() {
        let grid = |lon_first: f64, ni: usize| DecodedGrid {
            ni,
            lon_first,
            values: Arc::new(vec![0.0; 2 * ni]),
            ..grid_2x2()
        };
        let x = |lon_first, ni, west, east| {
            grid(lon_first, ni)
                .bbox_subset([west, 59.0, east, 60.0])
                .map(|subset| (subset.x, subset.cols))
        };
        assert_eq!(x(170.5, 10, -180.0, -178.0), None); // to 179.5
        assert_eq!(x(170.0, 11, -180.0, -178.0), Some((vec![-180.0], vec![10])));
        assert_eq!(
            x(170.0, 13, -180.0, -178.0),
            Some((vec![-180.0, -179.0, -178.0], vec![10, 11, 12]))
        );
        assert_eq!(
            x(170.0, 13, 178.0, 180.0),
            Some((vec![178.0, 179.0, 180.0], vec![8, 9, 10]))
        );
        // West of 180° and east of it by whole grids: as before.
        assert_eq!(
            x(-179.0, 10, -180.0, -178.0),
            Some((vec![-179.0, -178.0], vec![0, 1]))
        );
        assert_eq!(x(170.0, 13, -160.0, -150.0), None);
    }

    /// 2×2 regular lat/lon grid (10–11°E, 59–60°N) for sampling tests.
    fn grid_2x2() -> DecodedGrid {
        DecodedGrid {
            ni: 2,
            nj: 2,
            lon_first: 10.0,
            lat_first: 60.0,
            lon_inc: 1.0,
            lat_inc: -1.0,
            values: Arc::new(vec![1.0, 2.0, 3.0, 4.0]),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        }
    }

    #[test]
    fn bilinear_value_rejects_nan_lonlat() {
        // Regression for the OutputCrs::Projected NaN path: an out-of-domain
        // pixel arrives as NaN and must resolve to None (transparent), not
        // grid-origin data — NaN bypasses the bounds guard otherwise.
        let g = grid_2x2();
        assert_eq!(g.bilinear_value(f64::NAN, 59.5), None);
        assert_eq!(g.bilinear_value(10.5, f64::NAN), None);
        assert_eq!(g.bilinear_value(f64::NAN, f64::NAN), None);
        assert_eq!(g.bilinear_value(f64::INFINITY, 59.5), None);
        // A normal in-grid sample still returns a value.
        assert!(g.bilinear_value(10.5, 59.5).is_some());
    }

    #[test]
    fn resample_projected_in_domain_has_data_via_build_2d() {
        // The OutputCrs::Projected path goes through ProjectionGrid::build_2d
        // (no per-pixel inverse). A projected bbox covering the 10–11°E/59–60°N
        // grid must resample to real values, not all-None.
        let g = grid_2x2();
        let crs = ds_core::geo::projected_output_crs("EPSG:3035").unwrap();
        // Forward the grid's WGS84 footprint into EPSG:3035 metres.
        let proj = ds_core::geo::projected_envelope(&crs, [10.0, 59.0, 11.0, 60.0]);
        let out = g.resample(
            ds_core::geo::wgs84_envelope(&crs, proj).unwrap(),
            16,
            16,
            &OutputCrs::Projected { crs, bbox: proj },
        );
        assert!(
            out.iter().any(|v| v.is_some()),
            "projected render over the grid footprint must place data"
        );
        // Every produced value is finite (no NaN leaked through build_2d).
        assert!(out.iter().flatten().all(|v| v.is_finite()));
    }

    #[test]
    fn build_2d_projected_handles_lon_first_seam() {
        // Regression for the #267 round-4 finding: a projected viewport
        // straddling the grid's lon_first (Greenwich, on a 0–360° global grid)
        // must not let build_2d interpolate col_f across the wrap seam. The grid
        // value is cos(lon): ~1 near lon 0, but ~ -1 at lon 180. A seam bug
        // interpolates adjacent nodes (col ~359 and ~1) to col ~180 and samples
        // ~ -1; the fix (raw affine in lonlat_to_src_px, wrap in bilinear_at)
        // keeps col_f continuous so every sample stays near the true meridian.
        let (ni, nj) = (360usize, 21usize);
        let mut values = vec![0.0f32; ni * nj];
        for r in 0..nj {
            for c in 0..ni {
                values[r * ni + c] = (c as f32).to_radians().cos(); // c == lon°
            }
        }
        let g = DecodedGrid {
            ni,
            nj,
            lon_first: 0.0,
            lat_first: 60.0,
            lon_inc: 1.0,
            lat_inc: -1.0,
            values: Arc::new(values),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        };
        let crs = ds_core::geo::projected_output_crs("EPSG:3035").unwrap();
        // Western Europe, straddling the Greenwich meridian.
        let proj = ds_core::geo::projected_envelope(&crs, [-5.0, 45.0, 10.0, 55.0]);
        let read = ds_core::geo::wgs84_envelope(&crs, proj).unwrap();
        let out = g.resample(read, 64, 64, &OutputCrs::Projected { crs, bbox: proj });

        assert!(
            out.iter().all(|v| v.is_some()),
            "the whole viewport is inside the grid; no holes expected"
        );
        for v in out.iter().flatten() {
            assert!(
                *v > 0.5,
                "lon_first seam mis-sample: cos={v} (≈ -1 means it sampled ~180° away)"
            );
        }
    }

    /// #323: a global grid rendered on the EPSG:3035 WMS meta-tile (level
    /// 10, 4 km texels) that holds the North Pole and the 170°W longitude
    /// cut of the 3035 inverse. Three fields — cos lon, sin lon, lat — let
    /// every pixel report where it sampled. Before the fix the pole region
    /// rendered blank wedges and the cut sampled ~180° away.
    #[test]
    fn resample_projected_global_grid_registers_over_the_pole() {
        let (ni, nj) = (360usize, 181usize);
        let field = |f: fn(f64, f64) -> f64| DecodedGrid {
            ni,
            nj,
            lon_first: 0.0,
            lat_first: 90.0,
            lon_inc: 1.0,
            lat_inc: -1.0,
            values: Arc::new(
                (0..nj)
                    .flat_map(|r| (0..ni).map(move |c| f(c as f64, 90.0 - r as f64) as f32))
                    .collect(),
            ),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        };
        let crs = ds_core::geo::projected_output_crs("EPSG:3035").unwrap();
        let bbox = [4_096_000.0, 7_168_000.0, 5_120_000.0, 8_192_000.0];
        let read = ds_core::geo::wgs84_envelope(&crs, bbox).unwrap();
        let output = OutputCrs::Projected { crs, bbox };
        let render = |f: fn(f64, f64) -> f64| field(f).resample(read, 256, 256, &output);
        let cos = render(|lon, _| lon.to_radians().cos());
        let sin = render(|lon, _| lon.to_radians().sin());
        let lat = render(|_, lat| lat);
        let at = |ox: usize, oy: usize| {
            let i = oy * 256 + ox;
            match (cos[i], sin[i], lat[i]) {
                (Some(c), Some(s), Some(l)) => Some((s.atan2(c).to_degrees(), l)),
                _ => None,
            }
        };
        let blank = (0..256 * 256)
            .filter(|i| at(i % 256, i / 256).is_none())
            .count();
        assert_eq!(blank, 0, "the whole tile is on the globe");

        let ground_km = |(lon1, lat1): (f64, f64), (lon2, lat2): (f64, f64)| {
            let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
            let dl = (lon2 - lon1).to_radians();
            let h =
                ((p2 - p1) / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
            2.0 * 6371.0 * h.sqrt().min(1.0).asin()
        };
        // Pixel centres pinned to `cs2cs +proj=laea +lat_0=52 +lon_0=10
        // +x_0=4321000 +y_0=3210000 +datum=WGS84 +units=m +to
        // +proj=longlat +datum=WGS84` (PROJ 9.8): either side of the cut,
        // around the pole (at pixel 56.25, 205.57), and far corners.
        for (ox, oy, lon, lat) in [
            (55, 100, -169.641582578, 85.991893101),
            (56, 100, -170.119473941, 85.991965549),
            (60, 200, 153.238680311, 89.759875091),
            (50, 210, -36.208945280, 89.730344939),
            (62, 208, 72.354877183, 89.761205443),
            (255, 0, 150.865239665, 79.563619678),
            (0, 255, -35.403882861, 87.335741867),
            (200, 40, 153.342493925, 81.976953632),
            (20, 240, -32.733783926, 88.210352817),
        ] {
            let sampled = at(ox, oy).unwrap();
            let km = ground_km(sampled, (lon, lat));
            assert!(
                km < 2.0,
                "pixel ({ox}, {oy}) sampled {sampled:?}, PROJ ({lon}, {lat}): {km:.1} km off"
            );
        }
    }

    #[test]
    fn resample_projected_out_of_domain_is_all_none() {
        // A projected bbox whose inverse-projected lon/lat fall far outside the
        // 10–11°E / 59–60°N grid must render fully transparent — every sample
        // resolves off-grid (or NaN) → None, never a grid-origin colour.
        let g = grid_2x2();
        let crs = ds_core::geo::projected_output_crs("EPSG:3035").unwrap();
        // Projected metres nowhere near the 10–11°E / 59–60°N grid.
        let out = g.resample(
            [-5_000_000.0, -5_000_000.0, -4_900_000.0, -4_900_000.0],
            8,
            8,
            &OutputCrs::Projected {
                crs,
                bbox: [-5_000_000.0, -5_000_000.0, -4_900_000.0, -4_900_000.0],
            },
        );
        assert!(
            out.iter().all(|v| v.is_none()),
            "out-of-domain projected render must be all-None, got {out:?}"
        );
    }

    /// #663: ECMWF open data is a 0.25° global grid whose first longitude
    /// is 180°. A Finnish bbox is a whole turn west of `lon_first`; the old
    /// code cast the negative column index to `usize` and panicked with a
    /// capacity overflow — every EDR area query on the collection 502'd.
    fn global_grid(lon_first: f64) -> DecodedGrid {
        let (ni, nj) = (1440usize, 721usize);
        // value = column index, so the extracted values name the columns.
        let values: Vec<f32> = (0..ni * nj).map(|i| (i % ni) as f32).collect();
        DecodedGrid {
            ni,
            nj,
            lon_first,
            lat_first: 90.0,
            lon_inc: 0.25,
            lat_inc: -0.25,
            values: Arc::new(values),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        }
    }

    #[test]
    fn extract_bbox_wraps_a_180_first_global_grid() {
        let g = global_grid(180.0);
        let (x, y, v) = g
            .extract_bbox([24.0, 60.0, 26.0, 61.0])
            .expect("intersects");
        // 24°E is column (24 − 180)/0.25 = −624 ≡ 816 (mod 1440).
        assert_eq!(x.first().copied(), Some(24.0));
        assert_eq!(x.last().copied(), Some(26.0));
        assert!(x.windows(2).all(|w| w[1] > w[0]));
        assert_eq!(x.len(), 9);
        assert_eq!(y, vec![60.0, 60.25, 60.5, 60.75, 61.0]);
        assert_eq!(v.len(), 9 * 5);
        assert_eq!(v[0], Some(816.0));
        assert_eq!(v[8], Some(824.0));
    }

    #[test]
    fn unaligned_bbox_keeps_one_continuous_longitude_frame() {
        for origin in [0.0, 180.0] {
            let grid = global_grid(origin);
            for west in [24.1, -0.1, 359.9] {
                let (x, y, values) = grid.extract_bbox([west, 60.0, west + 0.5, 60.25]).unwrap();
                assert!(x[0] <= west && west - x[0] < 0.25);
                assert!(x
                    .windows(2)
                    .all(|pair| (pair[1] - pair[0] - 0.25).abs() < 1e-9));
                for (col, &lon) in x.iter().enumerate() {
                    assert_eq!(values[col], grid.nearest_value(lon, y[0]));
                }
            }
        }
    }

    #[test]
    fn extract_bbox_crosses_the_seam_of_a_greenwich_first_grid() {
        let g = global_grid(0.0);
        let (x, _y, v) = g.extract_bbox([-1.0, 50.0, 1.0, 50.5]).expect("intersects");
        // −1° is column 1436; the axis must read −1.0 … 1.0 ascending and
        // the values must come from columns 1436..1439 then 0..4.
        assert_eq!(x, vec![-1.0, -0.75, -0.5, -0.25, 0.0, 0.25, 0.5, 0.75, 1.0]);
        let first_row: Vec<f64> = v[..9].iter().map(|c| c.unwrap()).collect();
        assert_eq!(
            first_row,
            vec![1436.0, 1437.0, 1438.0, 1439.0, 0.0, 1.0, 2.0, 3.0, 4.0]
        );
    }

    #[test]
    fn extract_bbox_regional_grid_clamps_instead_of_wrapping() {
        // 10–11°E grid: a bbox entirely west of it does not wrap around
        // the planet; it simply misses.
        let g = grid_2x2();
        assert!(g.extract_bbox([-5.0, 59.0, -4.0, 60.0]).is_none());
        // A bbox straddling the grid's west edge clamps to the grid, and
        // the longitude axis names the columns actually returned.
        let (x, _, v) = g.extract_bbox([9.5, 59.0, 10.5, 60.0]).expect("overlaps");
        assert_eq!(x, vec![10.0, 11.0]);
        assert_eq!(v.len(), 4);
        // Sub-cell bbox on a node still returns the cell it sits in.
        let (x, _, _) = g.extract_bbox([10.0, 59.5, 10.0, 59.6]).expect("one cell");
        assert_eq!(x, vec![10.0]);
        // A whole-planet bbox on a global grid is exactly one turn.
        let g = global_grid(180.0);
        let (x, _, _) = g
            .extract_bbox([-180.0, -90.0, 180.0, 90.0])
            .expect("global");
        assert_eq!(x.len(), 1440);
    }

    #[test]
    fn extract_bbox_rejects_inverted_and_survives_absurd_boxes() {
        let g = global_grid(180.0);
        // Inverted on either axis: a caller error, not a one-cell slice.
        assert!(g.extract_bbox([26.0, 60.0, 24.0, 61.0]).is_none());
        assert!(g.extract_bbox([24.0, 61.0, 26.0, 60.0]).is_none());
        assert!(grid_2x2().extract_bbox([11.0, 59.0, 10.0, 60.0]).is_none());
        // `coords=` is unvalidated upstream: a box wider than the planet
        // by 1e300 must cap at one turn, not overflow the column count.
        let (x, _, _) = g
            .extract_bbox([-1e300, -1e300, 1e300, 1e300])
            .expect("caps");
        assert_eq!(x.len(), 1440);
        assert!(g.extract_bbox([f64::NAN, 0.0, 1.0, 1.0]).is_none());
    }

    #[test]
    fn extract_bbox_and_sampler_agree_on_a_duplicate_seam_column() {
        // A grid storing both the 0° and 360° meridian (ni = cols_per_360 + 1)
        // is still global; the sampler wraps modulo cols_per_360 and the area
        // extractor must name the same storage column, never the duplicate.
        let (ni, nj) = (1441usize, 3usize);
        let values: Vec<f32> = (0..ni * nj).map(|i| (i % ni) as f32).collect();
        let g = DecodedGrid {
            ni,
            nj,
            lon_first: 0.0,
            lat_first: 1.0,
            lon_inc: 0.25,
            lat_inc: -1.0,
            values: Arc::new(values),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        };
        let (x, _, v) = g.extract_bbox([359.75, 0.0, 360.25, 0.0]).expect("seam");
        assert_eq!(x, vec![359.75, 360.0, 360.25]);
        // 360.0 is column 0 (the sampler's answer), not the duplicate 1440.
        assert_eq!(&v[..3], &[Some(1439.0), Some(0.0), Some(1.0)]);
        assert_eq!(g.nearest_value(360.0, 0.0), Some(0.0));
    }

    /// A global grid of `per_degree` nodes per degree from (`lon_first`,
    /// 90°N), stepping `inc`. `bbox_subset` reads no values, so it has none.
    fn global_lattice(per_degree: i32, lon_first: f64, inc: f64) -> DecodedGrid {
        DecodedGrid {
            ni: (360 * per_degree) as usize,
            nj: (180 * per_degree + 1) as usize,
            lon_first,
            lat_first: 90.0,
            lon_inc: inc,
            lat_inc: -inc,
            values: Arc::new(Vec::new()),
            triple: (0, 0, 0),
            centre: 0,
            first_surface_type: 1,
            first_surface_value: None,
            statistic: None,
            uv_frame: ds_core::wind::VectorFrame::Earth,
        }
    }

    /// Nodes `from..=to`, in nodes from 0°, as the f64 nearest each decimal.
    fn decimal_nodes(from: i32, to: i32, per_degree: i32) -> Vec<f64> {
        (from..=to)
            .map(|k| f64::from(k) / f64::from(per_degree))
            .collect()
    }

    #[test]
    fn bbox_edges_on_nodes_keep_exactly_those_nodes() {
        // #1342: on a 0.1° grid (west − lon_first) / lon_inc lands a hair
        // off a whole number for many node longitudes, even with the
        // increment the f64 nearest 0.1, and `floor` then took one more
        // column outside the bbox. The second increment is what Section 3's
        // 100 000 microdegrees became as 100 000 × 1e-6, one ulp below 0.1.
        for inc in [0.1, 100_000.0 * 1e-6] {
            for lon_first in [180.0, 0.0, -180.0] {
                let g = global_lattice(10, lon_first, inc);
                // One turn is whole columns, which the wrap steps by.
                assert_eq!(g.wrap_modulus(), Some(3600.0), "{inc}");
                for west in -1800..1795 {
                    let (w, e) = (f64::from(west) / 10.0, f64::from(west + 5) / 10.0);
                    let s = g.bbox_subset([w, 60.0, e, 60.0]).unwrap();
                    assert_eq!(
                        s.x,
                        decimal_nodes(west, west + 5, 10),
                        "{inc} {lon_first} {w}"
                    );
                }
                for south in -900..=895 {
                    let (s, n) = (f64::from(south) / 10.0, f64::from(south + 5) / 10.0);
                    let subset = g.bbox_subset([24.0, s, 24.0, n]).unwrap();
                    assert_eq!(subset.y, decimal_nodes(south, south + 5, 10), "{inc} {s}");
                    let rows = (900 - south - 5) as usize..(900 - south + 1) as usize;
                    assert_eq!(subset.rows, rows, "{inc} {s}");
                }
            }
        }
    }

    #[test]
    fn a_node_on_zero_is_positive_zero() {
        // 359.9 − 3599 × 0.1 is −5.7e-14, which rounds to −0.0 and would
        // print as `-0.0` for the 0° node of a wrapped 0.1° grid.
        for zero in [
            node_coordinate(359.9, -3599.0, 0.1),
            node_coordinate(359.9, 3599.0, -0.1),
        ] {
            assert_eq!(zero.to_bits(), 0.0_f64.to_bits());
        }
    }

    #[test]
    fn seam_box_columns_are_pinned_on_global_grids() {
        // The seam test box 170,10,−170,20 in both unwrapped forms and its
        // halves either side of ±180, on a 180°-first (ECMWF) and a
        // 0°-first (GFS) grid. #1342 left the 0.25° columns as they were:
        // the axis stays continuous in the requester's frame and each
        // storage column is the node's longitude modulo one turn.
        for (per_degree, inc) in [(4, 0.25), (10, 0.1)] {
            let turn = 360 * per_degree;
            for lon_first in [180.0, 0.0] {
                let g = global_lattice(per_degree, lon_first, inc);
                let first = (lon_first as i32) * per_degree;
                for [west, east] in [[170, 190], [-190, -170], [170, 180], [-180, -170]] {
                    let (west, east) = (west * per_degree, east * per_degree);
                    let s = g
                        .bbox_subset([
                            f64::from(west) / f64::from(per_degree),
                            10.0,
                            f64::from(east) / f64::from(per_degree),
                            20.0,
                        ])
                        .unwrap();
                    let context = format!("{inc} {lon_first} {west}..{east}");
                    assert_eq!(s.x, decimal_nodes(west, east, per_degree), "{context}");
                    let cols: Vec<usize> = (west..=east)
                        .map(|k| (k - first).rem_euclid(turn) as usize)
                        .collect();
                    assert_eq!(s.cols, cols, "{context}");
                    assert_eq!(
                        s.y,
                        decimal_nodes(10 * per_degree, 20 * per_degree, per_degree),
                        "{context}"
                    );
                    let rows = (70 * per_degree) as usize..(80 * per_degree + 1) as usize;
                    assert_eq!(s.rows, rows, "{context}");
                }
            }
        }
        // EDR never asks for it as `west > east`: that is a 400 upstream.
        let g = global_lattice(4, 180.0, 0.25);
        assert!(g.bbox_subset([170.0, 10.0, -170.0, 20.0]).is_none());
    }
}
