//! EDR queries on a regional grid stored across the antimeridian: 1° nodes
//! from 160°E to 200°E (160°W) and 70°N to 60°N. The data east of 180° is
//! named by western longitudes in every query, a turn from the grid's own
//! columns, and answers there as it does west of it: positions through the
//! point indexes and the full decode bit for bit, trajectories, areas and
//! cubes.
//!
//! Maps draw both sides of 180° too, in every output CRS and world copy,
//! each pixel checked against the field at the meridian it shows.

use super::*;
use crate::test_support::{message, Ccsds, Complex, TestSource, Value};
use ds_core::cube::CubeResolution;
use ds_core::feature::Bbox;
use ds_core::geo::{projected_output_crs, wgs84_envelope};

const NI: u32 = 41;
const NJ: u32 = 11;

/// Packed integer of a node: linear in column and row, so a bilinear sample
/// anywhere between nodes is linear too.
fn raw(col: f64, row: f64) -> f64 {
    64.0 * col + 512.0 * row
}

/// The field's display value (°C) at (`lon`, `lat`), `lon` in ±180.
fn expected(lon: f64, lat: f64) -> f64 {
    let east = if lon < 0.0 { lon + 360.0 } else { lon };
    250.0 + raw(east - 160.0, 70.0 - lat) / 64.0 - 273.15
}

fn nodes() -> impl Iterator<Item = u32> {
    (0..NJ).flat_map(|row| (0..NI).map(move |col| raw(col.into(), row.into()) as u32))
}

/// The field in CCSDS packing (template 5.42), at 500 hPa.
fn ccsds() -> Vec<u8> {
    let packing = Ccsds {
        ni: NI,
        nj: NJ,
        lon_first: 160_000_000,
        lat_first: 70_000_000,
        ..Ccsds::global()
    };
    at_500_hpa(packing.message(&nodes().collect::<Vec<_>>()))
}

/// The same field in complex packing (template 5.3).
fn complex() -> Vec<u8> {
    let packing = Complex {
        ni: NI,
        nj: NJ,
        lon_first: 160_000_000,
        lat_first: 70_000_000,
        reference: 250.0,
        binary: -6,
        decimal: 0,
        ..Complex::global()
    };
    let values: Vec<Value> = nodes().map(|v| Value::Present(v.into())).collect();
    at_500_hpa(packing.message(&values))
}

fn at_500_hpa(mut bytes: Vec<u8>) -> Vec<u8> {
    // Section 4 starts at 109: isobaric surface, in Pa.
    bytes[109 + 22] = 100;
    bytes[109 + 24..109 + 28].copy_from_slice(&50_000u32.to_be_bytes());
    bytes
}

/// The pressure view of one step holding `field`, its point index on or off.
fn engine(field: Vec<u8>, point_index_mb: u64) -> (TestSource, GribEngine) {
    let source = TestSource::new();
    source.write(
        "f000",
        &[
            ("TMP", "500 mb", field),
            ("TAIL", "surface", message(0, 0.0, [0; 4], 1, 0)),
        ],
        0,
    );
    let mut config = source.config();
    config.point_index_cache_mb = Some(ds_core::config::CacheSize::Mib(point_index_mb));
    config.message_cache_mb = Some(ds_core::config::CacheSize::Mib(16));
    config.level_types = Some(vec![GribLevelType::Pressure]);
    config.parameters = Some(vec!["TMP".into()]);
    let owner = GribEngine::new("seam", &config).unwrap();
    let view = owner.level_collections().into_iter().next().unwrap();
    (source, view)
}

fn positions(engine: &GribEngine, points: &[(f64, f64)]) -> Vec<Option<f64>> {
    let points: Vec<String> = points
        .iter()
        .map(|(lon, lat)| format!("POINT({lon} {lat})"))
        .collect();
    let mut output = Vec::new();
    engine
        .query_positions(
            &points,
            None,
            Some(&["TMP".into()]),
            Some(&[500.0]),
            None,
            &mut |response| {
                output.push(single(response).ranges["TMP"].values[0]);
                Ok(())
            },
        )
        .unwrap();
    output
}

fn single(response: CoverageResponse) -> QueryResult {
    let CoverageResponse::Single(result) = response else {
        panic!("expected one coverage")
    };
    result
}

