//! The served level (#41): `level` selects one of a file's vertical levels,
//! and maps, EDR and the derived parameters all read it. No fixture has two
//! levels, so [`two_levels`] makes such a file of the Kenya one.

use super::wind_tests::KENYA;
use super::*;
use crate::parse::tests::packed;
use ds_core::geo::{projected_output_crs, wgs84_envelope};

const T2M: &str = "2 Metre Temperature (2t)";

/// The Kenya fixture on two pressure levels: 850 holds its own values, 500
/// those plus 100.
fn two_levels() -> tempfile::TempDir {
    const STEPS: usize = 4;
    const FLOATS: usize = 3 * 16 * 21 * STEPS;
    let (dir, file) = KENYA;
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(dir)
        .join(file);
    let bytes = std::fs::read(source).unwrap();
    let marker = b"6\n1\n16128\n";
    let header_end = marker.len()
        + bytes
            .windows(marker.len())
            .position(|w| w == marker)
            .unwrap();
    let mut out = bytes[..header_end].to_vec();
    let mut splice = |from: &[u8], to: &[u8]| {
        let at = out.windows(from.len()).position(|w| w == from).unwrap();
        out.splice(at..at + from.len(), to.iter().copied());
    };
    splice(marker, b"6\n1\n32256\n");
    // One level (type, name, value), then the step.
    splice(
        b"\n1\n1\n1 0\n0\n0\n1 NFmiTimeDescriptor",
        b"\n2\n100\n3 850\n850\n100\n3 500\n500\n0\n1 NFmiTimeDescriptor",
    );
    // param, location, level, time: each location's steps, once per level.
    let data = &bytes[header_end..header_end + 4 * FLOATS];
    for steps in data.chunks(4 * STEPS) {
        out.extend_from_slice(steps);
        for value in steps.chunks(4) {
            let value = f32::from_le_bytes(value.try_into().unwrap());
            let raised = if value == crate::parse::MISSING_VALUE {
                value
            } else {
                value + 100.0
            };
            out.extend_from_slice(&raised.to_le_bytes());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("levels.sqd"), out).unwrap();
    dir
}

fn engine(dir: &Path, level: Option<f64>) -> Result<QueryDataEngine, DataServerError> {
    QueryDataEngine::with_level(dir, "qd", Some(T2M), 30, 4, level)
}

/// Every temperature a client can read: a map, a projected map, and the
/// EDR position, area and trajectory queries.
fn answers(engine: &QueryDataEngine) -> Vec<Vec<f64>> {
    let map = |bbox: [f64; 4], crs: &OutputCrs| -> Vec<f64> {
        engine
            .get_raster_tile(bbox, 8, 8, None, crs, None, None, None)
            .unwrap()
            .values
            .iter_values()
            .flatten()
            .collect()
    };
    // 600 km around the grid's middle, on the path of every projected output.
    let laea = projected_output_crs("EPSG:3035").unwrap();
    let (x, y) = laea.forward(37.5, 0.0);
    let bbox = [x - 3e5, y - 3e5, x + 3e5, y + 3e5];
    let envelope = wgs84_envelope(&laea, bbox).unwrap();
    let projected = OutputCrs::Projected { crs: laea, bbox };
    let names = [T2M.to_string()];
    let edr = |response: CoverageResponse| -> Vec<f64> {
        let coverages = match response {
            CoverageResponse::Single(coverage) => vec![coverage],
            CoverageResponse::Collection(coverages) => coverages,
        };
        coverages
            .iter()
            .flat_map(|c| c.ranges[T2M].values.iter().flatten().copied())
            .collect()
    };
    vec![
        map([35.0, -4.0, 40.0, 4.0], &OutputCrs::Wgs84),
        map(envelope, &projected),
        edr(engine
            .query_position("POINT(36.8 -1.3)", None, Some(&names), None, None)
            .unwrap()),
        edr(engine
            .query_area(
                "POLYGON((36 -2,38 -2,38 0,36 0,36 -2))",
                None,
                Some(&names),
                None,
                None,
            )
            .unwrap()),
        edr(engine
            .query_trajectory("LINESTRING(36 -2,38 0)", None, Some(&names), None, None)
            .unwrap()),
    ]
}

#[test]
fn a_collection_serves_its_configured_level_everywhere() {
    let dir = two_levels();
    let kenya = QueryDataEngine::new(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/ecmwf-kenya"),
        "kenya",
        Some(T2M),
        30,
        4,
    )
    .unwrap();
    let base = answers(&kenya);
    assert!(base.iter().all(|values| !values.is_empty()));
    // Unset, the first level, as before.
    assert_eq!(answers(&engine(dir.path(), None).unwrap()), base);
    assert_eq!(answers(&engine(dir.path(), Some(850.0)).unwrap()), base);
    for (upper, base) in answers(&engine(dir.path(), Some(500.0)).unwrap())
        .iter()
        .zip(&base)
    {
        assert_eq!(upper.len(), base.len());
        for (upper, base) in upper.iter().zip(base) {
            assert!((upper - base - 100.0).abs() < 1e-3, "{upper} over {base}");
        }
    }
}

/// #809: the rule for a query off the grid holds at a configured level, and
/// what a query partly on the grid answers inside is that level's.
#[test]
fn a_query_off_the_grid_is_not_found_at_a_configured_level() {
    let dir = two_levels();
    let engine = engine(dir.path(), Some(500.0)).unwrap();
    let names = [T2M.to_string()];
    let position = |point: &str| engine.query_position(point, None, Some(&names), None, None);
    let area = |coords: &str| engine.query_area(coords, None, Some(&names), None, None);
    let path = |coords: &str| engine.query_trajectory(coords, None, Some(&names), None, None);
    let inside = "POINT(36.8 -1.3)";
    let off = "POINT(120 -30)";
    // The grid ends half a 1° cell south of its last row at 5.25°S.
    assert!(position("POINT(37 -5.74)").is_ok());
    for answer in [
        position(off),
        position("POINT(37 -5.76)"),
        area("119,-31,121,-29"),
        path("LINESTRING(120 -30,121 -29)"),
    ] {
        assert!(
            matches!(answer, Err(DataServerError::LocationNotFound(_))),
            "{answer:?}"
        );
    }

    let mut series = Vec::new();
    engine
        .query_positions(
            &[off.to_string(), inside.to_string()],
            None,
            Some(&names),
            None,
            None,
            &mut |response| {
                let CoverageResponse::Single(coverage) = response else {
                    panic!("one series per point");
                };
                series.push(coverage.ranges[T2M].values.clone());
                Ok(())
            },
        )
        .unwrap();
    let CoverageResponse::Single(alone) = position(inside).unwrap() else {
        panic!("one series");
    };
    assert!(series[0].iter().all(Option::is_none));
    assert_eq!(series[1], alone.ranges[T2M].values);
    // The 500 hPa copy is the 2 m field in °C plus 100.
    assert!(series[1].iter().all(|v| v.is_some_and(|v| v > 100.0)));

    let CoverageResponse::Single(partly) = area("36,-8,38,-4").unwrap() else {
        panic!("one grid");
    };
    let values = &partly.ranges[T2M].values;
    assert!(
        values.iter().any(Option::is_none),
        "cells south of the grid"
    );
    assert!(values.iter().flatten().all(|&v| v > 100.0));
    assert!(values.iter().any(Option::is_some));
}

/// A level the files lack fails the collection, naming those they have.
#[test]
fn a_missing_level_names_the_available_ones() {
    let dir = two_levels();
    let Err(e) = engine(dir.path(), Some(700.0)) else {
        panic!("no file has level 700");
    };
    let message = e.to_string();
    assert!(
        message.contains("no level 700; the file has levels 850, 500"),
        "{message}"
    );
}

/// #39: a compressed file serves the level too, and one without it is
/// refused with the same reason.
#[test]
fn a_compressed_file_serves_its_configured_level() {
    let plain = two_levels();
    let bytes = std::fs::read(plain.path().join("levels.sqd")).unwrap();
    let served = |dir: &Path, level| answers(&engine(dir, level).unwrap());
    for (name, packing) in [
        ("levels.sqd.gz", Packing::Gzip),
        ("levels.sqd.bz2", Packing::Bzip2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), packed(&bytes, packing)).unwrap();
        let upper = served(dir.path(), Some(500.0));
        assert_eq!(upper, served(plain.path(), Some(500.0)), "{name}");
        assert_ne!(upper, served(dir.path(), None), "{name}");
        let Err(e) = engine(dir.path(), Some(700.0)) else {
            panic!("no level 700 in {name}");
        };
        assert!(e.to_string().contains("no level 700"), "{name}: {e}");
    }
}
