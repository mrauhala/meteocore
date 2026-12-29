use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::error::DataServerError;
use crate::geo::{ascending_longitudes, crs84_lon};
use crate::model::GridResolution;

/// GeoJSON-style geometry.
#[derive(Debug, Clone)]
pub enum Geometry {
    Point {
        x: f64,
        y: f64,
    },
    Polygon {
        /// Exterior ring as [lon, lat] coordinate pairs.
        exterior: Vec<[f64; 2]>,
        /// Interior rings (holes), each as [lon, lat] coordinate pairs.
        holes: Vec<Vec<[f64; 2]>>,
    },
    MultiPolygon {
        /// Each polygon is (exterior ring, holes).
        #[allow(clippy::type_complexity)]
        polygons: Vec<(Vec<[f64; 2]>, Vec<Vec<[f64; 2]>>)>,
    },
    /// Null geometry for features without spatial location (RFC 7946 §3.2).
    Null,
}

impl Geometry {
    /// Compute the bounding box [west, south, east, north] of this geometry.
    /// Returns None for null geometries.
    pub fn bbox(&self) -> Option<[f64; 4]> {
        match self {
            Geometry::Point { x, y } => Some([*x, *y, *x, *y]),
            Geometry::Polygon { exterior, .. } => Some(ring_bbox(exterior)),
            Geometry::MultiPolygon { polygons } => {
                let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
                for (ext, _) in polygons {
                    let b = ring_bbox(ext);
                    bbox[0] = bbox[0].min(b[0]);
                    bbox[1] = bbox[1].min(b[1]);
                    bbox[2] = bbox[2].max(b[2]);
                    bbox[3] = bbox[3].max(b[3]);
                }
                Some(bbox)
            }
            Geometry::Null => None,
        }
    }

    /// Whether this geometry intersects `bbox` (OGC API - Features Part 1
    /// §7.15.3: the bbox "must intersect the spatial geometry", not its
    /// envelope). A point lies in the box; a polygon has a vertex in it, an
    /// edge crossing it, or the box inside the polygon and outside its holes.
    /// A box crossing the antimeridian (west > east) is its two halves.
    /// A null geometry intersects nothing.
    pub fn intersects_bbox(&self, bbox: &Bbox) -> bool {
        let halves: &[[f64; 4]] = if bbox.crosses_antimeridian() {
            &[
                [bbox.west, bbox.south, 180.0, bbox.north],
                [-180.0, bbox.south, bbox.east, bbox.north],
            ]
        } else {
            &[[bbox.west, bbox.south, bbox.east, bbox.north]]
        };
        halves.iter().any(|b| match self {
            Geometry::Point { x, y } => point_in_box(*x, *y, b),
            Geometry::Polygon { exterior, holes } => polygon_intersects_box(exterior, holes, b),
            Geometry::MultiPolygon { polygons } => polygons
                .iter()
                .any(|(exterior, holes)| polygon_intersects_box(exterior, holes, b)),
            Geometry::Null => false,
        })
    }

    /// Compute the centroid (lon, lat) of this geometry.
    /// Returns None for null geometries.
    pub fn centroid(&self) -> Option<(f64, f64)> {
        match self {
            Geometry::Point { x, y } => Some((*x, *y)),
            Geometry::Polygon { exterior, .. } => Some(ring_centroid(exterior)),
            Geometry::MultiPolygon { polygons } => {
                // Area-weighted centroid across all polygons
                let mut total_area = 0.0_f64;
                let mut cx = 0.0_f64;
                let mut cy = 0.0_f64;
                for (ext, _) in polygons {
                    let area = ring_signed_area(ext).abs();
                    let (px, py) = ring_centroid(ext);
                    total_area += area;
                    cx += px * area;
                    cy += py * area;
                }
                if total_area > 0.0 {
                    Some((cx / total_area, cy / total_area))
                } else {
                    // Degenerate: average of first points
                    let n = polygons.len() as f64;
                    let sx: f64 = polygons.iter().map(|(ext, _)| ext[0][0]).sum();
                    let sy: f64 = polygons.iter().map(|(ext, _)| ext[0][1]).sum();
                    Some((sx / n, sy / n))
                }
            }
            Geometry::Null => None,
        }
    }

    /// Whether a point (lon, lat) lies inside this geometry.
    ///
    /// Ray-casting on exterior rings with holes excluded — the same
    /// [`point_in_ring`] primitive [`QueryPolygon::contains`] uses, so
    /// feature geometry and WKT query geometry can never disagree about what
    /// "inside" means. A `Point` geometry contains nothing (an exact float
    /// match would be meaningless); `Null` contains nothing.
    ///
    /// Callers testing many points against many geometries should prefilter
    /// on [`Geometry::bbox`] — this walks every ring on every call.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        let in_polygon = |exterior: &Vec<[f64; 2]>, holes: &Vec<Vec<[f64; 2]>>| {
            point_in_ring(x, y, exterior) && !holes.iter().any(|h| point_in_ring(x, y, h))
        };
        match self {
            Geometry::Polygon { exterior, holes } => in_polygon(exterior, holes),
            Geometry::MultiPolygon { polygons } => polygons
                .iter()
                .any(|(exterior, holes)| in_polygon(exterior, holes)),
            Geometry::Point { .. } | Geometry::Null => false,
        }
    }
}

/// Whether `(x, y)` lies in the box `[west, south, east, north]`, edges
/// included.
fn point_in_box(x: f64, y: f64, b: &[f64; 4]) -> bool {
    x >= b[0] && x <= b[2] && y >= b[1] && y <= b[3]
}

/// Whether the segment `p`–`q` meets the box `b` (Liang–Barsky clipping).
fn segment_intersects_box(p: [f64; 2], q: [f64; 2], b: &[f64; 4]) -> bool {
    let (dx, dy) = (q[0] - p[0], q[1] - p[1]);
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    for (denom, dist) in [
        (-dx, p[0] - b[0]),
        (dx, b[2] - p[0]),
        (-dy, p[1] - b[1]),
        (dy, b[3] - p[1]),
    ] {
        if denom == 0.0 {
            if dist < 0.0 {
                return false;
            }
        } else {
            let t = dist / denom;
            if denom < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
            if t0 > t1 {
                return false;
            }
        }
    }
    true
}

/// Whether a polygon (exterior + holes) meets the box `b`: a boundary
/// vertex in the box, a boundary edge crossing it, or else the box lies
/// wholly inside the polygon (its centre inside the exterior and outside
/// every hole).
fn polygon_intersects_box(exterior: &[[f64; 2]], holes: &[Vec<[f64; 2]>], b: &[f64; 4]) -> bool {
    let rings = std::iter::once(exterior).chain(holes.iter().map(Vec::as_slice));
    for ring in rings {
        if ring.iter().any(|v| point_in_box(v[0], v[1], b)) {
            return true;
        }
        // Every edge, including the closing one (zero-length when the ring
        // repeats its first vertex, as GeoJSON rings do).
        let n = ring.len();
        if (0..n).any(|i| segment_intersects_box(ring[i], ring[(i + 1) % n], b)) {
            return true;
        }
    }
    let (cx, cy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
    point_in_ring(cx, cy, exterior) && !holes.iter().any(|hole| point_in_ring(cx, cy, hole))
}

fn ring_bbox(ring: &[[f64; 2]]) -> [f64; 4] {
    let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    for &[x, y] in ring {
        bbox[0] = bbox[0].min(x);
        bbox[1] = bbox[1].min(y);
        bbox[2] = bbox[2].max(x);
        bbox[3] = bbox[3].max(y);
    }
    bbox
}

fn ring_signed_area(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    if n < 3 {
        return 0.0;
    }
    let mut area = 0.0;
    for i in 0..n {
        let j = (i + 1) % n;
        area += ring[i][0] * ring[j][1];
        area -= ring[j][0] * ring[i][1];
    }
    area / 2.0
}

fn ring_centroid(ring: &[[f64; 2]]) -> (f64, f64) {
    let n = ring.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let area = ring_signed_area(ring);
    if area.abs() < f64::EPSILON {
        // Degenerate polygon: use simple average
        let sx: f64 = ring.iter().map(|c| c[0]).sum();
        let sy: f64 = ring.iter().map(|c| c[1]).sum();
        return (sx / n as f64, sy / n as f64);
    }
    let mut cx = 0.0;
    let mut cy = 0.0;
    for i in 0..n {
        let j = (i + 1) % n;
        let cross = ring[i][0] * ring[j][1] - ring[j][0] * ring[i][1];
        cx += (ring[i][0] + ring[j][0]) * cross;
        cy += (ring[i][1] + ring[j][1]) * cross;
    }
    let factor = 1.0 / (6.0 * area);
    (cx * factor, cy * factor)
}

/// Maximum number of vertices allowed in a WKT polygon query.
const MAX_WKT_VERTICES: usize = 10_000;

/// Maximum byte length of a WKT coords string.
pub(crate) const MAX_WKT_LENGTH: usize = 10_240;

/// A parsed polygon for area queries: exterior ring, optional holes, and precomputed bbox.
#[derive(Debug, Clone)]
pub struct QueryPolygon {
    pub exterior: Vec<[f64; 2]>,
    pub holes: Vec<Vec<[f64; 2]>>,
    pub bbox: Bbox,
}

impl QueryPolygon {
    /// Test whether a point (lon, lat) lies inside this polygon.
    /// Uses ray-casting for the exterior ring, then excludes holes.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        if !self.bbox.contains(x, y) {
            return false;
        }
        // An antimeridian-crossing polygon (bbox west > east, from the
        // `west,south,east,north` form) is tested in a 0..360 longitude
        // frame, where its ring is an ordinary planar shape.
        let wrap = self.bbox.crosses_antimeridian();
        let norm = |lon: f64| if wrap && lon < 0.0 { lon + 360.0 } else { lon };
        let x = norm(x);
        // The boundary belongs to the polygon (a station exactly on a bbox
        // edge is inside it, as the inclusive `Bbox::contains` always said);
        // ray casting alone is exclusive on the north/east edges. One ring
        // walk per ring decides both.
        match ring_side_by(x, y, &self.exterior, norm) {
            RingSide::Outside => return false,
            RingSide::OnBoundary => return true,
            RingSide::Inside => {}
        }
        for hole in &self.holes {
            match ring_side_by(x, y, hole, norm) {
                RingSide::Inside => return false,
                RingSide::OnBoundary => return true, // a hole's edge is polygon
                RingSide::Outside => {}
            }
        }
        true
    }

    /// Number of ring vertices (exterior + holes) — the per-cell cost of
    /// [`Self::contains`].
    pub fn vertex_count(&self) -> usize {
        self.exterior.len() + self.holes.iter().map(Vec::len).sum::<usize>()
    }

    /// `true` when the polygon is exactly its bounding box (the
    /// `west,south,east,north` form, or an axis-aligned rectangle ring with no
    /// holes): a cell intersects the polygon exactly when its footprint
    /// intersects the bbox, so a mask needs no ring walk.
    pub fn is_rectangle(&self) -> bool {
        if !self.holes.is_empty() {
            return false;
        }
        let ring: Vec<[f64; 2]> = match self.exterior.as_slice() {
            [a, b, c, d, e] if a == e => vec![*a, *b, *c, *d],
            [a, b, c, d] => vec![*a, *b, *c, *d],
            _ => return false,
        };
        let Bbox {
            west,
            south,
            east,
            north,
        } = self.bbox;
        // Exactly the four distinct corners, each once — a right triangle
        // with its right angle at a corner also has every vertex ON a corner —
        // AND every edge axis-aligned: the same four corners walked in bowtie
        // order (sw, ne, se, nw) are a self-intersecting shape whose own
        // `contains` excludes slivers near each corner.
        let corners_once = [[west, south], [east, south], [east, north], [west, north]]
            .iter()
            .all(|corner| ring.iter().filter(|v| *v == corner).count() == 1);
        let axis_aligned = (0..4).all(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % 4]);
            a[0] == b[0] || a[1] == b[1]
        });
        corners_once && axis_aligned
    }
}

/// Upper bound on `cells × ring vertices` a single area mask may cost —
/// ~20 M edge tests (one ring walk per cell decides inside AND on-boundary),
/// tens of milliseconds, on the request-serving runtime.
pub const MAX_MASK_EDGE_TESTS: usize = 20_000_000;

/// Enforce [`MAX_MASK_EDGE_TESTS`] for masking `cells` grid cells against
/// `polygon` (a rectangle costs nothing — [`QueryPolygon::mask_cells`] takes
/// its fast path). Every gridded engine calls this before the mask so a
/// complex WKT polygon over a large native grid cannot stall a worker.
pub fn check_mask_budget(cells: usize, polygon: &QueryPolygon) -> Result<(), DataServerError> {
    if polygon.is_rectangle() {
        return Ok(());
    }
    let tests = cells.saturating_mul(polygon.vertex_count());
    if tests > MAX_MASK_EDGE_TESTS {
        return Err(DataServerError::QueryTooLarge(format!(
            "Area query would test {cells} grid cells against a {}-vertex polygon ({tests} edge \
             tests; the limit is {MAX_MASK_EDGE_TESTS}) — simplify the polygon or narrow the area",
            polygon.vertex_count()
        )));
    }
    Ok(())
}

/// Total value budget of one gridded area response across timesteps ×
/// cells × parameters (≈ 8 MB of CoverageJSON). One home for every gridded
/// engine — GRIB, GeoTIFF, ODIM, QueryData, Zarr, nowcast — so the budget
/// cannot drift per engine (#672 review, #673). The engines that sample an
/// area onto a CRS84 grid ([`QueryPolygon::fit_grid`]: ODIM, QueryData,
/// Satellite, Zarr, NetCDF, station grids) answer at native resolution
/// while it fits and coarsen evenly past it (#1436); GRIB and GeoTIFF
/// answer their native cells and refuse past it. PostGIS keeps its own
/// `MAX_RESPONSE_VALUES`: that bounds SQL rows fetched across *every* query
/// type (position, location, area), not a grid. EDR serves the resulting
/// `QueryTooLarge` as HTTP 400 `BadRequest`.
pub const MAX_AREA_VALUES: usize = 1_000_000;

/// Most coverages an EDR area or radius answer may hold when it answers a
/// `Point` coverage per item, as an event table answers one per event. The
/// value budgets do not bound such an answer, since a coverage may hold a
/// single value.
///
/// Sized for whole-box windows: a lightning client asks for every strike
/// in its map box over a window, a busy one holds tens of thousands, and
/// a 400 leaves it with nothing to draw. A `Point` coverage writes its
/// whole domain where a grid value writes one number, so this many make
/// about five grid answers at [`MAX_AREA_VALUES`] as CoverageJSON (pinned
/// by api-edr's `html_admission_tests`). That cost is bounded per answer
/// here, and across answers by the EDR query admission, which builds a
/// few at once; an HTML page of a large answer is admitted by the EDR
/// response budget, which refuses one too large for it before its
/// document is built. An engine
/// reads at most one item past the limit, so a larger answer is refused
/// after reading that many.
///
/// A station collection's area answers a `PointSeries` coverage per
/// station, which an instant `datetime` leaves with one value each, so its
/// engines bound it here too, by the stations the polygon matches
/// ([`check_area_station_count`]).
pub const MAX_AREA_POINT_COVERAGES: usize = 100_000;

/// Refuse an EDR area or radius query whose polygon matched more stations
/// than [`MAX_AREA_POINT_COVERAGES`]: a station collection answers a
/// coverage per station, so this bounds its answer before any observation
/// is read (engine-postgis, engine-bufr; #1501). `matched` counts every
/// station inside the polygon, data or not, so an engine can stop counting
/// one past the cap. `QueryTooLarge`, a 400 with its message.
pub fn check_area_station_count(matched: usize) -> Result<(), DataServerError> {
    if matched > MAX_AREA_POINT_COVERAGES {
        return Err(DataServerError::QueryTooLarge(format!(
            "area query matched more than {MAX_AREA_POINT_COVERAGES} stations, the most one \
             answer may hold — narrow the polygon"
        )));
    }
    Ok(())
}

/// The most area cells an engine places on a projected or curvilinear
/// source one by one, each with its own forward transform or inverse
/// lookup: the 256 × 256 the old per-axis cap allowed, so every answer of
/// that size samples each cell centre exactly as a position query samples
/// the point, as it always did, at the projection cost it always had. A
/// larger grid, which fitting to the value budget allows up to a million
/// cells (#1436), places its cells through a coarse output→source map
/// (`SourceGrid::output_map`, `ProjectionGrid`) within its 0.2-pixel
/// interpolation budget: one transform per cell would then dominate the
/// answer (Critical Rule 5). A lat/lon source's placement is affine and
/// always exact.
pub const MAX_EXACT_AREA_CELLS: usize = OLD_AREA_AXIS * OLD_AREA_AXIS;

/// Most values one EDR position response may carry, every MULTIPOINT point
/// and parameter included. The API refuses a larger one; an engine that
/// knows its answer's size before reading checks it first
/// ([`check_position_budget`]), so a response the API will refuse reads
/// nothing.
pub const MAX_POSITION_VALUES: usize = 1_000_000;

/// The 400 refusing a position response past [`MAX_POSITION_VALUES`]: the
/// API's, and an engine's that refuses before reading.
pub fn position_too_large() -> DataServerError {
    DataServerError::QueryTooLarge(format!(
        "Position response exceeds {MAX_POSITION_VALUES} values"
    ))
}

/// Refuse, before any read, a position query whose response holds more
/// than [`MAX_POSITION_VALUES`] values, with the API's own 400
/// ([`position_too_large`]): `points × ranges × steps`, the ranges being the
/// engine's `parameters` as the [`AreaShare::derived`] scope in force turns
/// them into the response's. A derived wind speed is queried as its two
/// components but answers one range, so its inputs alone never refuse it.
/// The instants of a `datetime` list are queried alone, and the API holds
/// their sum to the budget.
pub fn check_position_budget(
    points: usize,
    parameters: usize,
    steps: usize,
) -> Result<(), DataServerError> {
    let (_, extra, fewer) = AREA_SHARE.get();
    let ranges = parameters.saturating_add(extra).saturating_sub(fewer);
    let values = points.saturating_mul(ranges).saturating_mul(steps);
    if values > MAX_POSITION_VALUES {
        return Err(position_too_large());
    }
    Ok(())
}