fn assert_close(actual: Option<f64>, lon: f64, lat: f64) {
    let want = expected(lon, lat);
    assert!(
        actual.is_some_and(|v| (v - want).abs() < 1e-9),
        "({lon}, {lat}): {actual:?}, expected {want}"
    );
}

/// The grid axes and values of an area or cube answer, every value checked
/// against the field at the coordinates the axes name.
fn assert_cells(result: &QueryResult) -> (Vec<f64>, Vec<f64>) {
    let DomainDescription::Grid { x, y, .. } = &result.domain else {
        panic!("expected a grid")
    };
    let values = &result.ranges["TMP"].values;
    assert_eq!(values.len(), x.len() * y.len());
    for (j, &lat) in y.iter().enumerate() {
        for (i, &lon) in x.iter().enumerate() {
            assert_close(values[j * x.len() + i], lon, lat);
        }
    }
    (x.clone(), y.clone())
}

fn degrees(range: std::ops::RangeInclusive<i32>) -> Vec<f64> {
    range.map(f64::from).collect()
}

#[test]
fn positions_answer_on_both_sides_of_the_antimeridian_on_every_read_path() {
    let inside = [
        (160.0, 60.0),
        (175.25, 64.5),
        (179.75, 60.0),
        (180.0, 65.0),
        (-180.0, 65.0),
        (-179.75, 60.0),
        (-170.0, 60.0),
        (-165.5, 69.25),
        (-160.0, 70.0),
    ];
    let outside = [(159.5, 60.0), (-158.5, 60.0), (0.0, 60.0), (-170.0, 59.0)];
    let mut answers = Vec::new();
    for (name, field) in [("ccsds", ccsds()), ("complex", complex())] {
        let (_full_source, full) = engine(field.clone(), 0);
        let (_partial_source, partial) = engine(field, 16);
        let values = positions(&full, &inside);
        for (&(lon, lat), &value) in inside.iter().zip(&values) {
            assert_close(value, lon, lat);
        }
        assert_eq!(positions(&partial, &inside), values, "{name}");
        assert_eq!(full.point_field_counts(), (0, 1), "{name}");
        assert_eq!(partial.point_field_counts(), (1, 0), "{name}");
        for engine in [&full, &partial] {
            assert_eq!(positions(engine, &outside), vec![None; 4], "{name}");
        }
        answers.push(values);
    }
    assert_eq!(answers[0], answers[1]);
}

#[test]
fn a_trajectory_reads_through_the_antimeridian() {
    let (_source, engine) = engine(ccsds(), 16);
    for coords in [
        "LINESTRING(175 65, -175 65)",
        "LINESTRING(-175 62, -165 62)",
    ] {
        let result = single(
            engine
                .query_trajectory(coords, None, Some(&["TMP".into()]), Some(&[500.0]), None)
                .unwrap(),
        );
        let DomainDescription::Trajectory { nodes, .. } = &result.domain else {
            panic!("expected a trajectory")
        };
        assert!(nodes.len() > 5 && nodes.iter().any(|n| n.1 < 0.0));
        for (&(_, lon, lat), &value) in nodes.iter().zip(&result.ranges["TMP"].values) {
            assert_close(value, lon, lat);
        }
    }
}

/// `x` is the axis every gridded engine answers a box starting at `west`
/// with (`ds_core::geo::ascending_longitudes`, #1679). The grid's nodes are
/// 1° apart.
fn assert_shared_rule(x: &[f64], west: f64, what: &str) {
    assert_eq!(
        x,
        ds_core::geo::ascending_longitudes(x.to_vec(), west, 1.0),
        "{what}"
    );
    assert!(x.windows(2).all(|pair| pair[0] < pair[1]), "{what}: {x:?}");
}

fn polygon_west(coords: &str) -> f64 {
    ds_core::feature::parse_area_coords(coords)
        .unwrap()
        .bbox
        .west
}

