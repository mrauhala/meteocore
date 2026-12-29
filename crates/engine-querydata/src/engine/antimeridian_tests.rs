//! Grids across the antimeridian (#882): a lat/lon area from 170°E to
//! 170°W, stored with its east corner past 180° (`170 10` / `190 20`, the
//! form newbase reads as one 20° area) or wrapped (`-170`); global ones
//! from any meridian; and MEPS's Lambert grid moved onto 180°.
//!
//! The seam grid holds [`plane`], a value telling the column and row apart,
//! linear in both, so bilinear sampling gives it back at any longitude.
//! `qdpoint` (v 2.0, smartmet-qdtools) reads the same numbers from the same
//! file: 1010 at 175°E 15°N, 1019.8 at 179.9°E, 1030 at 175°W, and 40 at
//! the corner 170°W 10°N.

use super::global_tests::{latlon_engine, PARAM};
use super::*;
use ds_core::geo::{projected_output_crs, wgs84_envelope};

const NX: u32 = 41;
const NY: u32 = 21;

/// The stored value at grid column and row, rows from the south.
fn plane(col: f64, row: f64) -> f64 {
    col + 100.0 * row
}

/// [`plane`] at a longitude and latitude on the 0.5° grid from 170°E 10°N,
/// `None` more than half a cell off it.
fn expected(lon: f64, lat: f64) -> Option<f64> {
    let lon = 170.0 + (lon - 170.0 + 1.0).rem_euclid(360.0) - 1.0;
    let (col, row) = ((lon - 170.0) / 0.5, (lat - 10.0) / 0.5);
    // On the grid's points only: the half cell past them repeats the edge.
    ((0.0..=40.0).contains(&col) && (0.0..=20.0).contains(&row)).then(|| plane(col, row))
}

/// The 41 × 21 grid at 0.5° from 170°E 10°N to 170°W 20°N in each stored
/// form.
fn seam_engines() -> [(QueryDataEngine, tempfile::TempDir); 2] {
    [190.0, -170.0].map(|east| {
        latlon_engine((170.0, 10.0), (east, 20.0), (NX, NY), |col, row| {
            plane(f64::from(col), f64::from(row)) as f32
        })
    })
}

fn single(response: CoverageResponse) -> QueryResult {
    match response {
        CoverageResponse::Single(result) => result,
        _ => panic!("not a single coverage"),
    }
}

/// The corners give a 0.5° cell eastwards and an extent of `west > east`
/// in the CRS84 domain, the corner points for EDR and the cell edges for
/// maps.
#[test]
fn the_extent_crosses_the_antimeridian() {
    for (engine, _dir) in seam_engines() {
        let data = engine.latest_data().unwrap();
        assert_eq!(data.grid.geo_transform().pixel_width, 0.5);
        assert_eq!(
            engine.get_spatial_extent(),
            Some([170.0, 10.0, -170.0, 20.0])
        );
        assert_eq!(
            engine.raster_info().spatial_extent,
            Some([169.75, 9.75, -169.75, 20.25])
        );
    }
}

/// A position answers on both sides of the seam, as `qdpoint` does.
#[test]
fn positions_answer_on_both_sides() {
    for (engine, _dir) in seam_engines() {
        for (lon, lat, want) in [
            (175.0, 15.0, Some(1010.0)),
            (179.9, 15.0, Some(1019.8)),
            (180.0, 15.0, Some(1020.0)),
            (-180.0, 15.0, Some(1020.0)),
            (-175.0, 15.0, Some(1030.0)),
            (-170.0, 10.0, Some(40.0)),
            (-160.0, 15.0, None),
            (160.0, 15.0, None),
            (0.0, 15.0, None),
        ] {
            let point = format!("POINT({lon} {lat})");
            // Off the grid is the 404 (#809).
            let got = match engine.query_position(&point, None, None, None, None) {
                Ok(response) => single(response).ranges[PARAM].values[0],
                Err(DataServerError::LocationNotFound(_)) => None,
                Err(e) => panic!("{point}: {e}"),
            };
            assert!(
                match (got, want) {
                    (Some(g), Some(w)) => (g - w).abs() < 1e-3,
                    (None, None) => true,
                    _ => false,
                },
                "({lon}, {lat}): {got:?}, want {want:?}"
            );
        }
    }
}