/// Enforce [`MAX_AREA_VALUES`] for a `timesteps × ny × nx × parameters`
/// response, with the message every engine returns.
pub fn check_area_budget(
    timesteps: usize,
    ny: usize,
    nx: usize,
    parameters: usize,
) -> Result<(), DataServerError> {
    let total = timesteps
        .saturating_mul(ny)
        .saturating_mul(nx)
        .saturating_mul(parameters);
    if total > MAX_AREA_VALUES {
        return Err(DataServerError::QueryTooLarge(format!(
            "Area query would return {total} values ({timesteps} timesteps × {ny} × {nx} cells × \
             {parameters} parameters); the limit is {MAX_AREA_VALUES} — narrow the datetime \
             window, the polygon or the parameters"
        )));
    }
    Ok(())
}

/// Cell-centre axes of a regular CRS84 grid over an area query's polygon
/// bbox, at a source's native resolution or, past the value budget, evenly
/// coarser ([`QueryPolygon::fit_grid`]). The shared shape of a gridded
/// engine's EDR *area* / *radius* result (#671): a CoverageJSON `Grid` must
/// be rectangular, so the domain is the bbox and the engine masks cells
/// outside the polygon to null via [`QueryPolygon::cell_mask`].
///
/// `x` ascends west→east, `y` descends north→south (index 0 = north),
/// matching raster row order and the `[t, y, x]` NdArray layout. Over an
/// antimeridian-crossing bbox (`west > east`, see [`Bbox`]) `x` runs on past
/// 180° (170…190), by the one rule of every engine,
/// [`crate::geo::ascending_longitudes`] (#1679). A lookup that is not
/// periodic in longitude takes each `x` through [`crate::geo::crs84_lon`].
#[derive(Debug, Clone, PartialEq)]
pub struct AreaGridAxes {
    pub x: Vec<f64>,
    pub y: Vec<f64>,
    /// The native and served cell sizes when the grid is coarser than the
    /// source, `None` at native resolution: the engine puts it on its
    /// `Grid` domain as is, and EDR tells the client (#1436).
    pub coarsened: Option<Box<GridResolution>>,
}

impl AreaGridAxes {
    /// `(nx, ny)`.
    pub fn dims(&self) -> (usize, usize) {
        (self.x.len(), self.y.len())
    }

    /// Row-major cell index of `(ix, iy)` — `iy * nx + ix`, the layout of
    /// [`QueryPolygon::cell_mask`] and of a `[y, x]` NdArray.
    pub fn index(&self, ix: usize, iy: usize) -> usize {
        iy * self.x.len() + ix
    }
}

thread_local! {
    /// `(answers, extra parameters, fewer parameters)` of the [`AreaShare`]
    /// scope in force.
    static AREA_SHARE: Cell<(usize, usize, usize)> = const { Cell::new((1, 0, 0)) };
}

/// A scope telling [`QueryPolygon::fit_grid`] that the area answers an
/// engine computes on this thread are not the whole response (#1436), so a
/// grid fitted to the value budget alone would fit the answer but not the
/// response, and turn a request that fits at a coarser grid into a 400:
///
/// - [`AreaShare::answers`]: the response joins this many answers like the
///   next one (a `datetime` list's instants, each queried alone), so each
///   gets that share of the budget and every instant the same grid;
/// - [`AreaShare::extra_parameters`]: the response carries this many ranges
///   more than the engine is asked for (the derived parameters a wrapper
///   adds after the engine answers, less the inputs it drops);
/// - [`AreaShare::derived`]: a wrapper adds `added` ranges and drops
///   `dropped` of the engine's. A grid is fitted for the ranges it adds
///   beyond those it drops, as `extra_parameters`; [`check_position_budget`]
///   counts the response's ranges exactly, fewer ones included.
///
/// The scopes nest (answers multiply, parameters add) and restore the
/// previous one on drop or unwind; like [`crate::deadline::enter`] the
/// guard must stay on the thread that made it, which is the thread the
/// engine's synchronous query runs on.
pub struct AreaShare {
    previous: (usize, usize, usize),
    /// What this scope set, which its drop expects to find: a guard
    /// dropped before one made after it would restore a stale scope.
    set: (usize, usize, usize),
    _thread: PhantomData<Rc<()>>,
}

impl AreaShare {
    /// The response holds `answers` answers like the next one.
    pub fn answers(answers: usize) -> Self {
        let previous = AREA_SHARE.get();
        Self::enter(
            previous,
            (
                previous.0.saturating_mul(answers.max(1)),
                previous.1,
                previous.2,
            ),
        )
    }

    /// Each answer gains `parameters` ranges after the engine returns it.
    pub fn extra_parameters(parameters: usize) -> Self {
        Self::derived(parameters, 0)
    }

    /// Each answer gains `added` ranges after the engine returns it and
    /// loses `dropped` of those the engine answered: a wrapper's derived
    /// parameters and the inputs only they asked for.
    pub fn derived(added: usize, dropped: usize) -> Self {
        let previous = AREA_SHARE.get();
        Self::enter(
            previous,
            (
                previous.0,
                previous.1.saturating_add(added.saturating_sub(dropped)),
                previous.2.saturating_add(dropped.saturating_sub(added)),
            ),
        )
    }

    fn enter(previous: (usize, usize, usize), set: (usize, usize, usize)) -> Self {
        AREA_SHARE.set(set);
        Self {
            previous,
            set,
            _thread: PhantomData,
        }
    }
}

impl Drop for AreaShare {
    fn drop(&mut self) {
        // Scopes end innermost first; an unwind drops them in that order
        // too, so only a misuse trips this, never a panic elsewhere.
        if !std::thread::panicking() {
            debug_assert_eq!(
                AREA_SHARE.get(),
                self.set,
                "AreaShare scopes dropped out of order"
            );
        }
        AREA_SHARE.set(self.previous);
    }
}

/// Cells of a `span`-wide axis at `res` per cell: one when `res` is not a
/// positive number, saturating for an absurdly fine one.
fn native_cells(span: f64, res: f64) -> usize {
    if !(res.is_finite() && res > 0.0) {
        return 1;
    }
    ((span / res).ceil() as usize).max(1)
}

/// Cells per axis of the cap before #1436 (`MAX_AREA_DIM`). While that
/// capped grid fits the budget, no axis of an area grid is coarser than it
/// was; past it, that grid is what is coarsened ([`fit_dims`]).
const OLD_AREA_AXIS: usize = 256;

/// The largest `nx × ny ≤ cells` grid, each axis at most its native count
/// (#1436): the native grid when it fits, else a coarsened one that never
/// answers worse than the old 256-cell cap did and moves on smoothly where
/// the cap refused.
///
/// - While the old cap's grid (each axis's native count, at most 256) fits
///   `cells`, the native grid is coarsened as evenly as whole cells allow
///   ([`even_dims`]), and the capped grid is the floor of each axis: even
///   coarsening alone would take a strip's short axis far below it (256 ×
///   4000 native cells at 15 layers to 65 × 1025, where the cap gave
///   256 × 256), so such an axis keeps its capped count and the other takes
///   what the budget leaves (256 × 260).
/// - Past it, where the cap answered a 400, the capped grid itself is
///   coarsened evenly, so one more layer moves each axis by about what the
///   budget moves, never from the floor down to the even pick at once: the
///   strip at 16 layers is 250 × 250, not 63 × 992.
fn fit_dims(native_x: usize, native_y: usize, cells: usize) -> (usize, usize) {
    let (native_x, native_y, cells) = (native_x.max(1), native_y.max(1), cells.max(1));
    if native_x.saturating_mul(native_y) <= cells {
        return (native_x, native_y);
    }
    let (capped_x, capped_y) = (native_x.min(OLD_AREA_AXIS), native_y.min(OLD_AREA_AXIS));
    if capped_x.saturating_mul(capped_y) > cells {
        return even_dims(capped_x, capped_y, cells);
    }
    let (mut nx, mut ny) = even_dims(native_x, native_y, cells);
    if nx < capped_x {
        nx = capped_x;
        ny = (cells / nx).min(native_y);
    }
    if ny < capped_y {
        ny = capped_y;
        nx = (cells / ny).min(native_x);
    }
    (nx, ny)
}

/// The largest `nx × ny ≤ cells` grid coarsening `native_x` × `native_y`
/// (which do not fit) by as even a factor on both axes as whole cells
/// allow, so the cells keep its aspect. Rounding hurts the axis with fewer
/// cells most: both roundings of it are tried, the other axis taking what
/// the budget leaves, and the more even pair wins (on a tie the one with
/// more cells). An axis already at one cell stays there and the other takes
/// the whole budget.
fn even_dims(native_x: usize, native_y: usize, cells: usize) -> (usize, usize) {
    // The factor that coarsens both axes alike to exactly `cells`.
    let factor = (native_x as f64 * native_y as f64 / cells as f64).sqrt();
    let x_short = native_x <= native_y;
    let (short, long) = if x_short {
        (native_x, native_y)
    } else {
        (native_y, native_x)
    };
    let ideal = short as f64 / factor;
    let unevenness = |(s, l): (usize, usize)| {
        let (fs, fl) = (short as f64 / s as f64, long as f64 / l as f64);
        fs.max(fl) / fs.min(fl)
    };
    let (s, l) = [ideal.floor(), ideal.ceil()]
        .into_iter()
        .map(|s| {
            let s = (s as usize).clamp(1, short);
            (s, (cells / s).clamp(1, long))
        })
        .filter(|&(s, l)| s.saturating_mul(l) <= cells)
        .min_by(|&a, &b| {
            unevenness(a)
                .total_cmp(&unevenness(b))
                .then((b.0 * b.1).cmp(&(a.0 * a.1)))
        })
        .unwrap_or((1, cells.min(long)));
    if x_short {
        (s, l)
    } else {
        (l, s)
    }
}

impl QueryPolygon {
    /// The bbox's longitude and latitude spans in degrees, across the
    /// antimeridian when it crosses it.
    fn spans(&self) -> (f64, f64) {
        let Bbox {
            west,
            south,
            east,
            north,
        } = self.bbox;
        let lon_span = if self.bbox.crosses_antimeridian() {
            east + 360.0 - west
        } else {
            east - west
        };
        (lon_span, north - south)
    }

    /// The area grid of a source with cells `res_lon_deg` × `res_lat_deg`
    /// degrees (a projected source's mean cell size; a non-positive or
    /// non-finite value is one cell along that axis), for an answer of
    /// `timesteps` × `parameters` ranges: the one helper every engine that
    /// samples an area onto a CRS84 grid calls (#1436). See
    /// [`AreaGridAxes`] for its shape.
    ///
    /// Native resolution whenever the response fits [`MAX_AREA_VALUES`]
    /// and, for a polygon that is not a rectangle, the mask fits
    /// [`MAX_MASK_EDGE_TESTS`]. Past either budget the grid is coarsened
    /// evenly to the largest that fits both ([`fit_dims`]), and
    /// [`AreaGridAxes::coarsened`] says so. The response counted is the
    /// engine's answer under the [`AreaShare`] scope in force. Only when
    /// not even one cell fits (more timesteps × parameters than the budget,
    /// or more polygon vertices than the mask budget) is it the
    /// `QueryTooLarge` of [`check_area_budget`] / [`check_mask_budget`].
    pub fn fit_grid(
        &self,
        res_lon_deg: f64,
        res_lat_deg: f64,
        timesteps: usize,
        parameters: usize,
    ) -> Result<AreaGridAxes, DataServerError> {
        let (answers, extra, _) = AREA_SHARE.get();
        let timesteps = timesteps.max(1).saturating_mul(answers.max(1));
        let parameters = parameters.max(1).saturating_add(extra);
        // Even one cell costs a value per timestep and parameter.
        check_area_budget(timesteps, 1, 1, parameters)?;
        let mut cells = MAX_AREA_VALUES / timesteps.saturating_mul(parameters);
        if !self.is_rectangle() {
            check_mask_budget(1, self)?;
            cells = cells.min(MAX_MASK_EDGE_TESTS / self.vertex_count().max(1));
        }
        let (lon_span, lat_span) = self.spans();
        let native = self.native_dims(res_lon_deg, res_lat_deg);
        let (nx, ny) = fit_dims(native.0, native.1, cells);
        let mut axes = self.grid_axes(nx, ny);
        if (nx, ny) != native {
            axes.coarsened = Some(Box::new(GridResolution {
                native: [res_lon_deg, res_lat_deg],
                served: [lon_span / nx as f64, lat_span / ny as f64],
            }));
        }
        Ok(axes)
    }

    /// `(nx, ny)`: the cells of a source `res_lon_deg` × `res_lat_deg`
    /// degrees across the bbox, a partial cell counting whole (a
    /// non-positive or non-finite size is one cell): the native grid
    /// [`Self::fit_grid`] starts from. An engine answering its native cells
    /// whatever their count (GeoTIFF) takes its grid from this and
    /// [`Self::grid_axes`], so the shared formula cannot drift.
    pub fn native_dims(&self, res_lon_deg: f64, res_lat_deg: f64) -> (usize, usize) {
        let (lon_span, lat_span) = self.spans();
        (
            native_cells(lon_span, res_lon_deg),
            native_cells(lat_span, res_lat_deg),
        )
    }

    /// The cell-centre axes of exactly `nx` × `ny` cells (each at least
    /// one) over the bbox, as [`AreaGridAxes`] lays them out, with no budget
    /// and no `coarsened`: [`Self::fit_grid`]'s axes, and those of an
    /// engine that chooses its own cell counts.
    pub fn grid_axes(&self, nx: usize, ny: usize) -> AreaGridAxes {
        let (nx, ny) = (nx.max(1), ny.max(1));
        let (lon_span, lat_span) = self.spans();
        let (west, north) = (self.bbox.west, self.bbox.north);
        let cell_w = lon_span / nx as f64;
        let cell_h = lat_span / ny as f64;
        AreaGridAxes {
            x: ascending_longitudes(
                (0..nx)
                    .map(|ix| west + (ix as f64 + 0.5) * cell_w)
                    .collect(),
                west,
                cell_w,
            ),
            y: (0..ny)
                .map(|iy| north - (iy as f64 + 0.5) * cell_h)
                .collect(),
            coarsened: None,
        }
    }

    /// Which cells of `axes` an area query should fill — see
    /// [`Self::mask_cells`] (row-major, `iy * nx + ix`).
    pub fn cell_mask(&self, axes: &AreaGridAxes) -> Vec<bool> {
        self.mask_cells(&axes.x, &axes.y)
    }

    /// Which cells of a regular grid with centre axes `x` and `y` (either
    /// orientation; row-major `iy * nx + ix`) an area query should fill:
    /// `true` where the cell centre is inside the polygon. When no centre is
    /// inside — a sliver, an L, or a ring smaller than one cell whose bbox
    /// collapsed to a single cell the shape misses — the cells nearest each
    /// polygon vertex (within one cell spacing, see the rounding note in the
    /// body) are used instead, so a small-but-real shape still returns its
    /// data instead of a false "no cell inside" 404 (#671). A rectangle
    /// (the bbox form) instead keeps every cell whose footprint, halfway to
    /// its neighbours, intersects it, without a ring walk and without the
    /// fallback (#966); bound the rest with [`check_mask_budget`].
    pub fn mask_cells(&self, x: &[f64], y: &[f64]) -> Vec<bool> {
        self.mask_native_cells(x, y, None)
    }

    /// [`Self::mask_cells`] over the nodes of a native grid `native = (dx,
    /// dy)` degrees apart. Only a rectangle uses it: an axis of a single node
    /// then has its native cell as footprint, not the whole bbox — GRIB's
    /// lone edge node when a bbox is clamped at a regional grid's edge.
    pub fn mask_native_cells(&self, x: &[f64], y: &[f64], native: Option<(f64, f64)>) -> Vec<bool> {
        let (nx, ny) = (x.len(), y.len());
        let spacing = |axis: &[f64], lo: f64, hi: f64| -> f64 {
            if axis.len() > 1 {
                (axis[1] - axis[0]).abs().max(f64::EPSILON)
            } else {
                (hi - lo).abs().max(f64::EPSILON)
            }
        };
        let hx = spacing(x, self.bbox.west, self.bbox.east);
        let hy = spacing(y, self.bbox.south, self.bbox.north);
        if self.is_rectangle() {
            // A cell is in when its footprint intersects the bbox, per axis:
            // no ring walk. An engine's native axes may reach past the bbox
            // (GRIB's enclosing nodes), and a cell lying wholly outside it is
            // outside the area (/req/edr/coords-response A, #966). Longitude
            // modulo 360, so a seam-crossing bbox and an axis in another turn
            // agree; a hair of slack keeps a footprint computed onto an edge.
            // The answer is final: the footprints tile the grid, so a
            // rectangle on it always meets one, and the vertex fallback's
            // full cell of tolerance would put back a cell wholly outside.
            let Bbox {
                west,
                south,
                east,
                north,
            } = self.bbox;
            let lon_span = if self.bbox.crosses_antimeridian() {
                east + 360.0 - west
            } else {
                east - west
            };
            let (tx, ty) = (hx * 1e-9, hy * 1e-9);
            let x_in: Vec<bool> = x
                .iter()
                .zip(cell_footprints(x, native.map_or(hx, |(dx, _)| dx), true))
                .map(|(&lon, (lo, hi))| {
                    let d = (lon - west).rem_euclid(360.0);
                    (d + lo <= lon_span + tx && d + hi >= -tx) || d + hi - 360.0 >= -tx
                })
                .collect();
            let y_in: Vec<bool> = y
                .iter()
                .zip(cell_footprints(y, native.map_or(hy, |(_, dy)| dy), false))
                .map(|(&lat, (lo, hi))| lat + lo <= north + ty && lat + hi >= south - ty)
                .collect();
            return y_in
                .iter()
                .flat_map(|&y_in| x_in.iter().map(move |&x_in| x_in && y_in))
                .collect();
        }
        let mut mask: Vec<bool> = y
            .iter()
            .flat_map(|&yy| x.iter().map(move |&xx| (xx, yy)))
            .map(|(xx, yy)| self.contains(crs84_lon(xx), yy))
            .collect();
        if mask.iter().any(|&m| m) || nx == 0 || ny == 0 {
            return mask;
        }
        // One-cell tolerance from the axis spacing (a single-cell axis spans
        // the whole bbox): every vertex lies inside the grid footprint, whose
        // outermost centres are at most half a cell from its edge, so the
        // nearest centre is always within one cell — the tolerance only
        // rejects a vertex that is off the grid altogether. Half a cell would
        // let a vertex exactly on the bbox edge miss by rounding.
        let nearest = |axis: &[f64], v: f64, tol: f64| -> Option<usize> {
            axis.iter()
                .enumerate()
                .map(|(i, &c)| {
                    // Longitude distance modulo 360, so an axis running
                    // on past 180° still finds its cell.
                    let d = (c - v).abs() % 360.0;
                    (i, d.min(360.0 - d))
                })
                .filter(|&(_, d)| d <= tol)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
        };
        for &[vx, vy] in self.exterior.iter().chain(self.holes.iter().flatten()) {
            if let (Some(ix), Some(iy)) = (nearest(x, vx, hx), nearest(y, vy, hy)) {
                mask[iy * nx + ix] = true;
            }
        }
        mask
    }
}