#[test]
fn an_area_answers_the_columns_east_of_the_antimeridian() {
    let (_source, engine) = engine(ccsds(), 16);
    let area =
        |coords: &str| engine.query_area(coords, None, Some(&["TMP".into()]), Some(&[500.0]), None);
    for (coords, x) in [
        ("-175,62,-170,64", degrees(-175..=-170)),
        ("-180,62,-178,64", degrees(-180..=-178)),
        ("170,62,175,64", degrees(170..=175)),
        ("178,62,180,64", degrees(178..=180)),
        // Clamped at the grid's east edge.
        ("-162,62,-150,64", degrees(-162..=-160)),
        (
            "POLYGON((-175.5 61.5,-169.5 61.5,-169.5 64.5,-175.5 64.5,-175.5 61.5))",
            degrees(-176..=-169),
        ),
        // A box around the world takes the grid whole: every column once,
        // evenly spaced in the grid's own order.
        ("-180,62,180,64", degrees(160..=200)),
        ("-179.9,62,179.9,64", degrees(160..=200)),
        // The east side is its last node alone, a gap from the west side.
        (
            "-160.2,62,162,64",
            [degrees(-161..=-160), degrees(160..=162)].concat(),
        ),
    ] {
        let result = single(area(coords).unwrap());
        let DomainDescription::Grid { x: actual, .. } = &result.domain else {
            panic!("expected a grid")
        };
        assert_eq!(actual, &x, "{coords}");
        assert_shared_rule(actual, polygon_west(coords), coords);
        if coords.starts_with("-160.2") {
            // 161°W's cell ends at 160.5°W, west of the bbox.
            let values = &result.ranges["TMP"].values;
            assert_eq!(values[0], None);
            for (i, &lon) in x.iter().enumerate().skip(1) {
                assert_close(values[i], lon, 62.0);
            }
        } else if !coords.starts_with("POLYGON") {
            assert_eq!(assert_cells(&result).1, degrees(62..=64), "{coords}");
        }
    }
    // Off the grid on either side: a 404 (#809). A box that itself crosses
    // 180° is not supported (#667): a 400.
    for coords in ["-150,62,-140,64", "150,62,158,64"] {
        assert!(
            matches!(area(coords), Err(DataServerError::LocationNotFound(_))),
            "{coords}"
        );
    }
    assert!(matches!(
        area("170,62,-170,64"),
        Err(DataServerError::InvalidParameter(_))
    ));
}

#[test]
fn a_cube_answers_the_columns_east_of_the_antimeridian() {
    let (_source, engine) = engine(ccsds(), 16);
    let cube = |[west, south, east, north]: [f64; 4], x: Option<usize>| {
        engine.query_cube(
            &Bbox::new(west, south, east, north).unwrap(),
            None,
            Some(&["TMP".into()]),
            Some(&[500.0]),
            CubeResolution {
                x,
                y: None,
                z: None,
            },
            None,
        )
    };
    // Resampled, the axis is the request's own even positions.
    let resampled = single(cube([-180.0, 62.0, 180.0, 64.0], Some(37)).unwrap());
    let DomainDescription::Grid { x, .. } = &resampled.domain else {
        panic!("expected a grid")
    };
    assert_eq!(
        *x,
        (-18..=18).map(|i| f64::from(i) * 10.0).collect::<Vec<_>>()
    );
    for (&lon, &value) in x.iter().zip(&resampled.ranges["TMP"].values) {
        if (lon + 360.0) % 360.0 >= 160.0 && (lon + 360.0) % 360.0 <= 200.0 {
            assert_close(value, lon, 62.0);
        } else {
            assert_eq!(value, None, "{lon}");
        }
    }
    let world = degrees(160..=200);
    for (bbox, resolution, x) in [
        ([-175.0, 62.0, -170.0, 64.0], None, degrees(-175..=-170)),
        (
            [-175.0, 62.0, -171.0, 64.0],
            Some(3),
            vec![-175.0, -173.0, -171.0],
        ),
        ([170.0, 62.0, 175.0, 64.0], None, degrees(170..=175)),
        ([-180.0, 62.0, 180.0, 64.0], None, world),
    ] {
        let result = single(cube(bbox, resolution).unwrap());
        assert_shared_rule(&x, bbox[0], &format!("{bbox:?}"));
        assert_eq!(assert_cells(&result), (x, degrees(62..=64)), "{bbox:?}");
    }
    // Both ends of the grid without its middle: its columns there, in two
    // runs with a gap, ascending within ±180°, and no column of nulls
    // between them.
    let ends = single(cube([-160.2, 62.0, 162.0, 64.0], None).unwrap());
    let DomainDescription::Grid { x, .. } = &ends.domain else {
        panic!("expected a grid")
    };
    assert_eq!(
        *x,
        [degrees(-160..=-160), degrees(160..=162)].concat(),
        "both ends"
    );
    assert_shared_rule(x, -160.2, "both ends");
    assert_cells(&ends);
    assert!(matches!(
        cube([-150.0, 62.0, -140.0, 64.0], None),
        Err(DataServerError::LocationNotFound(_))
    ));
}