/// Areas across the seam and wholly on either side hold the field at their
/// ascending longitudes; one on the far side of the Earth is a 404.
#[test]
fn areas_answer_on_both_sides() {
    for (engine, _dir) in seam_engines() {
        for (coords, west, east) in [
            ("172,12,-172,18", 172.0, 188.0),
            ("-178,12,-172,18", -178.0, -172.0),
            ("172,12,178,18", 172.0, 178.0),
        ] {
            let result = single(engine.query_area(coords, None, None, None, None).unwrap());
            let DomainDescription::Grid { x, y, .. } = &result.domain else {
                panic!("not a grid");
            };
            assert!(x.windows(2).all(|p| p[0] < p[1]), "{coords}: {x:?}");
            assert!(west < x[0] && x[x.len() - 1] < east, "{coords}: {x:?}");
            // About the native 0.5°: 20° over 41 columns, whole cells.
            assert!((x[1] - x[0] - 0.5).abs() < 0.05, "{coords}: {x:?}");
            for (i, got) in result.ranges[PARAM].values.iter().enumerate() {
                let (lon, lat) = (x[i % x.len()], y[i / x.len()]);
                let want = expected(lon, lat).unwrap();
                let got = got.unwrap_or_else(|| panic!("{coords}: ({lon}, {lat}) is null"));
                assert!((got - want).abs() < 1e-3, "({lon}, {lat}): {got}, {want}");
            }
        }
        assert!(matches!(
            engine.query_area("0,12,10,18", None, None, None, None),
            Err(DataServerError::LocationNotFound(_))
        ));
    }
}

/// A trajectory across the seam has a value at every sample.
#[test]
fn a_trajectory_crosses_the_seam() {
    for (engine, _dir) in seam_engines() {
        for coords in [
            "LINESTRING(178 15,-178 15)",
            "LINESTRING(-178 12,-172 14)", // wholly past 180°
        ] {
            let result = single(
                engine
                    .query_trajectory(coords, None, None, None, None)
                    .unwrap(),
            );
            let values = &result.ranges[PARAM].values;
            assert!(values.len() > 4);
            assert!(values.iter().all(Option::is_some), "{coords}: {values:?}");
        }
    }
}

/// A map holds the field at each pixel's own longitude and nothing past the
/// grid: across the seam in each form a box is given, on one side of it,
/// over the world, and in every output CRS.
#[test]
fn maps_hold_the_field_across_the_seam() {
    let laea = projected_output_crs("EPSG:3035").unwrap();
    // Over the Bering Sea side of EPSG:3035's plane, whose longitudes cut
    // along 170°W: the grid's east edge.
    let (x, y) = laea.forward(180.0, 15.0);
    let metres = [x - 4.0e5, y - 4.0e5, x + 4.0e5, y + 4.0e5];
    let read = wgs84_envelope(&laea, metres).unwrap();
    let projected = OutputCrs::Projected {
        crs: laea,
        bbox: metres,
    };
    for (engine, _dir) in seam_engines() {
        for (bbox, crs) in [
            ([165.0, 8.0, 195.0, 22.0], OutputCrs::Wgs84),
            ([165.0, 8.0, -165.0, 22.0], OutputCrs::Wgs84),
            ([165.0, 8.0, 195.0, 22.0], OutputCrs::WebMercator),
            ([-180.0, 8.0, -165.0, 22.0], OutputCrs::Wgs84),
            ([-180.0, 8.0, -165.0, 22.0], OutputCrs::WebMercator),
            ([-180.0, -85.0, 180.0, 85.0], OutputCrs::WebMercator),
            ([-180.0, -90.0, 180.0, 90.0], OutputCrs::Wgs84),
            (read, projected.clone()),
        ] {
            let (width, height) = (180, 90);
            let tile = engine
                .get_raster_tile(bbox, width, height, None, &crs, None, None, None)
                .unwrap();
            let unwrapped = match bbox {
                [w, s, e, n] if w > e => [w, s, e + 360.0, n],
                bbox => bbox,
            };
            let mut inside = 0;
            for oy in 0..height {
                for ox in 0..width {
                    let (fx, fy) = (
                        (f64::from(ox) + 0.5) / f64::from(width),
                        (f64::from(oy) + 0.5) / f64::from(height),
                    );
                    let (lon, lat) = crs.project_node(unwrapped, fx, fy);
                    let got = tile.values.value_at((oy * width + ox) as usize);
                    let at = format!("{crs:?} {bbox:?} ({ox}, {oy}) at ({lon}, {lat}): {got:?}");
                    if let Some(want) = expected(lon, lat) {
                        inside += 1;
                        // The coarse projected map is within 0.2 cells: 20
                        // a row, 0.2 a column.
                        let tolerance = match crs {
                            OutputCrs::Projected { .. } => 21.0,
                            _ => 1e-3,
                        };
                        assert!(
                            got.is_some_and(|v| (v - want).abs() < tolerance),
                            "{at}, want {want}"
                        );
                    } else {
                        let off = lon.rem_euclid(360.0) - 180.0;
                        // A cell past the edge points, and the map's error.
                        if off.abs() > 10.7 || !(9.3..=20.7).contains(&lat) {
                            assert_eq!(got, None, "{at}");
                        }
                    }
                }
            }
            assert!(
                inside >= 10,
                "{crs:?} {bbox:?}: {inside} pixels on the grid"
            );
        }
    }
}