/// Each cell's footprint along `axis` (either orientation) as `(lo, hi)`
/// offsets from its centre: halfway to each neighbour, so the footprints
/// tile the grid. An end cell mirrors its one neighbour; a lone cell spans
/// `single`. With `wrap` (longitude) a step is taken modulo 360, so an axis
/// a caller wrapped at the seam stays regular.
fn cell_footprints(axis: &[f64], single: f64, wrap: bool) -> Vec<(f64, f64)> {
    let step = |from: f64, to: f64| {
        let d = to - from;
        if wrap {
            (d + 180.0).rem_euclid(360.0) - 180.0
        } else {
            d
        }
    };
    let n = axis.len();
    (0..n)
        .map(|i| {
            let prev = i.checked_sub(1).map(|p| step(axis[i], axis[p]));
            let next = (i + 1 < n).then(|| step(axis[i], axis[i + 1]));
            let (prev, next) = match (prev, next) {
                (Some(prev), Some(next)) => (prev, next),
                (Some(prev), None) => (prev, -prev),
                (None, Some(next)) => (-next, next),
                (None, None) => (-single, single),
            };
            (prev.min(next) / 2.0, prev.max(next) / 2.0)
        })
        .collect()
}

/// Ray-casting point-in-polygon test for a single ring.
fn point_in_ring(x: f64, y: f64, ring: &[[f64; 2]]) -> bool {
    point_in_ring_by(x, y, ring, |lon| lon)
}

/// Where a point lies relative to a ring.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RingSide {
    Outside,
    Inside,
    /// Exactly on a segment (collinear and within its extent) — exact rather
    /// than tolerant on purpose: the case that matters is a coordinate
    /// round-tripped verbatim onto an edge.
    OnBoundary,
}

/// One walk of the ring: ray casting plus the on-segment test in the same
/// loop, so `contains` costs `vertices` edge tests per cell — the unit
/// [`check_mask_budget`] counts. Longitudes pass through `norm` (the
/// antimeridian frame; the caller normalises `x` the same way).
fn ring_side_by(x: f64, y: f64, ring: &[[f64; 2]], norm: impl Fn(f64) -> f64) -> RingSide {
    let n = ring.len();
    if n < 3 {
        return RingSide::Outside;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = (norm(ring[i][0]), ring[i][1]);
        let (xj, yj) = (norm(ring[j][0]), ring[j][1]);
        let cross = (xj - xi) * (y - yi) - (yj - yi) * (x - xi);
        if cross == 0.0 && x >= xi.min(xj) && x <= xi.max(xj) && y >= yi.min(yj) && y <= yi.max(yj)
        {
            return RingSide::OnBoundary;
        }
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    if inside {
        RingSide::Inside
    } else {
        RingSide::Outside
    }
}

/// [`point_in_ring`] with the ring's longitudes passed through `norm`; the
/// boundary counts as inside.
fn point_in_ring_by(x: f64, y: f64, ring: &[[f64; 2]], norm: impl Fn(f64) -> f64) -> bool {
    ring_side_by(x, y, ring, norm) != RingSide::Outside
}

/// Parse a WKT ring string (comma-separated `lon lat` pairs) into coordinate pairs.
fn parse_wkt_ring(ring_str: &str) -> Result<Vec<[f64; 2]>, DataServerError> {
    let points: Vec<&str> = ring_str.split(',').collect();
    if points.len() < 3 {
        return Err(DataServerError::InvalidParameter(
            "Polygon ring must have at least 3 coordinate pairs".into(),
        ));
    }
    if points.len() > MAX_WKT_VERTICES {
        return Err(DataServerError::InvalidParameter(format!(
            "Polygon ring has {} vertices, maximum is {}",
            points.len(),
            MAX_WKT_VERTICES
        )));
    }
    let mut coords = Vec::with_capacity(points.len());
    for point in &points {
        let parts: Vec<&str> = point.split_whitespace().collect();
        if parts.len() != 2 {
            return Err(DataServerError::InvalidParameter(format!(
                "Invalid coordinate pair: '{}'",
                point.trim()
            )));
        }
        let lon: f64 = parts[0].parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid longitude: {}", parts[0]))
        })?;
        let lat: f64 = parts[1].parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid latitude: {}", parts[1]))
        })?;
        if !lon.is_finite() || !lat.is_finite() {
            return Err(DataServerError::InvalidParameter(
                "Coordinates must be finite numbers".into(),
            ));
        }
        if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
            return Err(DataServerError::InvalidParameter(format!(
                "Coordinates out of range: lon={lon}, lat={lat}"
            )));
        }
        coords.push([lon, lat]);
    }
    Ok(coords)
}

/// The rings of a WKT `POLYGON`, from the text between its outer
/// parentheses: each ring in its own parentheses, the rings separated by
/// commas, whitespace optional around every token, as the Simple Feature
/// Access grammar writes it (#1491). Each ring's text is its coordinate
/// list, for [`parse_wkt_ring`]. Never empty on success.
fn split_wkt_rings(text: &str) -> Result<Vec<&str>, DataServerError> {
    let malformed = || {
        DataServerError::InvalidParameter(
            "Expected coords as POLYGON((lon1 lat1, lon2 lat2, ...)), \
             each ring in parentheses and the rings separated by commas"
                .into(),
        )
    };
    let mut rings = Vec::new();
    let mut rest = text;
    loop {
        let ring = rest.trim_start().strip_prefix('(').ok_or_else(malformed)?;
        let end = ring.find(')').ok_or_else(malformed)?;
        rings.push(&ring[..end]);
        // `end` is the byte index of an ASCII `)`, so `end + 1` is a char
        // boundary.
        rest = ring[end + 1..].trim_start();
        if rest.is_empty() {
            return Ok(rings);
        }
        rest = rest.strip_prefix(',').ok_or_else(malformed)?;
    }
}

/// Parse EDR area query coordinates into a polygon.
///
/// Accepts:
/// - `POLYGON((lon1 lat1, lon2 lat2, ...))` — single ring
/// - `POLYGON((exterior), (hole1), (hole2), ...)` — with holes
/// - `west,south,east,north` — bbox format (converted to rectangular polygon)
///
/// The `POLYGON` keyword matches in any case, and whitespace is optional
/// between every token, as Simple Feature Access - Part 1 writes WKT:
/// `POLYGON ((…))`, `polygon((…))`, `POLYGON( (…) , (…) )` (#1491).
/// `MULTIPOLYGON` and the Z/M tags are not accepted (#1048).
pub fn parse_area_coords(coords: &str) -> Result<QueryPolygon, DataServerError> {
    if coords.len() > MAX_WKT_LENGTH {
        return Err(DataServerError::InvalidParameter(format!(
            "Coordinates string too long ({} bytes, max {})",
            coords.len(),
            MAX_WKT_LENGTH
        )));
    }

    let trimmed = coords.trim();

    // WKT POLYGON: the keyword, matched by bytes, then `(`, the rings, `)`.
    // The numbers are parsed from the client's own text.
    if let Some(rings_text) = strip_wkt_prefix(trimmed, "POLYGON") {
        let rings = split_wkt_rings(rings_text)?;
        let exterior = parse_wkt_ring(rings[0])?;
        let holes = rings[1..]
            .iter()
            .copied()
            .map(parse_wkt_ring)
            .collect::<Result<Vec<_>, _>>()?;

        let bb = ring_bbox(&exterior);
        let bbox = Bbox::new(bb[0], bb[1], bb[2], bb[3]).map_err(DataServerError::InvalidBbox)?;

        return Ok(QueryPolygon {
            exterior,
            holes,
            bbox,
        });
    }

    // Try simple bbox format: west,south,east,north
    let parts: Vec<&str> = trimmed.split(',').collect();
    if parts.len() == 4 {
        let west: f64 = parts[0].trim().parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid west: {}", parts[0]))
        })?;
        let south: f64 = parts[1].trim().parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid south: {}", parts[1]))
        })?;
        let east: f64 = parts[2].trim().parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid east: {}", parts[2]))
        })?;
        let north: f64 = parts[3].trim().parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid north: {}", parts[3]))
        })?;
        let bbox = Bbox::new(west, south, east, north).map_err(DataServerError::InvalidBbox)?;
        let exterior = vec![
            [west, south],
            [east, south],
            [east, north],
            [west, north],
            [west, south],
        ];
        return Ok(QueryPolygon {
            exterior,
            holes: Vec::new(),
            bbox,
        });
    }

    Err(DataServerError::InvalidParameter(
        "Expected coords as POLYGON((lon1 lat1, lon2 lat2, ...)) or west,south,east,north".into(),
    ))
}

/// Parse an EDR position-query `coords` value.
///
/// **Returns `(lat, lon)` — latitude first**, matching the
/// position-query callers in `engine-odim` and `engine-geotiff`. Note
/// that `engine-grib`'s local `parse_coords` returns `(lon, lat)`; a
/// future migration of that engine onto this shared parser must
/// account for the swapped order.
///
/// Accepts WKT `POINT(lon lat)` (a leading space before `(` is
/// tolerated for PROJ-style input) and the bare `lon,lat` shorthand.
/// Longitude/latitude must be finite and within `±180` / `±90`, so a
/// transposed `lat,lon` pair fails loudly rather than querying a
/// nonsense location.
pub fn parse_point_coords(coords: &str) -> Result<(f64, f64), DataServerError> {
    let trimmed = coords.trim();

    let pair = if let Some(inner) = trimmed
        .strip_prefix("POINT(")
        .or_else(|| trimmed.strip_prefix("POINT ("))
        .and_then(|s| s.strip_suffix(')'))
    {
        inner.split_whitespace().collect::<Vec<_>>()
    } else {
        trimmed.split(',').map(str::trim).collect::<Vec<_>>()
    };

    if pair.len() != 2 {
        return Err(DataServerError::InvalidParameter(
            "Expected POINT(lon lat) or lon,lat format".into(),
        ));
    }
    let lon: f64 = pair[0].parse().map_err(|_| {
        DataServerError::InvalidParameter(format!("Invalid longitude: {}", pair[0]))
    })?;
    let lat: f64 = pair[1]
        .parse()
        .map_err(|_| DataServerError::InvalidParameter(format!("Invalid latitude: {}", pair[1])))?;
    if !lon.is_finite() || !lat.is_finite() {
        return Err(DataServerError::InvalidParameter(
            "Coordinates must be finite numbers".into(),
        ));
    }
    if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
        return Err(DataServerError::InvalidParameter(format!(
            "Coordinates out of range: lon={lon}, lat={lat}"
        )));
    }
    Ok((lat, lon))
}

/// Number of vertices of the polygon [`radius_polygon_wkt`] builds. 64
/// keeps the chord sag under 0.13 % of the radius (`1 - cos(π/64)`), well
/// below any engine's sampling resolution.
pub const RADIUS_POLYGON_VERTICES: usize = 64;

/// Build the WKT `POLYGON` approximating a geodesic circle of `radius_m`
/// metres around `(lon, lat)` — the shared translation of an EDR *radius*
/// query into the *area* query every engine already answers, so the two
/// query types cannot disagree about what "within" means.
///
/// Vertices are placed with [`crate::geo::destination_point`] (the same
/// spherical geodesy the radar engines use) at equal bearings, clockwise
/// from north, ring closed. Rejects a non-finite or non-positive radius,
/// a circle that would contain a pole, and one that would cross the
/// antimeridian: the resulting ring would fold over in lon/lat space and
/// no area engine handles a bbox that wraps (#667).
pub fn radius_polygon_wkt(lon: f64, lat: f64, radius_m: f64) -> Result<String, DataServerError> {
    if !radius_m.is_finite() || radius_m <= 0.0 {
        return Err(DataServerError::InvalidParameter(
            "Radius must be a finite, positive distance".into(),
        ));
    }
    if !lon.is_finite() || !lat.is_finite() || lon.abs() > 180.0 || lat.abs() > 90.0 {
        return Err(DataServerError::InvalidParameter(
            "Centre must be a finite lon/lat within ±180 / ±90".into(),
        ));
    }
    // Angular radius in degrees of latitude; a circle reaching a pole has
    // no single-ring lon/lat representation. The margin keeps every vertex
    // at least ~1 km from the pole, where longitude is ill-conditioned and
    // neighbouring vertices would otherwise get arbitrary longitudes that
    // the bbox-span check below cannot detect.
    const POLE_MARGIN_DEG: f64 = 0.01;
    let ang_deg = (radius_m / crate::geo::EARTH_RADIUS_M).to_degrees();
    if lat.abs() + ang_deg >= 90.0 - POLE_MARGIN_DEG {
        return Err(DataServerError::InvalidParameter(
            "Radius circle would contain a pole; use an area query instead".into(),
        ));
    }
    let ring: Vec<[f64; 2]> = (0..RADIUS_POLYGON_VERTICES)
        .map(|i| {
            let bearing = 360.0 * i as f64 / RADIUS_POLYGON_VERTICES as f64;
            let (x, y) = crate::geo::destination_point(lon, lat, radius_m, bearing);
            [x, y]
        })
        .collect();
    let bb = ring_bbox(&ring);
    if bb[2] - bb[0] > 180.0 {
        return Err(DataServerError::InvalidParameter(
            "Radius circle would cross the antimeridian; use an area query instead".into(),
        ));
    }
    let mut wkt = String::with_capacity(32 + 24 * (RADIUS_POLYGON_VERTICES + 1));
    wkt.push_str("POLYGON((");
    for (i, [x, y]) in ring.iter().chain(std::iter::once(&ring[0])).enumerate() {
        if i > 0 {
            wkt.push_str(", ");
        }
        wkt.push_str(&format!("{x} {y}"));
    }
    wkt.push_str("))");
    Ok(wkt)
}

/// Parse a WKT `LINESTRING(lon lat, lon lat, ...)` into a `Vec<(lon, lat)>`
/// (engine-friendly order — note `parse_point_coords` returns `(lat, lon)`
/// for legacy reasons; cross-section paths always carry `(lon, lat)` here).
///
/// A leading space before `(` is tolerated. `LINESTRINGZ` / `LINESTRINGM` /
/// `LINESTRINGZM` are rejected: this is the radar cross-section's parser,
/// whose path is 2-D (the along-path trajectory of the gridded engines
/// parses per-vertex z and time with [`crate::trajectory::TrajectoryPath`]).
/// At least two distinct nodes are required (a single node is not a path;
/// the position query covers that case).
pub fn parse_linestring_coords(coords: &str) -> Result<Vec<(f64, f64)>, DataServerError> {
    // Bound the input before any parsing so a 10 MB payload can't
    // allocate one `(f64, f64)` per comma before `TRAJECTORY_MAX_NODES`
    // (engine-odim) ever clamps the resampled path. Same limit as
    // `parse_area_coords`. Flagged by claude-review on PR #275.
    if coords.len() > MAX_WKT_LENGTH {
        return Err(DataServerError::InvalidParameter(format!(
            "LINESTRING geometry exceeds maximum length of {MAX_WKT_LENGTH} bytes"
        )));
    }
    let trimmed = coords.trim();

    // Reject Z/M variants explicitly so the error message points at the
    // dimensional mismatch rather than failing as "not a number".
    //
    // Compare bytes (not `&str` slices) — axum percent-decodes query
    // params into UTF-8, so a payload like `coords=LINESTRING%C3%A9(...)`
    // would arrive with a multibyte char straddling byte index 11 and a
    // `&str` slice at that index would panic (`byte index … is not a
    // char boundary`), crashing the handler with an unhandled 500.
    for variant in ["LINESTRINGZM", "LINESTRINGZ", "LINESTRINGM"] {
        if trimmed.len() >= variant.len()
            && trimmed.as_bytes()[..variant.len()].eq_ignore_ascii_case(variant.as_bytes())
        {
            return Err(DataServerError::InvalidParameter(format!(
                "{variant} is not supported — pass a plain 2-D LINESTRING(lon lat, lon lat, …)"
            )));
        }
    }

    let inner = strip_wkt_prefix(trimmed, "LINESTRING").ok_or_else(|| {
        DataServerError::InvalidParameter(
            "Expected WKT LINESTRING(lon lat, lon lat, …) geometry".into(),
        )
    })?;

    let mut nodes = Vec::new();
    for part in inner.split(',') {
        let tokens: Vec<&str> = part.split_whitespace().collect();
        if tokens.len() != 2 {
            return Err(DataServerError::InvalidParameter(format!(
                "LINESTRING node '{}' is not 'lon lat'",
                part.trim()
            )));
        }
        let lon: f64 = tokens[0].parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid longitude: {}", tokens[0]))
        })?;
        let lat: f64 = tokens[1].parse().map_err(|_| {
            DataServerError::InvalidParameter(format!("Invalid latitude: {}", tokens[1]))
        })?;
        if !lon.is_finite() || !lat.is_finite() {
            return Err(DataServerError::InvalidParameter(
                "LINESTRING coordinates must be finite".into(),
            ));
        }
        if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
            return Err(DataServerError::InvalidParameter(format!(
                "LINESTRING node out of range: lon={lon}, lat={lat}"
            )));
        }
        nodes.push((lon, lat));
    }

    if nodes.len() < 2 {
        return Err(DataServerError::InvalidParameter(
            "LINESTRING must have at least two nodes — use POINT(...) for a single location".into(),
        ));
    }
    // A LINESTRING whose nodes are all the same point produces a
    // zero-length path. Downstream `resample_path` would return two
    // identical composite tuples, and the rendered CoverageJSON `Section`
    // domain would carry duplicate `[t,x,y]` values — semantically
    // meaningless and prone to surprise clients. Reject early so the
    // caller can fix the request rather than receive a degenerate
    // coverage. (A LINESTRING with *some* repeated vertices and a
    // non-zero total length is still accepted.)
    let (lon0, lat0) = nodes[0];
    if nodes.iter().all(|&(lon, lat)| lon == lon0 && lat == lat0) {
        return Err(DataServerError::InvalidParameter(
            "LINESTRING nodes must not all be identical — use POINT(...) for a single location"
                .into(),
        ));
    }

    Ok(nodes)
}