/// A field on 1° nodes from `first`°E, `ni` columns, 70°N to 60°N, with
/// [`raw`]'s values.
fn map_engine(first: u32, ni: u32) -> (TestSource, GribEngine) {
    let packing = Ccsds {
        ni,
        nj: NJ,
        lon_first: first * 1_000_000,
        lat_first: 70_000_000,
        ..Ccsds::global()
    };
    let nodes: Vec<u32> = (0..NJ)
        .flat_map(|row| (0..ni).map(move |col| raw(col.into(), row.into()) as u32))
        .collect();
    engine(at_500_hpa(packing.message(&nodes)), 0)
}

/// Draws the view and checks every pixel against the field at the position
/// `project_node` gives its centre: the value there, whichever turn names
/// the meridian, or nothing off the grid. As in every view of a regional
/// grid, the last column and row reach one cell east and south, and the
/// first ones no further west or north. Returns how many pixels were drawn
/// west and east of 180°.
fn assert_map(
    engine: &GribEngine,
    (first, ni): (u32, u32),
    bbox: [f64; 4],
    (width, height): (u32, u32),
    crs: &OutputCrs,
) -> (usize, usize) {
    let tile = engine
        .get_raster_tile(bbox, width, height, None, crs, Some("TMP"), None, None)
        .unwrap();
    let (first, ni) = (f64::from(first), f64::from(ni));
    // Nearer an edge than the projection grid's error, either answer is right.
    let edge = 0.05;
    let (mut west, mut east) = (0, 0);
    for oy in 0..height {
        for ox in 0..width {
            let fx = (f64::from(ox) + 0.5) / f64::from(width);
            let fy = (f64::from(oy) + 0.5) / f64::from(height);
            let (lon, lat) = crs.project_node(bbox, fx, fy);
            let actual = tile.values.value_at((oy * width + ox) as usize);
            let (col, row) = ((lon - first).rem_euclid(360.0), 70.0 - lat);
            let from_edge = [col, (col - ni).abs(), 360.0 - col, row, f64::from(NJ) - row];
            if from_edge.iter().any(|d| d.abs() < edge) {
                continue;
            }
            // NaN off the projection's domain is off the grid as well.
            if !(col < ni && (0.0..f64::from(NJ)).contains(&row)) {
                assert_eq!(
                    actual, None,
                    "{crs:?} {bbox:?} ({ox}, {oy}): ({lon}, {lat})"
                );
                continue;
            }
            let on_grid = raw(col.min(ni - 1.0), row.min(f64::from(NJ - 1)));
            let want = 250.0 + on_grid / 64.0 - 273.15;
            assert!(
                actual.is_some_and(|v| (v - want).abs() < 0.5),
                "{crs:?} {bbox:?} ({ox}, {oy}): {actual:?} at ({lon}, {lat}), expected {want}"
            );
            if first + col < 180.0 {
                west += 1;
            } else {
                east += 1;
            }
        }
    }
    (west, east)
}

/// The projected view around a longitude/latitude box, `east` past 180° for
/// one across the antimeridian, and the WGS84 envelope the APIs pass.
fn projected_view(epsg: &str, [w, s, e, n]: [f64; 4]) -> ([f64; 4], OutputCrs) {
    let crs = projected_output_crs(epsg).unwrap();
    let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    for i in 0..=20 {
        let lon = w + (e - w) * f64::from(i) / 20.0;
        for lat in [s, n] {
            let (x, y) = crs.forward(ds_core::geo::wrap_lon(lon), lat);
            bbox = [
                bbox[0].min(x),
                bbox[1].min(y),
                bbox[2].max(x),
                bbox[3].max(y),
            ];
        }
    }
    let envelope = wgs84_envelope(&crs, bbox).unwrap();
    (envelope, OutputCrs::Projected { crs, bbox })
}