/// A global grid stored from the Greenwich meridian, 0 to 359.5, or from
/// 180° to 179.5°E: every longitude, whichever way it is named.
#[test]
fn a_global_grid_starts_at_any_meridian() {
    for (first, last) in [(0.0, 359.5), (180.0, 179.5)] {
        let (engine, _dir) = latlon_engine((first, 10.0), (last, 20.0), (720, 21), |col, _| {
            (first + 0.5 * f64::from(col)).to_radians().cos() as f32
        });
        assert_eq!(
            engine.get_spatial_extent(),
            Some([-180.0, 10.0, 180.0, 20.0]),
            "from {first}"
        );
        for lon in [-179.9_f64, -90.0, -0.2, 0.0, 90.0, 179.9] {
            let result = single(
                engine
                    .query_position(&format!("POINT({lon} 15)"), None, None, None, None)
                    .unwrap(),
            );
            let got = result.ranges[PARAM].values[0].unwrap();
            let want = lon.to_radians().cos();
            assert!((got - want).abs() < 1e-4, "{lon}: {got}, {want}");
        }
    }
}

/// The MEPS fixture with its central meridian and corners turned 165° east,
/// onto 180°: every query and map holds the fixture's own value 165° west
/// of it. A Lambert forward does not repeat every turn, so an EDR point past
/// 180° landed across the cone, off the grid.
#[test]
fn a_lambert_grid_across_the_seam_answers_on_both_sides() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/meps");
    let still = QueryDataEngine::new(&fixture, "meps", None, 30, 4).unwrap();
    let mut bytes =
        std::fs::read(fixture.join("20260405T180000Z_meps_northeurope_surface.sqd")).unwrap();
    for (from, to) in [
        ("\n9.04369 64.9579\n", "\n174.04369 64.9579\n"),
        ("\n19.134 60.0194\n", "\n-175.866 60.0194\n"),
        ("\n15 63.3\n", "\n180 63.3\n"),
    ] {
        let at = bytes
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .expect("in the fixture's header");
        bytes.splice(at..at + from.len(), to.bytes());
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("20260405T180000Z_moved.sqd"), bytes).unwrap();
    let moved = QueryDataEngine::new(dir.path(), "moved", None, 30, 4).unwrap();

    let [w, s, e, n] = still.get_spatial_extent().unwrap();
    let extent = moved.get_spatial_extent().unwrap();
    for (got, want) in extent.iter().zip([w + 165.0, s, e - 195.0, n]) {
        assert!((got - want).abs() < 1e-3, "{extent:?}");
    }
    let name = still.get_parameters().remove(0);
    let first = |response| single(response).ranges[&name].values[0];
    for lon in [12.0, 14.9, 15.1, 18.0] {
        let there = if lon < 15.0 { lon + 165.0 } else { lon - 195.0 };
        let at = |engine: &QueryDataEngine, lon: f64| {
            first(
                engine
                    .query_position(&format!("POINT({lon} 62)"), None, None, None, None)
                    .unwrap(),
            )
        };
        let (got, want) = (at(&moved, there), at(&still, lon).unwrap());
        assert!(
            got.is_some_and(|v| (v - want).abs() < 1e-3),
            "{there}: {got:?}, {want}"
        );
    }
    let area = |engine: &QueryDataEngine, coords: &str| {
        single(engine.query_area(coords, None, None, None, None).unwrap()).ranges[&name]
            .values
            .clone()
    };
    let (got, want) = (area(&moved, "177,61,-177,63"), area(&still, "12,61,18,63"));
    assert_eq!(got.len(), want.len());
    for (i, (a, b)) in got.iter().zip(&want).enumerate() {
        assert!(
            matches!((a, b), (Some(a), Some(b)) if (a - b).abs() < 1e-3),
            "cell {i}: {a:?}, {b:?}"
        );
    }
}
