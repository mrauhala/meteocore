//! The one rule for an EDR query off a collection's area (#809).
//!
//! A query is a 404 ([`DataServerError::LocationNotFound`]) only when its
//! whole geometry lies outside the area: a position its point, a MULTIPOINT
//! every point, an area, radius or cube the whole shape, a trajectory every
//! sample. One partly inside is a 200, null where it lies outside. An area
//! wholly inside that holds only missing values is a 200 of nulls.
//!
//! The area is the engine's own grid footprint, not the CRS84 bbox around
//! it: a projected grid does not fill its bbox, nor a geostationary disk.
//! So each engine passes its own test of a point, the one its sampling
//! makes (`SourceGrid::covers`, a pixel lookup), and never decides here
//! anew. An engine that does not know its footprint yet passes everything.

use crate::error::DataServerError;
use crate::feature::{Bbox, QueryPolygon};

/// Points tested along a polygon's rings when none of its cells is on the
/// grid. Each may cost a projection.
const OUTLINE_POINTS: usize = 2048;

/// Points per axis tested over the box a polygon shares with the extent.
const LATTICE: usize = 16;

/// The 404 of a query wholly outside a collection's area; `what` names its
/// geometry ("position", "polygon").
pub fn outside(what: &str) -> DataServerError {
    DataServerError::LocationNotFound(format!("The {what} lies outside the collection's area"))
}

/// Of a query's points, each on the area or not, at least one must be:
/// else the 404. For a position, a MULTIPOINT or a trajectory's samples.
pub fn require_any(
    mut inside: impl Iterator<Item = bool>,
    what: &str,
) -> Result<(), DataServerError> {
    if inside.any(|inside| inside) {
        Ok(())
    } else {
        Err(outside(what))
    }
}

/// Whether some part of `polygon` lies on the area: 404 when none does.
///
/// `cells` says of each cell the answer samples, those the polygon masks
/// out aside, whether it is on the grid; one settles the usual query.
/// Without one, a polygon can still reach the area between its cell
/// centres: a small one across the edge, or a large one whose coarse cells
/// straddle a small grid. So `inside`, the engine's test of a longitude
/// (−180..=180) and latitude, is then asked along the rings and over a
/// lattice of the box the polygon shares with `extent`.
pub fn require_polygon(
    polygon: &QueryPolygon,
    extent: Option<[f64; 4]>,
    mut cells: impl Iterator<Item = bool>,
    inside: impl Fn(f64, f64) -> bool,
) -> Result<(), DataServerError> {
    if cells.any(|inside| inside)
        || outline(polygon).any(|(lon, lat)| inside(lon, lat))
        || shared_lattice(polygon, extent).any(|(lon, lat)| inside(lon, lat))
    {
        Ok(())
    } else {
        Err(outside("polygon"))
    }
}

/// [`require_polygon`] for a cube's bbox.
pub fn require_bbox(
    bbox: &Bbox,
    extent: Option<[f64; 4]>,
    cells: impl Iterator<Item = bool>,
    inside: impl Fn(f64, f64) -> bool,
) -> Result<(), DataServerError> {
    let &Bbox {
        west,
        south,
        east,
        north,
    } = bbox;
    let ring = [[west, south], [east, south], [east, north], [west, north]];
    let polygon = QueryPolygon {
        exterior: ring.to_vec(),
        holes: Vec::new(),
        bbox: *bbox,
    };
    require_polygon(&polygon, extent, cells, inside).map_err(|_| outside("bbox"))
}

/// Longitude within ±180°, those already there untouched.
fn wrapped(lon: f64) -> f64 {
    if (-180.0..=180.0).contains(&lon) {
        lon
    } else {
        crate::geo::wrap_lon(lon)
    }
}

/// The polygon's vertices and points evenly between them, at most about
/// [`OUTLINE_POINTS`] plus one per vertex. Edges are straight in longitude
/// and latitude, as [`QueryPolygon::contains`] reads them.
fn outline(polygon: &QueryPolygon) -> impl Iterator<Item = (f64, f64)> + '_ {
    let turn = polygon.bbox.crosses_antimeridian();
    let frame = move |[lon, lat]: [f64; 2]| {
        let lon = if turn && lon < 0.0 { lon + 360.0 } else { lon };
        [lon, lat]
    };
    let edges = move || {
        std::iter::once(&polygon.exterior)
            .chain(&polygon.holes)
            .flat_map(move |ring| {
                (0..ring.len()).map(move |i| (frame(ring[i]), frame(ring[(i + 1) % ring.len()])))
            })
    };
    let length = |a: [f64; 2], b: [f64; 2]| (b[0] - a[0]).hypot(b[1] - a[1]);
    let total: f64 = edges().map(|(a, b)| length(a, b)).sum();
    edges().flat_map(move |(a, b)| {
        let share = if total > 0.0 {
            length(a, b) / total
        } else {
            0.0
        };
        let steps = ((share * OUTLINE_POINTS as f64).ceil() as usize).max(1);
        (0..steps).map(move |k| {
            let f = k as f64 / steps as f64;
            (wrapped(a[0] + f * (b[0] - a[0])), a[1] + f * (b[1] - a[1]))
        })
    })
}

/// Points of `polygon` spread over the box it shares with `extent`, its
/// centre lines included.
fn shared_lattice(
    polygon: &QueryPolygon,
    extent: Option<[f64; 4]>,
) -> impl Iterator<Item = (f64, f64)> + '_ {
    let boxes = extent
        .and_then(|[w, s, e, n]| Bbox::new(w, s, e, n).ok())
        .map(|extent| shared_boxes(&polygon.bbox, &extent))
        .unwrap_or_default();
    boxes
        .into_iter()
        .flat_map(move |[west, south, east, north]| {
            let at =
                |lo: f64, hi: f64, i: usize| lo + (hi - lo) * (i as f64 + 0.5) / LATTICE as f64;
            (0..LATTICE * LATTICE)
                .map(move |i| {
                    (
                        wrapped(at(west, east, i % LATTICE)),
                        at(south, north, i / LATTICE),
                    )
                })
                .filter(|&(lon, lat)| polygon.contains(lon, lat))
        })
}

/// The boxes two CRS84 boxes share, `west <= east` each: none when they
/// miss each other, more than one around the antimeridian.
fn shared_boxes(a: &Bbox, b: &Bbox) -> Vec<[f64; 4]> {
    let (south, north) = (a.south.max(b.south), a.north.min(b.north));
    if south > north {
        return Vec::new();
    }
    let sides = |bbox: &Bbox| {
        if bbox.crosses_antimeridian() {
            vec![(bbox.west, 180.0), (-180.0, bbox.east)]
        } else {
            vec![(bbox.west, bbox.east)]
        }
    };
    let others = sides(b);
    sides(a)
        .into_iter()
        .flat_map(|(w, e)| others.iter().map(move |&(w2, e2)| (w.max(w2), e.min(e2))))
        .filter(|(w, e)| w <= e)
        .map(|(w, e)| [w, south, e, north])
        .collect()
}

#[cfg(test)]
mod tests;
