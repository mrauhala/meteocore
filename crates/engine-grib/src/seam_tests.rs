//! EDR queries on a regional grid stored across the antimeridian: 1° nodes
//! from 160°E to 200°E (160°W) and 70°N to 60°N. The data east of 180° is
//! named by western longitudes in every query, a turn from the grid's own
//! columns, and answers there as it does west of it: positions through the
//! point indexes and the full decode bit for bit, trajectories, areas and
//! cubes.

use super::*;
use crate::test_support::{message, Ccsds, Complex, TestSource, Value};
use ds_core::cube::CubeResolution;
use ds_core::feature::Bbox;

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
        // A box around the world meets both sides: every column once.
        (
            "-180,62,180,64",
            [degrees(-179..=-160), degrees(160..=180)].concat(),
        ),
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
    // Off the grid on either side, and a box that itself crosses 180°
    // (#667): the 400 it always was.
    for coords in ["-150,62,-140,64", "150,62,158,64", "170,62,-170,64"] {
        assert!(
            matches!(area(coords), Err(DataServerError::InvalidParameter(_))),
            "{coords}"
        );
    }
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
    let world = [degrees(-179..=-160), degrees(160..=180)].concat();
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
        assert_eq!(assert_cells(&result), (x, degrees(62..=64)), "{bbox:?}");
    }
    assert!(matches!(
        cube([-150.0, 62.0, -140.0, 64.0], None),
        Err(DataServerError::LocationNotFound(_))
    ));
}