/// Strip a leading `KEYWORD(` / `KEYWORD (` and the matching trailing `)`.
/// Case-insensitive on the keyword. Returns `None` when the input does not
/// match the wrapper shape.
fn strip_wkt_prefix<'a>(s: &'a str, keyword: &str) -> Option<&'a str> {
    if s.len() < keyword.len() + 2 {
        return None;
    }
    // Byte-level compare so a multibyte char straddling `keyword.len()`
    // doesn't panic (see the matching note in `parse_linestring_coords`).
    // `s.get(..keyword.len())` would also work; bytes are clearer here.
    if !s.as_bytes()[..keyword.len()].eq_ignore_ascii_case(keyword.as_bytes()) {
        return None;
    }
    // `keyword.len()` is the same byte count as
    // `s.as_bytes()[..keyword.len()]`, and the case-insensitive ASCII
    // match above proves those bytes are ASCII (a UTF-8 leading byte
    // never matches an ASCII keyword byte), so this str slice is on a
    // char boundary by construction.
    let after = s[keyword.len()..].trim_start();
    after
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
        .map(str::trim)
}

/// A typed property value. Keeps ds-core free of serde_json.
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    String(String),
    Float(f64),
    Integer(i64),
    Bool(bool),
    Null,
    /// An ordered, **flat** list of scalar values (e.g. a radar site's measured
    /// quantities or sweep elevation angles). Elements are expected to be
    /// scalars or [`PropertyValue::Object`] records of scalars — engines do
    /// not nest `List`s, and the Features JSON serializer (which recurses) and
    /// the MVT tag encoder (which flattens to a joined string) both rely on
    /// shallow, engine-constructed nesting rather than a runtime depth guard.
    /// Engines accepting source arrays must check that every element is
    /// scalar before constructing a `List`.
    List(Vec<PropertyValue>),
    /// A small record of named scalar values, serialized as a JSON object —
    /// e.g. one `{term, value}` entry of a storm cell's signed significance
    /// breakdown (#650). Ordered pairs rather than a map, so serialization is
    /// deterministic and ETags do not churn. Engine-constructed and shallow
    /// like `List`: values are scalars. It never matches a property filter
    /// (there is no exact-string form to compare) and has no MVT tag form.
    Object(Vec<(String, PropertyValue)>),
}

impl PropertyValue {
    /// The string value, or `None` for any other variant.
    ///
    /// Deliberately strict — it does NOT stringify numbers. An engine reading
    /// a config-named property from a foreign collection wants a wrong
    /// property name to produce nothing (visible, diagnosable) rather than a
    /// plausible-looking rendering of the wrong field.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PropertyValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// The numeric value. Accepts both `Float` and `Integer`, since which one
    /// a JSON property decodes to depends on whether the source wrote a
    /// decimal point.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            PropertyValue::Float(v) => Some(*v),
            PropertyValue::Integer(v) => Some(*v as f64),
            _ => None,
        }
    }
}

/// A single feature with geometry and properties.
/// Geometry and properties are wrapped in `Arc` for cheap cloning
/// (pagination returns owned features, so clone cost matters at scale).
#[derive(Debug, Clone)]
pub struct Feature {
    pub id: String,
    pub geometry: Arc<Geometry>,
    pub properties: Arc<HashMap<String, PropertyValue>>,
    /// Where the feature leads beyond its own item and collection (#1143),
    /// e.g. a radar site's own collection. Usually empty.
    pub related: Vec<Related>,
}

/// A resource a feature leads to (#1143). Named, not addressed: an engine
/// knows neither the external base URL nor which API serves the resource,
/// so the API layer builds the URL, and leaves out a link it has no route
/// for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Related {
    pub target: RelatedTarget,
    /// What a person reads on the link, e.g. "Radar site collection".
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelatedTarget {
    /// The collection with this id, such as the per-site collection of a
    /// radar in a site inventory.
    Collection(String),
    /// The OGC API - EDR location with this id in the feature's own
    /// collection: a station is the location of the same id. Linked only
    /// when the collection is served by EDR.
    EdrLocation(String),
}

impl Related {
    /// A station's link to its own EDR location, the one of the same id.
    pub fn edr_location(id: &str) -> Self {
        Self {
            target: RelatedTarget::EdrLocation(id.to_owned()),
            title: "Station data (EDR location)".to_owned(),
        }
    }
}

/// Cached property-name catalog. Clone the Arc from an engine snapshot; do
/// not rebuild this on the request path. Names are sorted for discovery/errors.
pub type FilterableProperties = Arc<BTreeSet<String>>;

/// Build a property-name catalog at load/refresh time, including null values.
pub fn property_names<'a>(
    properties: impl IntoIterator<Item = &'a HashMap<String, PropertyValue>>,
) -> FilterableProperties {
    let names: BTreeSet<&str> = properties
        .into_iter()
        .flat_map(|p| p.keys().map(String::as_str))
        .collect();
    Arc::new(names.into_iter().map(String::from).collect())
}

/// One Part 1 property equality predicate, its value read once when it is
/// built, so matching a feature never splits or parses the value again.
///
/// Scalars use exact strings: a string property equals the whole value
/// (commas stay literal), a boolean `true` or `false`, a finite number its
/// canonical Rust `Display` form (`12`, `1.5`; never `012`, `1.50` or
/// `+12`). A number also matches any of the value's comma-separated
/// alternatives in that form: a numeric scalar could never have matched a
/// comma. A list matches when any element does; an absent, null, non-finite
/// or record value never matches.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyFilter {
    name: String,
    expected: String,
    /// The alternatives that are the canonical form of an `i64`, sorted.
    integers: Vec<i64>,
    /// The alternatives that are the canonical form of a finite `f64`, as
    /// bits, sorted: bitwise equality is canonical-form equality, and keeps
    /// `-0` apart from `0`.
    floats: Vec<u64>,
}

impl PropertyFilter {
    pub fn new(name: impl Into<String>, expected: impl Into<String>) -> Self {
        let expected = expected.into();
        let mut integers = Vec::new();
        let mut floats = Vec::new();
        for alternative in expected.split(',') {
            if let Ok(n) = alternative.parse::<i64>() {
                if n.to_string() == alternative {
                    integers.push(n);
                }
            }
            if let Ok(x) = alternative.parse::<f64>() {
                if x.is_finite() && x.to_string() == alternative {
                    floats.push(x.to_bits());
                }
            }
        }
        integers.sort_unstable();
        integers.dedup();
        floats.sort_unstable();
        floats.dedup();
        Self {
            name: name.into(),
            expected,
            integers,
            floats,
        }
    }

    /// Whether `properties` has the property with a matching value.
    pub fn matches(&self, properties: &HashMap<String, PropertyValue>) -> bool {
        properties
            .get(&self.name)
            .is_some_and(|value| self.matches_value(value))
    }

    /// Whether `value` matches, whatever property holds it.
    pub fn matches_value(&self, value: &PropertyValue) -> bool {
        match value {
            PropertyValue::String(s) => *s == self.expected,
            PropertyValue::Integer(n) => self.integers.binary_search(n).is_ok(),
            // Only finite values are listed, so NaN and ±∞ never match.
            PropertyValue::Float(x) => self.floats.binary_search(&x.to_bits()).is_ok(),
            PropertyValue::Bool(b) => self.expected == if *b { "true" } else { "false" },
            PropertyValue::List(values) => values.iter().any(|v| self.matches_value(v)),
            // A record has no canonical string to compare against; engines
            // keep record-valued properties out of their filterables.
            PropertyValue::Null | PropertyValue::Object(_) => false,
        }
    }
}

/// The Part 1 property filters of one query ([`FeatureQuery::
/// property_filters`]), ANDed, repeated names included. An engine builds it
/// once per query, before its loop over candidate features, and tests each
/// candidate with [`matches`](Self::matches) (stored properties, before
/// building a [`Feature`]) or [`matches_feature`](Self::matches_feature).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PropertyFilters(Vec<PropertyFilter>);

impl PropertyFilters {
    pub fn new(filters: &[(String, String)]) -> Self {
        Self(
            filters
                .iter()
                .map(|(name, expected)| PropertyFilter::new(name.as_str(), expected.as_str()))
                .collect(),
        )
    }

    /// Whether `properties` pass every filter (always, with none).
    pub fn matches(&self, properties: &HashMap<String, PropertyValue>) -> bool {
        self.0.iter().all(|filter| filter.matches(properties))
    }

    /// Whether `feature`'s properties pass every filter.
    pub fn matches_feature(&self, feature: &Feature) -> bool {
        self.matches(&feature.properties)
    }
}

/// A page of features with pagination metadata.
#[derive(Debug, Clone)]
pub struct FeaturePage {
    pub features: Vec<Feature>,
    /// Every feature the query matches, before paging: the response's
    /// `numberMatched`. `None` when the engine does not know it without a
    /// count it will not run (engine-postgis events past their last page,
    /// #503); the response then leaves `numberMatched` out, which OGC API
    /// Features permits. Offset-paged engines always know it.
    pub number_matched: Option<usize>,
    pub number_returned: usize,
    pub next_offset: Option<usize>,
    /// The next page's [`FeatureQuery::cursor`], for an engine that pages by
    /// cursor ([`crate::feature_engine::FeatureEngine::pages_by_cursor`],
    /// #503): `Some` while more features match, and then `next_offset` is
    /// `None`. Always `None` from an engine that pages by offset.
    pub next_cursor: Option<String>,
}

/// Bounding box: west, south, east, north.
/// Supports antimeridian-crossing bboxes where west > east (OGC API Features §7.15.3).
#[derive(Debug, Clone, Copy)]
pub struct Bbox {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

impl Bbox {
    pub fn new(west: f64, south: f64, east: f64, north: f64) -> Result<Self, String> {
        for v in [west, south, east, north] {
            if v.is_nan() || v.is_infinite() {
                return Err("bbox coordinates must be finite numbers".into());
            }
        }
        if !(-180.0..=180.0).contains(&west) || !(-180.0..=180.0).contains(&east) {
            return Err("bbox longitude out of range (-180..180)".into());
        }
        if south < -90.0 || north > 90.0 {
            return Err("bbox latitude out of range (-90..90)".into());
        }
        if south > north {
            return Err("bbox south must be <= north".into());
        }
        // Note: west > east is valid — it indicates an antimeridian-crossing bbox.
        Ok(Self {
            west,
            south,
            east,
            north,
        })
    }

    /// Whether this bbox crosses the antimeridian (west > east).
    pub fn crosses_antimeridian(&self) -> bool {
        self.west > self.east
    }

    /// Check if a point falls within this bbox.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        let lon_ok = if self.crosses_antimeridian() {
            x >= self.west || x <= self.east
        } else {
            x >= self.west && x <= self.east
        };
        lon_ok && y >= self.south && y <= self.north
    }

    /// Check if this bbox intersects another bbox (as [west, south, east, north]).
    pub fn intersects_bbox(&self, other: &[f64; 4]) -> bool {
        let other_crosses = other[0] > other[2]; // other west > other east
        let lon_ok = match (self.crosses_antimeridian(), other_crosses) {
            (false, false) => {
                // Neither crosses: standard overlap test
                self.west <= other[2] && self.east >= other[0]
            }
            (true, false) => {
                // Self crosses, other doesn't: intersects unless other is entirely in the gap
                !(other[2] < self.west && other[0] > self.east)
            }
            (false, true) => {
                // Other crosses, self doesn't: intersects unless self is entirely in the gap
                !(self.east < other[0] && self.west > other[2])
            }
            (true, true) => {
                // Both cross: always intersects (they share the antimeridian region)
                true
            }
        };
        lon_ok && self.south <= other[3] && self.north >= other[1]
    }
}

/// A datetime interval with optional open bounds. An instant is
/// `start == end`. Comparable and hashable so a cache can key on the
/// selection a query filtered by (vector tiles, #946).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DatetimeInterval {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
}

/// Query parameters for feature retrieval.
#[derive(Debug, Clone)]
pub struct FeatureQuery {
    pub bbox: Option<Bbox>,
    pub limit: usize,
    pub offset: usize,
    pub datetime: Option<DatetimeInterval>,
    /// Sort terms in precedence order, empty for the engine's natural order.
    ///
    /// Engines that advertise sortables via [`crate::feature_engine::
    /// FeatureEngine::sortables`] MUST apply this BEFORE `offset`/`limit` —
    /// sorting a page after slicing it silently returns the wrong rows.
    /// [`sort_features`] does it correctly; call that rather than hand-rolling.
    pub sortby: Vec<SortKey>,
    /// Exact property predicates, applied before counting, sorting and paging.
    /// An engine reads them through [`PropertyFilters::new`], once per query.
    pub property_filters: Vec<(String, String)>,
    /// Where a page starts for an engine that pages by cursor (#503): the
    /// previous page's [`FeaturePage::next_cursor`], opaque to the API layer;
    /// `None` for the first page. The API passes it only to an engine whose
    /// [`crate::feature_engine::FeatureEngine::pages_by_cursor`] is true, and
    /// with `offset` 0.
    pub cursor: Option<String>,
}

/// Sort direction for one [`SortKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

/// One sort term: a feature property and a direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    pub property: String,
    pub direction: SortDirection,
}

impl SortKey {
    pub fn ascending(property: impl Into<String>) -> Self {
        Self {
            property: property.into(),
            direction: SortDirection::Ascending,
        }
    }

    pub fn descending(property: impl Into<String>) -> Self {
        Self {
            property: property.into(),
            direction: SortDirection::Descending,
        }
    }
}

/// The JSON type of a sortable property's values, as the Sortables schema of
/// OGC API - Features Part 5 (Common Part 3) names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortableType {
    Number,
    Integer,
    String,
    Boolean,
    /// An instant, served as an RFC 3339 string of fixed width in UTC, so
    /// that its text order is its time order.
    DateTime,
}

impl SortableType {
    /// Whether `value` is what this type declares: engines' tests hold the
    /// features they serve to the sortables they advertise. A missing (null)
    /// value fits every type.
    pub fn admits(self, value: &PropertyValue) -> bool {
        match (self, value) {
            (_, PropertyValue::Null)
            | (Self::Number, PropertyValue::Float(_) | PropertyValue::Integer(_))
            | (Self::Integer, PropertyValue::Integer(_))
            | (Self::String, PropertyValue::String(_))
            | (Self::Boolean, PropertyValue::Bool(_)) => true,
            (Self::DateTime, PropertyValue::String(text)) => {
                text.ends_with('Z') && DateTime::parse_from_rfc3339(text).is_ok()
            }
            _ => false,
        }
    }
}

/// A property a feature collection can be sorted by
/// ([`FeatureEngine::sortables`](crate::feature_engine::FeatureEngine::sortables)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sortable {
    /// The property's name in the served features, and in `sortby`.
    pub name: &'static str,
    /// What the property is, for people, its unit in brackets.
    pub title: &'static str,
    pub value_type: SortableType,
}

impl Sortable {
    pub const fn new(name: &'static str, title: &'static str, value_type: SortableType) -> Self {
        Self {
            name,
            title,
            value_type,
        }
    }
}

/// Where a value type sorts relative to other types, so a mixed-type property
/// still yields a total order instead of an inconsistent comparator (which
/// would make `sort_by` misbehave rather than merely look odd).
fn type_rank(v: &PropertyValue) -> u8 {
    match v {
        PropertyValue::Bool(_) => 0,
        PropertyValue::Integer(_) | PropertyValue::Float(_) => 1,
        PropertyValue::String(_) => 2,
        PropertyValue::List(_) => 3,
        PropertyValue::Object(_) => 4,
        PropertyValue::Null => 5,
    }
}

/// Compare two present, non-null property values.
fn compare_present(a: &PropertyValue, b: &PropertyValue) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        // Integer and Float are one numeric domain: which one a value decodes
        // to depends on whether the source wrote a decimal point, and that
        // must not affect ordering.
        (PropertyValue::Integer(_) | PropertyValue::Float(_), _)
            if matches!(b, PropertyValue::Integer(_) | PropertyValue::Float(_)) =>
        {
            match (a.as_f64(), b.as_f64()) {
                // NaN can't participate in an ordering; treat as equal so the
                // comparator stays consistent and the id tie-break decides.
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
                _ => Ordering::Equal,
            }
        }
        (PropertyValue::String(x), PropertyValue::String(y)) => x.cmp(y),
        (PropertyValue::Bool(x), PropertyValue::Bool(y)) => x.cmp(y),
        // Lexicographic, not by length: same-length lists with different
        // contents would otherwise compare Equal and fall through to the
        // tie-break, which reads as "sorting silently did nothing" — the
        // failure this module is trying to eliminate. No engine advertises a
        // List sortable today, but this is the shared helper they all reuse.
        (PropertyValue::List(x), PropertyValue::List(y)) => x
            .iter()
            .zip(y.iter())
            .map(|(a, b)| compare_present(a, b))
            .find(|o| *o != Ordering::Equal)
            .unwrap_or_else(|| x.len().cmp(&y.len())),
        // Same reasoning, field by field: name first, then value.
        (PropertyValue::Object(x), PropertyValue::Object(y)) => x
            .iter()
            .zip(y.iter())
            .map(|((ka, va), (kb, vb))| ka.cmp(kb).then_with(|| compare_present(va, vb)))
            .find(|o| *o != Ordering::Equal)
            .unwrap_or_else(|| x.len().cmp(&y.len())),
        _ => type_rank(a).cmp(&type_rank(b)),
    }
}