#[test]
fn maps_draw_both_sides_of_the_antimeridian() {
    let grid = (160, NI);
    let (_source, engine) = map_engine(grid.0, grid.1);
    let draw = |bbox, size, crs: &OutputCrs| assert_map(&engine, grid, bbox, size, crs);
    for crs in [OutputCrs::Wgs84, OutputCrs::WebMercator] {
        let (west, east) = draw([162.0, 58.0, 178.0, 72.0], (128, 128), &crs);
        assert!(west > 9_000 && east == 0, "{crs:?} {west} {east}");
        // East of it, by western longitudes and a turn on.
        for turn in [0.0, 360.0] {
            let view = [-178.0 + turn, 58.0, -162.0 + turn, 72.0];
            let (west, east) = draw(view, (128, 128), &crs);
            assert!(west == 0 && east > 9_000, "{crs:?} {west} {east}");
        }
        // Across it, in either turn.
        for view in [[170.0, 58.0, 190.0, 72.0], [-190.0, 58.0, -170.0, 72.0]] {
            let (west, east) = draw(view, (128, 128), &crs);
            assert!(west > 4_000 && east > 4_000, "{crs:?} {west} {east}");
        }
        // The world, whose edges are the seam, and world copies: each
        // column once a turn.
        for view in [
            [-180.0, 50.0, 180.0, 80.0],
            [180.0, 50.0, 540.0, 80.0],
            [0.0, 50.0, 360.0, 80.0],
            [-540.0, 50.0, -180.0, 80.0],
        ] {
            let (west, east) = draw(view, (720, 120), &crs);
            assert!(west > 1_000 && east > 1_000, "{crs:?} {west} {east}");
        }
        let (west, east) = draw([-180.0, 50.0, 540.0, 80.0], (1440, 120), &crs);
        assert!(west > 2_000 && east > 2_000, "{crs:?} {west} {east}");
    }
}

/// EPSG:3035's inverse gives longitudes within half a turn of 10°E: 180° on
/// is −180° on, and 190° itself is where they jump a turn, inside the grid.
#[test]
fn a_projected_map_draws_both_sides_of_the_antimeridian() {
    let grid = (160, NI);
    let (_source, engine) = map_engine(grid.0, grid.1);
    for (view, sides) in [
        ([162.0, 61.0, 175.0, 69.0], (true, false)),
        ([183.0, 61.0, 199.0, 69.0], (false, true)),
        ([165.0, 61.0, 199.0, 69.0], (true, true)),
        // The Arctic, the pole inside.
        ([-180.0, 55.0, 180.0, 56.0], (true, true)),
    ] {
        let (bbox, crs) = projected_view("EPSG:3035", view);
        let (west, east) = assert_map(&engine, grid, bbox, (256, 256), &crs);
        for (drawn, expected) in [(west, sides.0), (east, sides.1)] {
            assert!(!expected || drawn > 1_000, "{view:?} {west} {east}");
        }
    }
}

/// EPSG:3067 reaches 90° either side of 27°E, so it shows a grid across the
/// antimeridian only where the grid's far ends are: 100°E on the one side,
/// 60°W to 40°W, columns 200 on, on the other.
#[test]
fn a_transverse_mercator_map_draws_the_far_side_of_a_wide_grid() {
    let grid = (100, 221);
    let (_source, engine) = map_engine(grid.0, grid.1);
    let (bbox, crs) = projected_view("EPSG:3067", [-58.0, 61.0, 112.0, 69.0]);
    let (west, east) = assert_map(&engine, grid, bbox, (256, 256), &crs);
    assert!(west > 200 && east > 200, "{west} {east}");
}

/// A grid across the antimeridian advertises `west > east`, its nodes'
/// bounds.
#[test]
fn the_extent_crosses_the_antimeridian() {
    let (_source, engine) = map_engine(160, NI);
    let extent = Some([160.0, 60.0, -160.0, 70.0]);
    assert_eq!(engine.raster_info().spatial_extent, extent);
    assert_eq!(engine.get_spatial_extent(), extent);
}
