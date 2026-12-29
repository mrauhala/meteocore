use super::*;
use crate::feature::parse_area_coords;

/// A disk of 10° around (20, 50): it leaves its bbox's corners empty.
fn disk(lon: f64, lat: f64) -> bool {
    (lon - 20.0).hypot(lat - 50.0) <= 10.0
}
const DISK: Option<[f64; 4]> = Some([10.0, 40.0, 30.0, 60.0]);

fn check(coords: &str) -> Result<(), DataServerError> {
    let polygon = parse_area_coords(coords).unwrap();
    require_polygon(&polygon, DISK, std::iter::empty(), disk)
}

#[test]
fn a_query_is_outside_only_when_every_point_is() {
    assert!(require_any([false, true].into_iter(), "position").is_ok());
    let error = require_any([false, false].into_iter(), "position").unwrap_err();
    assert!(matches!(error, DataServerError::LocationNotFound(_)));
    assert!(error.to_string().contains("position"), "{error}");
}

/// One sampled cell on the grid settles it, whatever the rest.
#[test]
fn a_cell_on_the_grid_settles_the_polygon() {
    let polygon = parse_area_coords("0,0,1,1").unwrap();
    let cells = [false, true].into_iter();
    assert!(require_polygon(&polygon, None, cells, |_, _| panic!("asked")).is_ok());
}

/// Without a cell on the grid: a polygon in a corner of the bbox the
/// footprint leaves empty is outside, one that reaches the footprint with
/// its edge alone is not, nor one around the whole footprint.
#[test]
fn a_polygon_reaches_the_footprint_not_its_bbox() {
    for outside in ["10,40,11,41", "29,59,30,60", "-40,-10,-30,0"] {
        assert!(
            matches!(check(outside), Err(DataServerError::LocationNotFound(_))),
            "{outside}"
        );
    }
    for inside in [
        "9,49.9,10.05,50.1",
        "-180,-90,180,90",
        "POLYGON((0 0,60 0,60 80,0 80,0 0))",
        "19.99,49.99,20.01,50.01",
    ] {
        assert!(check(inside).is_ok(), "{inside}");
    }
}

/// A hole around the footprint leaves none of it in the polygon.
#[test]
fn a_footprint_in_a_hole_is_outside() {
    let hole = "POLYGON((0 30,40 30,40 70,0 70,0 30),(5 35,35 35,35 65,5 65,5 35))";
    assert!(check(hole).is_err());
}

#[test]
fn boxes_across_the_antimeridian_are_shared() {
    let bbox = |w, e| Bbox::new(w, 0.0, e, 10.0).unwrap();
    assert_eq!(
        shared_boxes(&bbox(170.0, -170.0), &bbox(175.0, -175.0)),
        [[175.0, 0.0, 180.0, 10.0], [-180.0, 0.0, -175.0, 10.0]]
    );
    assert!(shared_boxes(&bbox(170.0, -170.0), &bbox(0.0, 10.0)).is_empty());
    // The outline crosses at 180°, never through 0°.
    let polygon = parse_area_coords("170,0,-170,10").unwrap();
    assert!(outline(&polygon).all(|(lon, _)| lon.abs() >= 170.0));
}