/// Sort features by `sortby`, in place.
///
/// Two behaviours worth knowing, both deliberate:
///
/// - **Missing and null values sort last in BOTH directions.** A descending
///   sort on `significance` must not put the cells that have no score at the
///   top; "unknown" is not "highest". This means the direction flip applies
///   only to values that are actually present.
/// - **Ties break on feature id**, so paging over a sorted result set is
///   stable — without it, two equal-scoring features can swap places between
///   requests and a client paging through them would skip one and see the
///   other twice.
pub fn sort_features(features: &mut [Feature], sortby: &[SortKey]) {
    use std::cmp::Ordering;
    if sortby.is_empty() {
        return;
    }
    features.sort_by(|a, b| {
        for key in sortby {
            let av = a.properties.get(&key.property);
            let bv = b.properties.get(&key.property);
            let a_absent = matches!(av, None | Some(PropertyValue::Null));
            let b_absent = matches!(bv, None | Some(PropertyValue::Null));
            let ord = match (a_absent, b_absent) {
                (true, true) => Ordering::Equal,
                // Not reversed for descending: absent always sinks.
                (true, false) => return Ordering::Greater,
                (false, true) => return Ordering::Less,
                (false, false) => {
                    let o = compare_present(av.expect("present"), bv.expect("present"));
                    match key.direction {
                        SortDirection::Ascending => o,
                        SortDirection::Descending => o.reverse(),
                    }
                }
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a.id.cmp(&b.id)
    });
}

impl Default for FeatureQuery {
    fn default() -> Self {
        Self {
            bbox: None,
            limit: 100,
            offset: 0,
            datetime: None,
            sortby: Vec::new(),
            property_filters: Vec::new(),
            cursor: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches_property_filters(feature: &Feature, filters: &[(String, String)]) -> bool {
        PropertyFilters::new(filters).matches_feature(feature)
    }

    /// A filter's numeric alternatives are parsed when it is built: matching
    /// a number reads only the prepared sets, never the value text again.
    #[test]
    fn a_filter_reads_its_numeric_alternatives_once() {
        let mut filter = PropertyFilter::new("code", "5,1,3,1.5,03,+4,1e3,-0,NaN,inf,3, 6,");
        assert_eq!(filter.integers, [1, 3, 5]);
        let mut floats: Vec<u64> = [-0.0_f64, 1.0, 1.5, 3.0, 5.0]
            .iter()
            .map(|x| x.to_bits())
            .collect();
        floats.sort_unstable();
        assert_eq!(filter.floats, floats);
        // With the text gone, numbers still match as the value read: the
        // match no longer depends on splitting it per feature.
        filter.expected.clear();
        for (value, matched) in [
            (PropertyValue::Integer(3), true),
            (PropertyValue::Integer(4), false),
            (PropertyValue::Integer(6), false),
            (PropertyValue::Float(1.5), true),
            (PropertyValue::Float(-0.0), true),
            (PropertyValue::Float(0.0), false),
            (PropertyValue::Float(1000.0), false),
            (PropertyValue::Float(f64::NAN), false),
            (PropertyValue::Float(f64::INFINITY), false),
        ] {
            assert_eq!(filter.matches_value(&value), matched, "{value:?}");
        }
    }

    /// The prepared filter answers exactly as a comparison of the value
    /// text with each feature value's canonical form, the rule it replaces.
    #[test]
    fn a_prepared_filter_matches_as_the_value_text_reads() {
        fn by_text(value: &PropertyValue, expected: &str) -> bool {
            let numeric = |canonical: String| expected.split(',').any(|a| a == canonical);
            match value {
                PropertyValue::String(s) => s == expected,
                PropertyValue::Integer(n) => numeric(n.to_string()),
                PropertyValue::Float(x) => x.is_finite() && numeric(x.to_string()),
                PropertyValue::Bool(b) => b.to_string() == expected,
                PropertyValue::List(values) => values.iter().any(|v| by_text(v, expected)),
                PropertyValue::Null | PropertyValue::Object(_) => false,
            }
        }
        let values = [
            PropertyValue::Integer(0),
            PropertyValue::Integer(3),
            PropertyValue::Integer(-3),
            PropertyValue::Integer(i64::MAX),
            PropertyValue::Integer(i64::MIN),
            PropertyValue::Float(0.0),
            PropertyValue::Float(-0.0),
            PropertyValue::Float(3.0),
            PropertyValue::Float(1.5),
            PropertyValue::Float(0.1),
            PropertyValue::Float(1e21),
            PropertyValue::Float(5e-324),
            PropertyValue::Float(f64::MAX),
            PropertyValue::Float(f64::NAN),
            PropertyValue::Float(f64::NEG_INFINITY),
            PropertyValue::Bool(true),
            PropertyValue::Bool(false),
            PropertyValue::String("3,4".into()),
            PropertyValue::String(String::new()),
            PropertyValue::String("true".into()),
            PropertyValue::Null,
            PropertyValue::List(vec![
                PropertyValue::String("Met".into()),
                PropertyValue::Integer(2),
                PropertyValue::Float(1.5),
            ]),
            PropertyValue::Object(vec![("value".into(), PropertyValue::Integer(3))]),
        ];
        let mut texts: Vec<String> = [
            "", ",", "0", "-0", "3", "-3", "03", "+3", " 3", "3.0", "1.5", "1.50", "0.1", "1e21",
            "5e-324", "1,3,5", "1,,3", "3,4", "Met", "2", "true", "false", "True", "NaN", "inf",
            "-inf", "null",
        ]
        .map(String::from)
        .to_vec();
        texts.extend([
            i64::MAX.to_string(),
            i64::MIN.to_string(),
            1e21_f64.to_string(),
            5e-324_f64.to_string(),
            f64::MAX.to_string(),
            format!("7,{},8", i64::MIN),
            format!("{},1.5", 5e-324_f64),
        ]);
        for text in &texts {
            let filter = PropertyFilter::new("p", text.as_str());
            for value in &values {
                assert_eq!(
                    filter.matches_value(value),
                    by_text(value, text),
                    "{value:?} against {text:?}"
                );
            }
        }
    }

    #[test]
    fn numeric_alternatives_preserve_text_commas_and_and_between_predicates() {
        let f = feat(
            "f",
            vec![
                ("code", PropertyValue::Integer(3)),
                ("float", PropertyValue::Float(1.5)),
                ("text", PropertyValue::String("3,4".into())),
                (
                    "codes",
                    PropertyValue::List(vec![PropertyValue::Integer(3), PropertyValue::Integer(5)]),
                ),
            ],
        );
        let check =
            |key: &str, value: &str| matches_property_filters(&f, &[(key.into(), value.into())]);
        assert!(check("code", "1,3,5"));
        assert!(check("float", "1,1.5,2"));
        assert!(!check("float", "1,1.50,2"));
        assert!(!check("code", "1,03,5"));
        assert!(!check("code", "1, 3,5"));
        assert!(check("text", "3,4"));
        assert!(!check("text", "3"));
        assert!(!check("text", "1,3,4"));
        assert!(check("codes", "1,5"));
        assert!(!matches_property_filters(
            &f,
            &[("code".into(), "1,3,5".into()), ("code".into(), "4".into())]
        ));
    }

    #[test]
    fn property_filters_match_exact_scalars_lists_and_conjunctions() {
        let f = feat(
            "f",
            vec![
                ("text", PropertyValue::String("1; Wind".into())),
                ("int", PropertyValue::Integer(12)),
                ("float", PropertyValue::Float(1.5)),
                ("bool", PropertyValue::Bool(true)),
                ("null", PropertyValue::Null),
                ("nan", PropertyValue::Float(f64::NAN)),
                (
                    "list",
                    PropertyValue::List(vec![
                        PropertyValue::String("Met".into()),
                        PropertyValue::Integer(2),
                        PropertyValue::Null,
                    ]),
                ),
            ],
        );
        let check = |k: &str, v: &str| matches_property_filters(&f, &[(k.into(), v.into())]);
        assert!(matches_property_filters(&f, &[]));
        for (k, v) in [
            ("text", "1; Wind"),
            ("int", "12"),
            ("float", "1.5"),
            ("bool", "true"),
            ("list", "Met"),
            ("list", "2"),
        ] {
            assert!(check(k, v), "{k}={v}");
        }
        for (k, v) in [
            ("text", "wind"),
            ("text", "1; Wind "),
            ("int", "012"),
            ("float", "1.50"),
            ("bool", "True"),
            ("null", "null"),
            ("missing", ""),
            ("nan", "NaN"),
            ("list", "null"),
        ] {
            assert!(!check(k, v), "{k}={v}");
        }
        let mut filters = vec![
            ("text".into(), "1; Wind".into()),
            ("list".into(), "Met".into()),
            ("list".into(), "2".into()),
        ];
        assert!(matches_property_filters(&f, &filters));
        filters.push(("bool".into(), "false".into()));
        assert!(!matches_property_filters(&f, &filters));
    }

    #[test]
    fn records_never_match_a_property_filter() {
        // A `{term, value}` record has no exact-string form. Matching on a
        // field would invent a CQL-like semantics nothing documents.
        let record = |term: &str, value: f64| {
            PropertyValue::Object(vec![
                ("term".into(), PropertyValue::String(term.into())),
                ("value".into(), PropertyValue::Float(value)),
            ])
        };
        let f = feat(
            "f",
            vec![
                ("one", record("clutter", -0.4)),
                ("many", PropertyValue::List(vec![record("impact", 0.3)])),
            ],
        );
        let check = |k: &str, v: &str| matches_property_filters(&f, &[(k.into(), v.into())]);
        for (k, v) in [
            ("one", "clutter"),
            ("one", "-0.4"),
            ("many", "impact"),
            ("many", "0.3"),
        ] {
            assert!(!check(k, v), "{k}={v}");
        }
    }

    #[test]
    fn bbox_valid() {
        let bbox = Bbox::new(24.0, 60.0, 25.0, 61.0).unwrap();
        assert!(bbox.contains(24.5, 60.5));
        assert!(!bbox.contains(23.0, 60.5));
    }

    #[test]
    fn bbox_rejects_nan() {
        assert!(Bbox::new(f64::NAN, 60.0, 25.0, 61.0).is_err());
    }

    #[test]
    fn bbox_rejects_infinity() {
        assert!(Bbox::new(f64::INFINITY, 60.0, 25.0, 61.0).is_err());
    }

    #[test]
    fn bbox_antimeridian_crossing() {
        // west > east = antimeridian-crossing bbox (e.g., Russia to Alaska)
        let bbox = Bbox::new(170.0, -10.0, -170.0, 10.0).unwrap();
        assert!(bbox.crosses_antimeridian());
        assert!(bbox.contains(175.0, 0.0)); // east of antimeridian
        assert!(bbox.contains(-175.0, 0.0)); // west of antimeridian
        assert!(!bbox.contains(0.0, 0.0)); // in the gap
    }

    #[test]
    fn bbox_antimeridian_intersects() {
        let bbox = Bbox::new(170.0, -10.0, -170.0, 10.0).unwrap();
        // Feature bbox near antimeridian should intersect
        assert!(bbox.intersects_bbox(&[175.0, -5.0, 179.0, 5.0]));
        assert!(bbox.intersects_bbox(&[-179.0, -5.0, -175.0, 5.0]));
        // Feature bbox in the gap should not
        assert!(!bbox.intersects_bbox(&[0.0, -5.0, 10.0, 5.0]));
    }

    /// The geometry, not its envelope, decides (#687): a thin diagonal
    /// polygon's envelope covers boxes its body never touches.
    #[test]
    fn geometry_intersects_bbox_by_shape_not_envelope() {
        let ring = |pts: &[(f64, f64)]| pts.iter().map(|&(x, y)| [x, y]).collect::<Vec<_>>();
        // A thin band along the diagonal from (0, 0) to (10, 10).
        let diagonal = Geometry::Polygon {
            exterior: ring(&[
                (0.0, 0.0),
                (1.0, 0.0),
                (10.0, 9.0),
                (10.0, 10.0),
                (9.0, 10.0),
                (0.0, 1.0),
                (0.0, 0.0),
            ]),
            holes: vec![],
        };
        let b = |w, s, e, n| Bbox::new(w, s, e, n).unwrap();
        // Inside the envelope, off the band: no.
        assert!(!diagonal.intersects_bbox(&b(7.0, 1.0, 9.0, 3.0)));
        // Crossing the band with no vertex inside: yes (an edge crosses).
        assert!(diagonal.intersects_bbox(&b(4.0, 4.5, 6.0, 5.5)));
        // Wholly inside the band: yes (no vertex or edge in the box).
        assert!(diagonal.intersects_bbox(&b(4.9, 4.9, 5.1, 5.1)));
        // Containing the whole polygon: yes.
        assert!(diagonal.intersects_bbox(&b(-1.0, -1.0, 11.0, 11.0)));

        // A box inside a hole touches nothing; one straddling its edge does.
        let donut = Geometry::Polygon {
            exterior: ring(&[
                (0.0, 0.0),
                (10.0, 0.0),
                (10.0, 10.0),
                (0.0, 10.0),
                (0.0, 0.0),
            ]),
            holes: vec![ring(&[
                (3.0, 3.0),
                (7.0, 3.0),
                (7.0, 7.0),
                (3.0, 7.0),
                (3.0, 3.0),
            ])],
        };
        assert!(!donut.intersects_bbox(&b(4.0, 4.0, 6.0, 6.0)));
        assert!(donut.intersects_bbox(&b(2.0, 4.0, 4.0, 6.0)));

        // Points are in or out; a null geometry never matches.
        assert!(Geometry::Point { x: 5.0, y: 5.0 }.intersects_bbox(&b(4.0, 4.0, 6.0, 6.0)));
        assert!(!Geometry::Point { x: 7.0, y: 5.0 }.intersects_bbox(&b(4.0, 4.0, 6.0, 6.0)));
        assert!(!Geometry::Null.intersects_bbox(&b(-180.0, -90.0, 180.0, 90.0)));
    }

    /// A box crossing the antimeridian is its two halves.
    #[test]
    fn geometry_intersects_an_antimeridian_bbox() {
        let seam = Bbox::new(170.0, 10.0, -170.0, 20.0).unwrap();
        let square = |w: f64, e: f64| Geometry::Polygon {
            exterior: vec![[w, 12.0], [e, 12.0], [e, 18.0], [w, 18.0], [w, 12.0]],
            holes: vec![],
        };
        assert!(square(172.0, 175.0).intersects_bbox(&seam));
        assert!(square(-175.0, -172.0).intersects_bbox(&seam));
        assert!(!square(0.0, 10.0).intersects_bbox(&seam));
        assert!(Geometry::Point { x: 179.5, y: 15.0 }.intersects_bbox(&seam));
        assert!(!Geometry::Point { x: 150.0, y: 15.0 }.intersects_bbox(&seam));
    }

    #[test]
    fn bbox_rejects_reversed_lat() {
        assert!(Bbox::new(24.0, 61.0, 25.0, 60.0).is_err());
    }

    #[test]
    fn bbox_rejects_out_of_range() {
        assert!(Bbox::new(-200.0, 60.0, 25.0, 61.0).is_err());
        assert!(Bbox::new(24.0, -100.0, 25.0, 61.0).is_err());
    }

    #[test]
    fn null_geometry_bbox_is_none() {
        assert!(Geometry::Null.bbox().is_none());
    }

    #[test]
    fn null_geometry_centroid_is_none() {
        assert!(Geometry::Null.centroid().is_none());
    }

    #[test]
    fn point_geometry_bbox() {
        let g = Geometry::Point { x: 24.0, y: 60.0 };
        assert_eq!(g.bbox(), Some([24.0, 60.0, 24.0, 60.0]));
    }

    // --- Point-in-polygon tests ---

    #[test]
    fn point_in_simple_square() {
        let ring = vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [0.0, 10.0],
            [0.0, 0.0],
        ];
        assert!(point_in_ring(5.0, 5.0, &ring));
        assert!(!point_in_ring(15.0, 5.0, &ring));
        assert!(!point_in_ring(5.0, -1.0, &ring));
    }

    #[test]
    fn point_in_triangle() {
        let ring = vec![[0.0, 0.0], [10.0, 0.0], [5.0, 10.0], [0.0, 0.0]];
        assert!(point_in_ring(5.0, 3.0, &ring));
        assert!(!point_in_ring(1.0, 9.0, &ring)); // outside the triangle
    }

    #[test]
    fn query_polygon_with_hole() {
        let poly = QueryPolygon {
            exterior: vec![
                [0.0, 0.0],
                [20.0, 0.0],
                [20.0, 20.0],
                [0.0, 20.0],
                [0.0, 0.0],
            ],
            holes: vec![vec![
                [5.0, 5.0],
                [15.0, 5.0],
                [15.0, 15.0],
                [5.0, 15.0],
                [5.0, 5.0],
            ]],
            bbox: Bbox::new(0.0, 0.0, 20.0, 20.0).unwrap(),
        };
        assert!(poly.contains(2.0, 2.0)); // inside exterior, outside hole
        assert!(!poly.contains(10.0, 10.0)); // inside hole
        assert!(!poly.contains(25.0, 10.0)); // outside bbox
    }

    // --- WKT parsing tests ---

    #[test]
    fn parse_polygon_wkt() {
        let poly = parse_area_coords("POLYGON((0 0, 10 0, 10 10, 0 10, 0 0))").unwrap();
        assert_eq!(poly.exterior.len(), 5);
        assert!(poly.holes.is_empty());
        assert!(poly.contains(5.0, 5.0));
        assert!(!poly.contains(15.0, 5.0));
    }

    #[test]
    fn parse_polygon_with_hole_wkt() {
        let poly = parse_area_coords(
            "POLYGON((0 0, 20 0, 20 20, 0 20, 0 0),(5 5, 15 5, 15 15, 5 15, 5 5))",
        )
        .unwrap();
        assert_eq!(poly.exterior.len(), 5);
        assert_eq!(poly.holes.len(), 1);
        assert!(poly.contains(2.0, 2.0));
        assert!(!poly.contains(10.0, 10.0)); // in the hole
    }

    #[test]
    fn parse_bbox_format() {
        let poly = parse_area_coords("0,0,10,10").unwrap();
        assert_eq!(poly.exterior.len(), 5); // rectangular polygon
        assert!(poly.contains(5.0, 5.0));
        assert!(!poly.contains(15.0, 5.0));
    }

    #[test]
    fn parse_rejects_too_long() {
        let long_str = "x".repeat(MAX_WKT_LENGTH + 1);
        assert!(parse_area_coords(&long_str).is_err());
    }

    #[test]
    fn parse_rejects_too_few_points() {
        assert!(parse_area_coords("POLYGON((0 0, 1 1))").is_err());
    }

    #[test]
    fn parse_rejects_out_of_range_coords() {
        assert!(parse_area_coords("POLYGON((0 0, 200 0, 200 10, 0 10, 0 0))").is_err());
    }

    /// The exterior, holes and bbox of a parsed polygon.
    type PolygonParts = (Vec<[f64; 2]>, Vec<Vec<[f64; 2]>>, [f64; 4]);

    /// [`PolygonParts`] of `coords`, for comparing two spellings
    /// (`QueryPolygon` has no `PartialEq`).
    fn polygon_parts(coords: &str) -> PolygonParts {
        let poly = parse_area_coords(coords).unwrap_or_else(|e| panic!("{coords:?}: {e}"));
        let b = poly.bbox;
        (
            poly.exterior,
            poly.holes,
            [b.west, b.south, b.east, b.north],
        )
    }

    /// #1491: WKT allows whitespace between every token (Simple Feature
    /// Access - Part 1), and the keyword in any case. Every spelling parses
    /// to the compact form's polygon, numbers taken verbatim.
    #[test]
    fn spaced_polygon_spellings_parse_like_the_compact_form() {
        let compact =
            "POLYGON((24.123456789012345 60, 26 60, 26 61, 24 61, 24.123456789012345 60))";
        let ring = "24.123456789012345 60, 26 60, 26 61, 24 61, 24.123456789012345 60";
        let expected = polygon_parts(compact);
        assert_eq!(expected.0[0], [24.123456789012345, 60.0]);
        for spelling in [
            format!("POLYGON (({ring}))"),
            format!("polygon (({ring}))"),
            format!("polygon(({ring}))"),
            format!("Polygon(({ring}))"),
            format!("POLYGON( ({ring}) )"),
            format!("POLYGON ( ( {ring} ) )"),
            format!("  POLYGON\t((\n{ring}\n))  "),
            "POLYGON(( 24.123456789012345  60 ,26 60,  26 61 , 24 61,24.123456789012345 60 ))"
                .to_string(),
        ] {
            assert_eq!(polygon_parts(&spelling), expected, "{spelling:?}");
        }
    }

    /// #1491: rings separated by `), (` (with whitespace), the way shapely,
    /// GEOS and QGIS write holes, parse like `),(`.
    #[test]
    fn spaced_polygon_holes_parse_like_the_compact_form() {
        let outer = "0 0, 20 0, 20 20, 0 20, 0 0";
        let hole1 = "5 5, 8 5, 8 8, 5 8, 5 5";
        let hole2 = "12 12, 15 12, 15 15, 12 15, 12 12";
        let expected = polygon_parts(&format!("POLYGON(({outer}),({hole1}),({hole2}))"));
        assert_eq!(expected.1.len(), 2);
        for spelling in [
            format!("POLYGON (({outer}), ({hole1}), ({hole2}))"),
            format!("POLYGON(({outer}), ({hole1}),({hole2}))"),
            format!("POLYGON (({outer}) , ({hole1}) , ({hole2}))"),
            format!("polygon ( ( {outer} ) ,( {hole1} ),\n( {hole2} ) )"),
        ] {
            assert_eq!(polygon_parts(&spelling), expected, "{spelling:?}");
        }
        let one_hole = polygon_parts(&format!("POLYGON (({outer}), ({hole1}))"));
        assert_eq!(
            one_hole,
            polygon_parts(&format!("POLYGON(({outer}),({hole1}))"))
        );
        assert_eq!(one_hole.1.len(), 1);
    }

    /// #1491: malformed polygons stay a 400, never a panic, including a
    /// non-ASCII character next to the keyword or straddling its end.
    #[test]
    fn malformed_polygons_are_bad_requests() {
        let ring = "24 60, 26 60, 26 61, 24 60";
        let hole = "25 60.2, 25.5 60.2, 25.5 60.5, 25 60.2";
        for coords in [
            format!("POLYGON(({ring})"),
            format!("POLYGON ({ring})"),
            format!("POLYGON({ring})"),
            format!("POLYGON(({ring})) x"),
            format!("POLYGON(({ring}) x)"),
            format!("POLYGON(({ring}),)"),
            format!("POLYGON(({ring}), )"),
            format!("POLYGON(({ring}) ({hole}))"),
            format!("POLYGON(({ring});({hole}))"),
            format!("POLYGON((({ring})))"),
            format!("POLYGON(({ring}), (25 60.2, 25.5 60.2))"),
            format!("POLYGON(({ring}), {hole})"),
            "POLYGON()".to_string(),
            "POLYGON ( )".to_string(),
            "POLYGON(())".to_string(),
            "POLYGON ((), ())".to_string(),
            "POLYGON".to_string(),
            "POLYGON EMPTY".to_string(),
            "POLYGON((24 60 26 60, 26 61, 24 60))".to_string(),
            // Out of scope here, still refused (#1048).
            "POLYGON Z((20 60 500, 21 60 500, 21 61 500, 20 60 500))".to_string(),
            format!("MULTIPOLYGON((({ring})))"),
            // Non-ASCII next to, inside, or straddling the keyword's end.
            format!("POLYGON\u{e9}(({ring}))"),
            format!("\u{e9}POLYGON(({ring}))"),
            format!("POLYGO\u{e9}(({ring}))"),
            format!("POLYGO\u{20ac}(({ring}))"),
            format!("POLYG\u{e9}N(({ring}))"),
            "POLYGON((24 60\u{e9}, 26 60, 26 61, 24 60))".to_string(),
            format!("POLYGON(({ring})\u{e9})"),
            "POLYGO\u{e9}".to_string(),
        ] {
            match parse_area_coords(&coords) {
                Err(e) => assert_eq!(
                    e.class(),
                    crate::error::ErrorClass::BadRequest,
                    "{coords:?}: {e}"
                ),
                Ok(poly) => panic!("{coords:?} parsed: {poly:?}"),
            }
        }
    }

    #[test]
    fn parse_point_coords_accepts_wkt_and_bare_pair() {
        // WKT, with and without the PROJ-style space before `(`.
        assert_eq!(
            parse_point_coords("POINT(10.5 56.0)").unwrap(),
            (56.0, 10.5)
        );
        assert_eq!(
            parse_point_coords("POINT (10.5 56.0)").unwrap(),
            (56.0, 10.5)
        );
        // Bare `lon,lat` shorthand, surrounding whitespace tolerated.
        assert_eq!(parse_point_coords("10.5, 56.0").unwrap(), (56.0, 10.5));
        assert_eq!(parse_point_coords("  -3.2,48.7 ").unwrap(), (48.7, -3.2));
    }

    #[test]
    fn parse_point_coords_rejects_malformed_and_out_of_range() {
        assert!(parse_point_coords("POINT(10.5)").is_err());
        assert!(parse_point_coords("10.5").is_err());
        assert!(parse_point_coords("a,b").is_err());
        assert!(parse_point_coords("10.5,56.0,3").is_err());
        // Out-of-range so a transposed lat,lon pair fails loudly.
        assert!(parse_point_coords("200.0, 10.0").is_err());
        assert!(parse_point_coords("POINT(10 91)").is_err());
        // Non-finite.
        assert!(parse_point_coords("NaN, 10.0").is_err());
        assert!(parse_point_coords("inf, 10.0").is_err());
    }

    #[test]
    fn parse_linestring_accepts_two_or_more_nodes() {
        let nodes = parse_linestring_coords("LINESTRING(10 50, 11 51)").unwrap();
        assert_eq!(nodes, vec![(10.0, 50.0), (11.0, 51.0)]);

        let nodes =
            parse_linestring_coords("linestring ( 24.94 60.17 , 25.5 60.5 , 26.0 61.0 )").unwrap();
        assert_eq!(nodes.len(), 3);
        assert!((nodes[2].0 - 26.0).abs() < 1e-9);
    }

    #[test]
    fn parse_linestring_rejects_z_and_m_variants() {
        for s in [
            "LINESTRINGZ(10 50 0, 11 51 100)",
            "LINESTRINGM(10 50 0, 11 51 1)",
            "LINESTRINGZM(10 50 0 1, 11 51 100 2)",
        ] {
            let err = parse_linestring_coords(s).unwrap_err();
            assert!(
                format!("{err:?}").contains("not supported"),
                "expected Z/M-rejected error, got {err:?}"
            );
        }
    }

    #[test]
    fn parse_linestring_rejects_single_node_and_malformed() {
        assert!(parse_linestring_coords("LINESTRING(10 50)").is_err());
        assert!(parse_linestring_coords("LINESTRING(10, 50)").is_err());
        assert!(parse_linestring_coords("POINT(10 50)").is_err());
        assert!(parse_linestring_coords("LINESTRING(200 50, 11 51)").is_err());
        assert!(parse_linestring_coords("LINESTRING(NaN 50, 11 51)").is_err());
    }

    /// A multibyte UTF-8 character straddling the prefix length byte must
    /// not panic. Caught by claude-review on PR #275 — `&str[..N]` is
    /// byte-indexed, so a `LINESTRINGé(...)` input would crash the
    /// handler with `byte index … is not a char boundary`.
    #[test]
    fn parse_linestring_handles_multibyte_prefix_collision() {
        // `é` is 2 bytes, landing at byte index 10 — exactly where the
        // length check would slice a `LINESTRINGZ` prefix.
        let res = parse_linestring_coords("LINESTRINGé(10 50, 11 51)");
        assert!(res.is_err(), "non-LINESTRING prefix must error, not panic");
        // And the prefix check itself must not crash on this input.
        assert!(parse_linestring_coords("LINESTRING\u{1F600}(0 0, 1 1)").is_err());
    }

    /// `LINESTRING(24 60, 24 60)` is a zero-length path — every along-path
    /// node maps to the same `(t, lon, lat)` tuple, producing a degenerate
    /// `Section` coverage. Reject early so the caller knows.
    /// A LINESTRING payload longer than `MAX_WKT_LENGTH` is rejected
    /// without allocating one `(f64, f64)` per comma. Mirrors
    /// `parse_rejects_too_long` for polygons; caught by claude-review.
    #[test]
    fn parse_linestring_rejects_too_long_payload() {
        // ~30 KB of valid LINESTRING content. Length-cap fires before
        // any per-node parsing — i.e. this completes instantly.
        let mut s = String::from("LINESTRING(");
        for i in 0..5_000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str("0 0");
        }
        s.push(')');
        assert!(s.len() > MAX_WKT_LENGTH);
        assert!(parse_linestring_coords(&s).is_err());
    }

    #[test]
    fn parse_linestring_rejects_all_identical_nodes() {
        let err = parse_linestring_coords("LINESTRING(24 60, 24 60)").unwrap_err();
        assert!(format!("{err:?}").contains("identical"));
        // Three identical nodes — same outcome.
        assert!(parse_linestring_coords("LINESTRING(1 2, 1 2, 1 2)").is_err());
        // A LINESTRING with *some* duplicates but a non-zero length is
        // accepted — the resample step handles the geometry fine.
        assert!(parse_linestring_coords("LINESTRING(1 2, 1 2, 2 3)").is_ok());
    }

    /// Square (0,0)-(10,10) with a square hole (4,4)-(6,6).
    fn holed() -> Geometry {
        Geometry::Polygon {
            exterior: vec![
                [0.0, 0.0],
                [10.0, 0.0],
                [10.0, 10.0],
                [0.0, 10.0],
                [0.0, 0.0],
            ],
            holes: vec![vec![
                [4.0, 4.0],
                [6.0, 4.0],
                [6.0, 6.0],
                [4.0, 6.0],
                [4.0, 4.0],
            ]],
        }
    }

    #[test]
    fn geometry_contains_respects_holes() {
        let g = holed();
        assert!(g.contains(1.0, 1.0), "inside the exterior");
        assert!(
            !g.contains(5.0, 5.0),
            "inside the hole is outside the polygon"
        );
        assert!(!g.contains(20.0, 20.0), "outside entirely");
    }

    #[test]
    fn geometry_contains_handles_multipolygon_and_degenerate_cases() {
        let multi = Geometry::MultiPolygon {
            polygons: vec![
                (
                    vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]],
                    vec![],
                ),
                (
                    vec![[5.0, 5.0], [6.0, 5.0], [6.0, 6.0], [5.0, 6.0], [5.0, 5.0]],
                    vec![],
                ),
            ],
        };
        assert!(multi.contains(0.5, 0.5));
        assert!(multi.contains(5.5, 5.5), "any member polygon counts");
        assert!(!multi.contains(3.0, 3.0), "the gap between them is outside");

        // A Point contains nothing: an exact float match would be meaningless.
        assert!(!Geometry::Point { x: 1.0, y: 2.0 }.contains(1.0, 2.0));
        assert!(!Geometry::Null.contains(0.0, 0.0));
    }

    #[test]
    fn geometry_contains_agrees_with_query_polygon() {
        // The two containment paths must never disagree about "inside".
        let g = holed();
        let Geometry::Polygon { exterior, holes } = g.clone() else {
            unreachable!()
        };
        let bbox = Bbox::new(0.0, 0.0, 10.0, 10.0).unwrap();
        let q = QueryPolygon {
            exterior,
            holes,
            bbox,
        };
        for (x, y) in [(1.0, 1.0), (5.0, 5.0), (9.9, 9.9), (-1.0, 5.0), (4.5, 5.5)] {
            assert_eq!(
                g.contains(x, y),
                q.contains(x, y),
                "disagreement at ({x}, {y})"
            );
        }
    }

    #[test]
    fn property_accessors_are_strict_about_types() {
        assert_eq!(
            PropertyValue::String("Vantaa".into()).as_str(),
            Some("Vantaa")
        );
        assert_eq!(
            PropertyValue::Integer(5).as_str(),
            None,
            "no stringifying numbers"
        );
        assert_eq!(PropertyValue::Null.as_str(), None);

        // Both numeric variants read as f64: which one a JSON property
        // decodes to depends on whether the source wrote a decimal point.
        assert_eq!(PropertyValue::Integer(694_392).as_f64(), Some(694_392.0));
        assert_eq!(PropertyValue::Float(1.5).as_f64(), Some(1.5));
        assert_eq!(
            PropertyValue::String("5".into()).as_f64(),
            None,
            "no parsing strings"
        );
        assert_eq!(PropertyValue::Bool(true).as_f64(), None);
    }

    fn feat(id: &str, props: Vec<(&str, PropertyValue)>) -> Feature {
        Feature {
            id: id.into(),
            geometry: Arc::new(Geometry::Null),
            properties: Arc::new(props.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            related: Vec::new(),
        }
    }

    fn ids(fs: &[Feature]) -> Vec<&str> {
        fs.iter().map(|f| f.id.as_str()).collect()
    }

    #[test]
    fn sorts_ascending_and_descending() {
        let mut fs = vec![
            feat("b", vec![("score", PropertyValue::Float(0.5))]),
            feat("a", vec![("score", PropertyValue::Float(0.9))]),
            feat("c", vec![("score", PropertyValue::Float(0.1))]),
        ];
        sort_features(&mut fs, &[SortKey::ascending("score")]);
        assert_eq!(ids(&fs), ["c", "b", "a"]);
        sort_features(&mut fs, &[SortKey::descending("score")]);
        assert_eq!(ids(&fs), ["a", "b", "c"]);
    }

    #[test]
    fn missing_and_null_sort_last_in_both_directions() {
        // The operational case: "top cells by significance, descending" must
        // not surface the ones with no score. Unknown is not highest.
        let mut fs = vec![
            feat("null", vec![("score", PropertyValue::Null)]),
            feat("high", vec![("score", PropertyValue::Float(0.9))]),
            feat("absent", vec![]),
            feat("low", vec![("score", PropertyValue::Float(0.1))]),
        ];
        sort_features(&mut fs, &[SortKey::descending("score")]);
        assert_eq!(ids(&fs)[..2], ["high", "low"]);
        assert!(ids(&fs)[2..].contains(&"null") && ids(&fs)[2..].contains(&"absent"));

        sort_features(&mut fs, &[SortKey::ascending("score")]);
        assert_eq!(ids(&fs)[..2], ["low", "high"]);
        assert!(ids(&fs)[2..].contains(&"null") && ids(&fs)[2..].contains(&"absent"));
    }

    #[test]
    fn integer_and_float_share_one_numeric_order() {
        // Which variant a JSON property decodes to depends on whether the
        // source wrote a decimal point; it must not affect ordering.
        let mut fs = vec![
            feat("f", vec![("n", PropertyValue::Float(2.5))]),
            feat("i", vec![("n", PropertyValue::Integer(2))]),
            feat("g", vec![("n", PropertyValue::Float(10.0))]),
        ];
        sort_features(&mut fs, &[SortKey::ascending("n")]);
        assert_eq!(ids(&fs), ["i", "f", "g"]);
    }

    #[test]
    fn ties_break_on_id_so_paging_is_stable() {
        let mut fs = vec![
            feat("c", vec![("n", PropertyValue::Integer(1))]),
            feat("a", vec![("n", PropertyValue::Integer(1))]),
            feat("b", vec![("n", PropertyValue::Integer(1))]),
        ];
        sort_features(&mut fs, &[SortKey::descending("n")]);
        assert_eq!(
            ids(&fs),
            ["a", "b", "c"],
            "equal keys must order by id, not arbitrarily"
        );
        // Idempotent: re-sorting cannot reshuffle, or paging skips/duplicates.
        let first = ids(&fs).join(",");
        sort_features(&mut fs, &[SortKey::descending("n")]);
        assert_eq!(ids(&fs).join(","), first);
    }

    #[test]
    fn multi_key_precedence_is_left_to_right() {
        let mut fs = vec![
            feat(
                "x",
                vec![
                    ("a", PropertyValue::Integer(1)),
                    ("b", PropertyValue::Integer(2)),
                ],
            ),
            feat(
                "y",
                vec![
                    ("a", PropertyValue::Integer(1)),
                    ("b", PropertyValue::Integer(1)),
                ],
            ),
            feat(
                "z",
                vec![
                    ("a", PropertyValue::Integer(0)),
                    ("b", PropertyValue::Integer(9)),
                ],
            ),
        ];
        sort_features(
            &mut fs,
            &[SortKey::ascending("a"), SortKey::descending("b")],
        );
        assert_eq!(ids(&fs), ["z", "x", "y"]);
    }

    #[test]
    fn mixed_types_yield_a_total_order_not_a_panic() {
        // An inconsistent comparator makes sort_by misbehave, so every pair
        // must compare deterministically even when types differ.
        let mut fs = vec![
            feat("s", vec![("v", PropertyValue::String("a".into()))]),
            feat("n", vec![("v", PropertyValue::Integer(1))]),
            feat("b", vec![("v", PropertyValue::Bool(true))]),
            feat("o", vec![("v", PropertyValue::Object(vec![]))]),
            feat("l", vec![("v", PropertyValue::List(vec![]))]),
        ];
        sort_features(&mut fs, &[SortKey::ascending("v")]);
        assert_eq!(ids(&fs), ["b", "n", "s", "l", "o"]);
    }

    #[test]
    fn records_compare_field_by_field() {
        let record = |value: f64| {
            PropertyValue::Object(vec![
                ("term".into(), PropertyValue::String("impact".into())),
                ("value".into(), PropertyValue::Float(value)),
            ])
        };
        let mut fs = vec![
            feat("high", vec![("r", record(0.5))]),
            feat("low", vec![("r", record(-0.5))]),
        ];
        sort_features(&mut fs, &[SortKey::ascending("r")]);
        assert_eq!(ids(&fs), ["low", "high"]);
    }

    #[test]
    fn nan_does_not_destabilize_the_comparator() {
        let mut fs = vec![
            feat("nan", vec![("n", PropertyValue::Float(f64::NAN))]),
            feat("one", vec![("n", PropertyValue::Float(1.0))]),
        ];
        sort_features(&mut fs, &[SortKey::ascending("n")]);
        assert_eq!(fs.len(), 2);
    }

    #[test]
    fn lists_compare_lexicographically_not_by_length() {
        // Same length, different contents must not collapse to Equal — that
        // reads as "sorting did nothing".
        let mut fs = vec![
            feat(
                "b",
                vec![(
                    "l",
                    PropertyValue::List(vec![PropertyValue::Integer(1), PropertyValue::Integer(9)]),
                )],
            ),
            feat(
                "a",
                vec![(
                    "l",
                    PropertyValue::List(vec![PropertyValue::Integer(1), PropertyValue::Integer(2)]),
                )],
            ),
        ];
        sort_features(&mut fs, &[SortKey::ascending("l")]);
        assert_eq!(ids(&fs), ["a", "b"]);
        // A shorter prefix still orders before its extension.
        let mut fs = vec![
            feat(
                "long",
                vec![(
                    "l",
                    PropertyValue::List(vec![PropertyValue::Integer(1), PropertyValue::Integer(1)]),
                )],
            ),
            feat(
                "short",
                vec![("l", PropertyValue::List(vec![PropertyValue::Integer(1)]))],
            ),
        ];
        sort_features(&mut fs, &[SortKey::ascending("l")]);
        assert_eq!(ids(&fs), ["short", "long"]);
    }

    #[test]
    fn empty_sortby_leaves_order_untouched() {
        let mut fs = vec![
            feat("c", vec![("n", PropertyValue::Integer(1))]),
            feat("a", vec![("n", PropertyValue::Integer(2))]),
        ];
        sort_features(&mut fs, &[]);
        assert_eq!(ids(&fs), ["c", "a"]);
    }

    #[test]
    fn radius_polygon_contains_inside_and_excludes_outside() {
        let wkt = radius_polygon_wkt(24.9384, 60.1699, 10_000.0).unwrap();
        let poly = parse_area_coords(&wkt).unwrap();
        assert_eq!(poly.exterior.len(), RADIUS_POLYGON_VERTICES + 1);
        // Every vertex sits on the circle (spherical distance == radius).
        for [x, y] in &poly.exterior {
            let d = crate::geo::great_circle_distance_m(24.9384, 60.1699, *x, *y);
            assert!((d - 10_000.0).abs() < 1.0, "vertex at {d} m");
        }
        // Centre and a point at 0.9 r along an off-axis bearing are inside;
        // 1.1 r is outside — in every direction, not just along the axes.
        assert!(poly.contains(24.9384, 60.1699));
        for bearing in [17.0, 100.0, 203.0, 311.0] {
            let (xi, yi) = crate::geo::destination_point(24.9384, 60.1699, 9_000.0, bearing);
            let (xo, yo) = crate::geo::destination_point(24.9384, 60.1699, 11_000.0, bearing);
            assert!(poly.contains(xi, yi), "0.9 r at {bearing}° must be inside");
            assert!(
                !poly.contains(xo, yo),
                "1.1 r at {bearing}° must be outside"
            );
        }
    }

    #[test]
    fn antimeridian_polygon_contains_points_on_both_sides_of_the_seam() {
        let poly = parse_area_coords("170,10,-170,20").unwrap();
        assert!(poly.contains(175.0, 15.0));
        assert!(poly.contains(-175.0, 15.0));
        assert!(poly.contains(180.0, 15.0));
        assert!(!poly.contains(0.0, 15.0));
        assert!(!poly.contains(160.0, 15.0));
        assert!(!poly.contains(175.0, 25.0));
    }

    #[test]
    fn sample_grid_crosses_the_antimeridian() {
        let poly = parse_area_coords("170,10,-170,20").unwrap();
        assert!(poly.bbox.crosses_antimeridian());
        let axes = poly.fit_grid(5.0, 5.0, 1, 1).unwrap();
        // One ascending axis, on past 180° (#1679): CoverageJSON axis values
        // are monotonic.
        assert_eq!(axes.x, vec![172.5, 177.5, 182.5, 187.5]);
        assert_eq!(axes.y, vec![17.5, 12.5]);
        let mask = poly.cell_mask(&axes);
        assert!(mask.iter().all(|&m| m), "every centre lies in the bbox");
        // A cell lying wholly past the seam is within ±180°.
        let past = parse_area_coords("180,10,-170,20").unwrap();
        assert_eq!(past.fit_grid(5.0, 10.0, 1, 1).unwrap().x, [-177.5, -172.5]);
        let one_past = parse_area_coords("179,10,-160,20").unwrap();
        assert_eq!(one_past.grid_axes(1, 1).x, [-170.5]);
        // Coarsened to one cell: its centre is the seam itself.
        let one = poly.fit_grid(0.0, 0.0, 1, 1).unwrap();
        assert_eq!(one.x, vec![180.0]);
        assert!(poly.cell_mask(&one)[0]);
    }

    /// A polygon's mask reads the axis past 180° as the longitudes its
    /// vertices state, and so does the vertex fallback (#1679).
    #[test]
    fn a_polygon_masks_an_axis_past_the_antimeridian() {
        let ring = vec![[170.0, 10.0], [-170.0, 10.0], [-170.0, 20.0], [170.0, 10.0]];
        let poly = QueryPolygon {
            exterior: ring,
            holes: Vec::new(),
            bbox: Bbox::new(170.0, 10.0, -170.0, 20.0).unwrap(),
        };
        let axes = poly.grid_axes(4, 2);
        assert_eq!(axes.x, [172.5, 177.5, 182.5, 187.5]);
        assert_eq!(
            poly.cell_mask(&axes),
            [false, false, false, true, false, true, true, true]
        );
        // No centre inside: the cells nearest the vertices.
        let sliver = QueryPolygon {
            exterior: vec![
                [-179.0, 10.1],
                [-178.9, 10.1],
                [-178.9, 10.2],
                [-179.0, 10.1],
            ],
            holes: Vec::new(),
            bbox: Bbox::new(170.0, 10.0, -170.0, 20.0).unwrap(),
        };
        assert_eq!(
            sliver.mask_cells(&axes.x, &axes.y),
            [false, false, false, false, false, false, true, false]
        );
    }

    #[test]
    fn cell_mask_falls_back_to_vertex_cells_for_sub_cell_shapes() {
        // A ring (square with a square hole) whose bbox is one 1° cell and
        // whose bbox centre (10.5, 50.5) is inside the hole.
        let poly = parse_area_coords(
            "POLYGON((10 50, 11 50, 11 51, 10 51, 10 50),(10.2 50.2, 10.8 50.2, 10.8 50.8, 10.2 50.8, 10.2 50.2))",
        )
        .unwrap();
        let axes = poly.fit_grid(1.0, 1.0, 1, 1).unwrap();
        assert_eq!(axes.dims(), (1, 1));
        assert!(!poly.contains(axes.x[0], axes.y[0]));
        assert_eq!(poly.cell_mask(&axes), vec![true]);
        // At native resolution the centre test decides and no fallback fires.
        let fine = poly.fit_grid(0.1, 0.1, 1, 1).unwrap();
        let mask = poly.cell_mask(&fine);
        assert!(mask.iter().any(|&m| m) && !mask.iter().all(|&m| m));
    }

    #[test]
    fn mask_cells_vertex_fallback_on_a_multi_cell_grid() {
        // A 3° ring whose hole swallows every one of the 3×3 cell centres:
        // no centre is inside, so the fallback marks the cells nearest the
        // vertices — the four corners (outer and hole corners alike) — and
        // nothing else. Checked in both y orientations.
        let poly = parse_area_coords(
            "POLYGON((10 50, 13 50, 13 53, 10 53, 10 50),(10.1 50.1, 12.9 50.1, 12.9 52.9, 10.1 52.9, 10.1 50.1))",
        )
        .unwrap();
        let axes = poly.fit_grid(1.0, 1.0, 1, 1).unwrap();
        assert_eq!(axes.dims(), (3, 3));
        assert!(!axes
            .y
            .iter()
            .any(|&y| axes.x.iter().any(|&x| poly.contains(x, y))));
        let expect = |m: &[bool]| {
            assert_eq!(m.len(), 9);
            let on: Vec<usize> = (0..9).filter(|&i| m[i]).collect();
            assert_eq!(on, vec![0, 2, 6, 8], "corner cells only: {m:?}");
        };
        expect(&poly.cell_mask(&axes));
        let y_asc: Vec<f64> = axes.y.iter().rev().copied().collect();
        expect(&poly.mask_cells(&axes.x, &y_asc));
        // A vertex exactly on the bbox edge (all of them here) must not be
        // dropped by rounding — every vertex found a cell above.
    }

    #[test]
    fn polygon_boundary_is_inclusive_on_every_edge() {
        let rect = parse_area_coords("10,50,12,52").unwrap();
        assert!(rect.is_rectangle());
        for (x, y) in [
            (10.0, 51.0),
            (12.0, 51.0),
            (11.0, 50.0),
            (11.0, 52.0),
            (12.0, 52.0),
        ] {
            assert!(rect.contains(x, y), "({x}, {y}) on the edge is inside");
        }
        assert!(!rect.contains(12.0000001, 51.0));
        let tri = parse_area_coords("POLYGON((10 50, 12 50, 10 52, 10 50))").unwrap();
        assert!(!tri.is_rectangle());
        // Same four corners in bowtie order: self-intersecting, not a rectangle.
        let bowtie = parse_area_coords("POLYGON((10 50, 12 52, 12 50, 10 52, 10 50))").unwrap();
        assert!(!bowtie.is_rectangle());
        // Its two lobes (west and east) meet at the centre; the north and
        // south wedges are outside and must not be filled by a fast path.
        assert!(
            bowtie.contains(10.1, 51.0)
                && !bowtie.contains(11.0, 50.1)
                && !bowtie.contains(11.0, 51.9)
        );
        let ccw = parse_area_coords("POLYGON((10 50, 12 50, 12 52, 10 52, 10 50))").unwrap();
        let cw = parse_area_coords("POLYGON((10 50, 10 52, 12 52, 12 50, 10 50))").unwrap();
        assert!(ccw.is_rectangle() && cw.is_rectangle());
        assert!(tri.contains(11.0, 51.0), "on the hypotenuse");
        assert!(!tri.contains(11.0, 51.0000001));
        // Axes built inside a rectangle are all inside its mask.
        let axes = rect.fit_grid(0.5, 0.5, 1, 1).unwrap();
        assert!(rect.cell_mask(&axes).iter().all(|&m| m));
    }

    #[test]
    fn rectangle_mask_keeps_the_cells_whose_footprint_meets_the_bbox() {
        // GRIB's native axes enclose an unaligned bbox (#966): a node whose
        // cell, halfway to its neighbours, lies wholly outside the bbox is
        // outside the area, in both the bbox and WKT forms and either y
        // orientation.
        let (x, y) = ([0.0, 1.0, 2.0], [0.0, 1.0, 2.0]);
        let y_desc = [2.0, 1.0, 0.0];
        let on = |m: Vec<bool>| (0..m.len()).filter(|&i| m[i]).collect::<Vec<_>>();
        for coords in [
            "0.6,0.6,1.4,1.4",
            "POLYGON((0.6 0.6,1.4 0.6,1.4 1.4,0.6 1.4,0.6 0.6))",
        ] {
            let rect = parse_area_coords(coords).unwrap();
            assert!(rect.is_rectangle());
            assert_eq!(on(rect.mask_cells(&x, &y)), vec![4], "{coords}");
            assert_eq!(on(rect.mask_cells(&x, &y_desc)), vec![4], "{coords}");
        }
        // A footprint touching the bbox edge intersects it.
        let touching = parse_area_coords("0.5,0.5,1.5,1.5").unwrap();
        assert!(touching.mask_cells(&x, &y).iter().all(|&m| m));
        // Between two nodes: the cells the bbox lies in.
        let tiny = parse_area_coords("0.3,0.3,0.4,0.4").unwrap();
        assert_eq!(
            tiny.mask_cells(&[0.0, 1.0], &[0.0, 1.0]),
            vec![true, false, false, false]
        );
        let straddle = parse_area_coords("0.4,0.4,0.6,0.6").unwrap();
        assert!(straddle
            .mask_cells(&[0.0, 1.0], &[0.0, 1.0])
            .iter()
            .all(|&m| m));

        // The audit's case on a 0.25° grid: 24.2 misses the 24.0 cell
        // (23.875..24.125), 24.1 meets it.
        let quarter: Vec<f64> = (0..=12).map(|i| 23.5 + 0.25 * f64::from(i)).collect();
        let lat: Vec<f64> = (0..=12).map(|i| 59.5 + 0.25 * f64::from(i)).collect();
        for (coords, kept) in [
            ("24.2,60.2,25.8,61.8", 3..=9),
            ("24.1,60.1,25.9,61.9", 2..=10),
        ] {
            let mask = parse_area_coords(coords)
                .unwrap()
                .mask_cells(&quarter, &lat);
            let kept = &kept;
            let expect: Vec<bool> = (0..=12)
                .flat_map(|j| (0..=12).map(move |i| kept.contains(&i) && kept.contains(&j)))
                .collect();
            assert_eq!(mask, expect, "{coords}");
        }

        // A footprint computed onto an edge in floating point still meets
        // it: from −180 at 0.1°, 25.9's cell starts 7e-15 past 25.85.
        let rect = parse_area_coords("24.15,60.15,25.85,61.85").unwrap();
        for first in [0.0, -180.0] {
            let x: Vec<f64> = (0..=20)
                .map(|i| first + f64::from((24.0 - first) as i32 * 10 + i) * 0.1)
                .collect();
            let y: Vec<f64> = (600..=620).map(|i| f64::from(i) * 0.1).collect();
            let mask = rect.mask_cells(&x, &y);
            let row: Vec<bool> = (0..21).map(|i| mask[5 * 21 + i]).collect();
            let expect: Vec<bool> = (0..=20).map(|i| (1..=19).contains(&i)).collect();
            assert_eq!(row, expect, "x from {first}: 24.1..=25.9 only");
            assert_eq!(mask.iter().filter(|&&m| m).count(), 19 * 19);
        }
    }

    #[test]
    fn rectangle_mask_with_no_cell_meeting_it_stays_empty() {
        // #977 review: the footprint test is final for a rectangle. A bbox
        // past the last node by more than half a cell meets no footprint,
        // and the vertex fallback (a full cell of tolerance) must not put
        // the edge cell back.
        let axis = [0.0, 1.0, 2.0];
        let past = parse_area_coords("2.6,2.6,2.8,2.8").unwrap();
        assert!(past.mask_cells(&axis, &axis).iter().all(|&m| !m));
        // A lone node: its footprint is the bbox unless the native spacing
        // is given, which decides a bbox clamped at a grid's edge.
        let near = parse_area_coords("1.2,1.2,1.4,1.4").unwrap();
        let far = parse_area_coords("1.6,1.6,1.8,1.8").unwrap();
        assert_eq!(near.mask_cells(&[1.0], &[1.0]), vec![false]);
        assert_eq!(
            near.mask_native_cells(&[1.0], &[1.0], Some((1.0, 1.0))),
            vec![true]
        );
        assert_eq!(
            far.mask_native_cells(&[1.0], &[1.0], Some((1.0, 1.0))),
            vec![false]
        );
        // A non-rectangular polygon keeps its #671 vertex fallback.
        let tri = parse_area_coords("POLYGON((1.1 1.1,1.4 1.1,1.1 1.4,1.1 1.1))").unwrap();
        assert_eq!(tri.mask_cells(&[1.0], &[1.0]), vec![true]);
    }

    #[test]
    fn rectangle_mask_compares_longitude_modulo_360() {
        let y = [5.0, 10.0, 15.0, 20.0, 25.0];
        let y_in = [false, true, true, true, false];
        // Seam-crossing bboxes over 5° cells: at ±170 the centres are inside;
        // at ±171 they are not but their cells still reach in; at ±173 the
        // cells centred at ±170 no longer do.
        for (coords, x_in) in [
            (
                "170,10,-170,20",
                [false, true, true, true, true, true, false],
            ),
            (
                "171,10,-171,20",
                [false, true, true, true, true, true, false],
            ),
            (
                "173,10,-173,20",
                [false, false, true, true, true, false, false],
            ),
        ] {
            let seam = parse_area_coords(coords).unwrap();
            assert!(seam.is_rectangle() && seam.bbox.crosses_antimeridian());
            let expect: Vec<bool> = y_in
                .iter()
                .flat_map(|&yy| x_in.iter().map(move |&xx| xx && yy))
                .collect();
            // Wrapped into (−180, 180] and continuous through +180 alike.
            for x in [
                [165.0, 170.0, 175.0, 180.0, -175.0, -170.0, -165.0],
                [165.0, 170.0, 175.0, 180.0, 185.0, 190.0, 195.0],
            ] {
                assert_eq!(seam.mask_cells(&x, &y), expect, "{coords} {x:?}");
            }
        }
        // An axis a turn away from a bbox that does not cross the seam.
        let rect = parse_area_coords("-10,0,10,10").unwrap();
        assert_eq!(
            rect.mask_cells(&[340.0, 350.0, 360.0, 370.0, 380.0], &[5.0]),
            vec![false, true, true, true, false]
        );
    }

    #[test]
    fn mask_budget_bounds_cells_times_vertices() {
        let rect = parse_area_coords("10,50,12,52").unwrap();
        assert!(
            check_mask_budget(usize::MAX, &rect).is_ok(),
            "rectangles are free"
        );
        let tri = parse_area_coords("POLYGON((10 50, 12 50, 10 52, 10 50))").unwrap();
        assert!(check_mask_budget(1_000_000, &tri).is_ok());
        assert!(matches!(
            check_mask_budget(MAX_MASK_EDGE_TESTS / tri.vertex_count() + 1, &tri),
            Err(DataServerError::QueryTooLarge(_))
        ));
    }

    /// #1501: a station area holds at most `MAX_AREA_POINT_COVERAGES`
    /// stations; one more is the 400 naming the cap.
    #[test]
    fn area_station_count_is_bounded_by_the_coverage_cap() {
        assert!(check_area_station_count(0).is_ok());
        assert!(check_area_station_count(MAX_AREA_POINT_COVERAGES).is_ok());
        match check_area_station_count(MAX_AREA_POINT_COVERAGES + 1) {
            Err(DataServerError::QueryTooLarge(msg)) => {
                assert!(msg.contains("100000 stations"), "{msg}");
                assert!(msg.contains("narrow the polygon"), "{msg}");
            }
            other => panic!("expected QueryTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn area_budget_rejects_over_limit() {
        assert!(check_area_budget(4, 256, 256, 3).is_ok());
        assert!(matches!(
            check_area_budget(4, 256, 256, 4),
            Err(DataServerError::QueryTooLarge(_))
        ));
        assert!(
            check_area_budget(usize::MAX, 2, 2, 2).is_err(),
            "no overflow"
        );
    }

    #[test]
    fn sample_grid_axes_match_resolution_and_orientation() {
        let poly = parse_area_coords("POLYGON((10 50, 12 50, 12 51, 10 51, 10 50))").unwrap();
        let axes = poly.fit_grid(0.5, 0.25, 1, 1).unwrap();
        assert_eq!(axes.x, vec![10.25, 10.75, 11.25, 11.75]);
        assert_eq!(axes.y, vec![50.875, 50.625, 50.375, 50.125]);
        assert_eq!(axes.coarsened, None);
        // Degenerate resolution → one cell at the bbox centre, which is
        // the source's one cell, not a coarsened grid.
        let one = poly.fit_grid(0.0, f64::NAN, 1, 1).unwrap();
        assert_eq!((one.x, one.y), (vec![11.0], vec![50.5]));
        assert_eq!(one.coarsened, None);
    }

    /// #1436: native resolution whenever the answer fits the budget — the
    /// issue's whole 0.0625° model domain (1360 × 640 cells, far past the
    /// old 256 per axis) and a grid of exactly the budget included.
    #[test]
    fn fit_grid_answers_native_while_it_fits() {
        let domain = parse_area_coords("POLYGON((-23 30,62 30,62 70,-23 70,-23 30))").unwrap();
        let axes = domain.fit_grid(0.0625, 0.0625, 1, 1).unwrap();
        assert_eq!(axes.dims(), (1360, 640));
        assert_eq!(axes.coarsened, None);
        assert!((axes.x[1] - axes.x[0] - 0.0625).abs() < 1e-12);
        let exact = parse_area_coords("0,0,10,10").unwrap();
        let axes = exact.fit_grid(0.01, 0.01, 1, 1).unwrap();
        assert_eq!(axes.dims(), (1000, 1000));
        assert_eq!(axes.coarsened, None);
        // Two parameters halve the cells that fit: now it is coarsened.
        assert!(exact
            .fit_grid(0.01, 0.01, 1, 2)
            .unwrap()
            .coarsened
            .is_some());
    }

    /// Past the budget the grid is the largest that fits, coarsened by the
    /// same factor on both axes, and says so.
    #[test]
    fn fit_grid_coarsens_evenly_past_the_budget() {
        let rect = parse_area_coords("0,0,40,20").unwrap();
        // 4000 × 2000 native cells, 8 M.
        let axes = rect.fit_grid(0.01, 0.01, 1, 1).unwrap();
        assert_eq!(axes.dims(), (1414, 707));
        let r = axes.coarsened.expect("coarsened");
        assert_eq!(r.native, [0.01, 0.01]);
        assert_eq!(r.served, [40.0 / 1414.0, 20.0 / 707.0]);
        let (fx, fy) = (r.served[0] / r.native[0], r.served[1] / r.native[1]);
        assert!((fx / fy - 1.0).abs() < 1e-3, "even: {fx} vs {fy}");
        // The served step is the axes' own spacing.
        assert!((axes.x[1] - axes.x[0] - r.served[0]).abs() < 1e-12);
        assert!((axes.y[0] - axes.y[1] - r.served[1]).abs() < 1e-12);
        // Timesteps × parameters share the budget. While the old capped grid,
        // 256 × 256 here, fits, the native aspect is kept; past it, the
        // capped grid's.
        for (timesteps, parameters) in [(4, 1), (2, 3), (24, 2), (999, 1)] {
            let axes = rect.fit_grid(0.01, 0.01, timesteps, parameters).unwrap();
            let (nx, ny) = axes.dims();
            let layers = timesteps * parameters;
            assert!(layers * nx * ny <= MAX_AREA_VALUES);
            assert!(
                layers * (nx + 1) * (ny + 1) > MAX_AREA_VALUES,
                "the largest even grid: {nx} × {ny}"
            );
            let aspect = nx as f64 / ny as f64;
            let kept = if layers * 256 * 256 <= MAX_AREA_VALUES {
                2.0
            } else {
                1.0
            };
            assert!((aspect - kept).abs() < 0.1 * kept, "{layers}: {nx} × {ny}");
        }
    }

    /// Every answer that fitted the old 256-per-axis cap still fits, and no
    /// axis comes back coarser than the cap answered it: fitting to the
    /// budget never refuses a request the cap served, nor serves it worse.
    /// Strips are where even coarsening alone fell short of the cap: 256 ×
    /// 4000 at 15 layers gave 65 × 1025, 36 000 × 256 gave 3030 × 22,
    /// 100 × 36 000 at 39 layers 8 × 3205, and 100 × 300 at 39 layers fewer
    /// cells in all, 92 × 278.
    #[test]
    fn fit_grid_serves_at_least_the_old_capped_grid() {
        let rect = parse_area_coords("0,-50,100,50").unwrap();
        let natives = [
            1, 10, 100, 125, 200, 255, 256, 257, 300, 1000, 4000, 36_000, 100_000,
        ];
        for nx0 in natives {
            for ny0 in natives {
                for layers in 1..=40 {
                    let capped = nx0.min(256) * ny0.min(256);
                    if layers * capped > MAX_AREA_VALUES {
                        continue;
                    }
                    // A hair over 100/n, so the span holds exactly n cells.
                    let res = |n: usize| 100.0 / n as f64 * (1.0 + 1e-12);
                    let axes = rect.fit_grid(res(nx0), res(ny0), layers, 1).unwrap();
                    let (nx, ny) = axes.dims();
                    assert!(nx <= nx0 && ny <= ny0, "{nx0} × {ny0}: {nx} × {ny}");
                    assert!(layers * nx * ny <= MAX_AREA_VALUES);
                    assert!(
                        nx >= nx0.min(256) && ny >= ny0.min(256),
                        "{nx0} × {ny0} × {layers}: {nx} × {ny} is coarser than the capped \
                         {} × {}",
                        nx0.min(256),
                        ny0.min(256)
                    );
                    assert!(
                        nx * ny >= capped,
                        "{nx0} × {ny0} × {layers}: {nx} × {ny} < the capped {capped}"
                    );
                }
            }
        }
        // The review's strips, through `fit_grid` at 0.01° cells (a hair
        // over, so each span holds a whole number of them).
        let res = 0.01 * (1.0 + 1e-12);
        let strip = parse_area_coords("20,30,22.56,70").unwrap();
        assert_eq!(strip.fit_grid(res, res, 15, 1).unwrap().dims(), (256, 260));
        let band = parse_area_coords("-180,60,180,62.56").unwrap();
        let (nx, ny) = band.fit_grid(res, res, 15, 1).unwrap().dims();
        assert_eq!((nx, ny), (260, 256));
        assert_eq!(fit_dims(100, 36_000, MAX_AREA_VALUES / 39), (100, 256));
        assert_eq!(fit_dims(100, 300, MAX_AREA_VALUES / 39), (100, 256));
    }

    /// No cliff where the old capped grid stops fitting: on the 256 × 4000
    /// strip, from 14 to 30 layers, neither axis grows, and neither shrinks
    /// by more than the budget does from one layer count to the next, plus
    /// one cell of rounding. 15 layers is 256 × 260, 16 is 250 × 250 rather
    /// than the even pick from native, 63 × 992.
    #[test]
    fn fit_grid_moves_smoothly_past_the_old_capped_grid() {
        let strip = parse_area_coords("20,30,22.56,70").unwrap();
        let res = 0.01 * (1.0 + 1e-12);
        let grid = |layers: usize| strip.fit_grid(res, res, layers, 1).unwrap().dims();
        assert_eq!(grid(15), (256, 260));
        assert_eq!(grid(16), (250, 250));
        for layers in 14..30 {
            let ((ax, ay), (bx, by)) = (grid(layers), grid(layers + 1));
            let budget =
                (MAX_AREA_VALUES / (layers + 1)) as f64 / (MAX_AREA_VALUES / layers) as f64;
            for (a, b) in [(ax, bx), (ay, by)] {
                assert!(b <= a, "{layers} → {}: {a} grew to {b}", layers + 1);
                assert!(
                    (b + 1) as f64 >= a as f64 * budget,
                    "{layers} → {}: {a} fell to {b}, the budget by {budget}",
                    layers + 1
                );
            }
        }
    }

    #[test]
    fn fit_dims_handles_strips_and_single_cells() {
        // A strip keeps the old cap's short axis, here native, while the
        // capped grid fits; only past that does it coarsen evenly.
        assert_eq!(fit_dims(1_000_000, 10, 1_000_000), (100_000, 10));
        assert_eq!(fit_dims(10, 1_000_000, 1_000_000), (10, 100_000));
        // Past it the capped 256 × 10 is coarsened evenly.
        assert_eq!(fit_dims(1_000_000, 10, 2_000), (222, 9));
        assert_eq!(fit_dims(300, 1, 100), (100, 1));
        assert_eq!(fit_dims(1, 300, 100), (1, 100));
        assert_eq!(fit_dims(5, 5, 1), (1, 1));
        assert_eq!(fit_dims(7, 3, 21), (7, 3));
        assert_eq!(fit_dims(usize::MAX, usize::MAX, 4), (2, 2));
    }

    /// Only when not even one cell fits is it the old 400.
    #[test]
    fn fit_grid_refuses_only_when_one_cell_cannot_fit() {
        let rect = parse_area_coords("0,0,40,20").unwrap();
        let one = rect.fit_grid(0.01, 0.01, 1000, 1000).unwrap();
        assert_eq!(one.dims(), (1, 1));
        assert!(one.coarsened.is_some());
        match rect.fit_grid(0.01, 0.01, 1001, 1000) {
            Err(DataServerError::QueryTooLarge(m)) => {
                assert!(
                    m.contains("1001 timesteps × 1 × 1 cells × 1000 parameters"),
                    "{m}"
                )
            }
            other => panic!("expected QueryTooLarge, got {other:?}"),
        }
    }

    /// A polygon's mask costs cells × vertices: the grid is coarsened to
    /// fit that budget too, so a complex polygon that fitted at 256 × 256
    /// does not newly fail at native resolution. A rectangle's mask is free.
    #[test]
    fn fit_grid_respects_the_mask_budget() {
        let circle =
            parse_area_coords(&radius_polygon_wkt(25.0, 60.0, 400_000.0).unwrap()).unwrap();
        let vertices = circle.vertex_count();
        assert!(!circle.is_rectangle() && vertices > 20, "{vertices}");
        let axes = circle.fit_grid(0.001, 0.001, 1, 1).unwrap();
        let (nx, ny) = axes.dims();
        assert!(check_mask_budget(nx * ny, &circle).is_ok());
        assert!(check_mask_budget((nx + 1) * (ny + 1), &circle).is_err());
        assert!(
            nx * ny < MAX_AREA_VALUES,
            "the mask budget binds: {nx} × {ny}"
        );
        assert!(axes.coarsened.is_some());
        // The same bbox as a rectangle fills the value budget.
        let b = circle.bbox;
        let rect =
            parse_area_coords(&format!("{},{},{},{}", b.west, b.south, b.east, b.north)).unwrap();
        let (rx, ry) = rect.fit_grid(0.001, 0.001, 1, 1).unwrap().dims();
        assert!(rx * ry > nx * ny && rx * ry <= MAX_AREA_VALUES);
    }

    /// A scope dropped before one made after it would restore a stale
    /// share: debug builds catch it.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "AreaShare scopes dropped out of order")]
    fn area_share_dropped_out_of_order_is_caught() {
        let outer = AreaShare::answers(2);
        let _inner = AreaShare::extra_parameters(1);
        drop(outer);
    }

    /// A response joining several answers, or adding derived ranges, gives
    /// each answer its share of the budget; the scopes nest and restore.
    #[test]
    fn area_share_scopes_split_the_budget() {
        let rect = parse_area_coords("0,0,40,20").unwrap();
        let cells = |r: &QueryPolygon| {
            let (nx, ny) = r.fit_grid(0.01, 0.01, 1, 1).unwrap().dims();
            nx * ny
        };
        let alone = cells(&rect);
        {
            let _instants = AreaShare::answers(4);
            let quarter = cells(&rect);
            assert!(
                4 * quarter <= MAX_AREA_VALUES && quarter > alone / 5,
                "{quarter}"
            );
            {
                let _derived = AreaShare::extra_parameters(1);
                let eighth = cells(&rect);
                assert!(
                    8 * eighth <= MAX_AREA_VALUES && eighth > alone / 9,
                    "{eighth}"
                );
            }
            assert_eq!(cells(&rect), quarter, "the inner scope restored");
        }
        assert_eq!(cells(&rect), alone, "the outer scope restored");
    }

    /// A position response is refused past the budget before any read,
    /// counted as the response holds it: a wrapper's derived ranges count,
    /// the inputs it drops do not, and a `datetime` list's share of the
    /// budget is the API's to hold (#1500).
    #[test]
    fn a_position_budget_counts_the_response_ranges() {
        let half = MAX_POSITION_VALUES / 2;
        let refused =
            |points, parameters, steps| match check_position_budget(points, parameters, steps) {
                Ok(()) => false,
                Err(DataServerError::QueryTooLarge(message)) => {
                    assert_eq!(
                        message,
                        format!("Position response exceeds {MAX_POSITION_VALUES} values")
                    );
                    true
                }
                Err(other) => panic!("{other}"),
            };
        assert!(!refused(1, 2, half));
        assert!(refused(1, 2, half + 1));
        assert!(refused(2, 1, half + 1));
        assert!(refused(usize::MAX, 2, 2), "saturates");
        {
            // A wind speed alone: two components queried, one range served.
            let _speed = AreaShare::derived(1, 2);
            assert!(!refused(1, 2, half + 1));
            assert!(refused(1, 2, MAX_POSITION_VALUES + 1));
            {
                // A height beside them: one range more.
                let _height = AreaShare::derived(1, 0);
                assert!(refused(1, 3, half + 1));
            }
            assert!(!refused(1, 2, half + 1), "the inner scope restored");
        }
        let _instants = AreaShare::answers(4);
        assert!(!refused(1, 2, half), "the instants are the API's to sum");
    }

    #[test]
    fn radius_polygon_rejects_degenerate_input() {
        assert!(radius_polygon_wkt(25.0, 60.0, 0.0).is_err());
        assert!(radius_polygon_wkt(25.0, 60.0, -5.0).is_err());
        assert!(radius_polygon_wkt(25.0, 60.0, f64::NAN).is_err());
        assert!(radius_polygon_wkt(200.0, 60.0, 1000.0).is_err());
        // Contains the pole.
        assert!(radius_polygon_wkt(25.0, 89.5, 100_000.0).is_err());
        // Just short of the pole (inside the ~1 km margin) is rejected too;
        // 89.5° + 0.495° = 89.995°.
        assert!(radius_polygon_wkt(25.0, 89.5, 55_050.0).is_err());
        // Comfortably short of it is accepted and the ring stays sane.
        let wkt = radius_polygon_wkt(25.0, 89.5, 50_000.0).unwrap();
        let poly = parse_area_coords(&wkt).unwrap();
        assert!(poly.contains(25.0, 89.5));
        // Crosses the antimeridian.
        assert!(radius_polygon_wkt(179.9, 0.0, 50_000.0).is_err());
        // Same circle away from the seam is fine.
        assert!(radius_polygon_wkt(170.0, 0.0, 50_000.0).is_ok());
    }
}
