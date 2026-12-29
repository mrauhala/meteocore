//! #1610: what encoding a page of features allocates, against the
//! `Footprint` the response budgets reserve for it. The counting allocator
//! counts every thread, so this binary holds one test.

use std::collections::HashMap;
use std::sync::Arc;

use api_features::crs::ResponseCrs;
use api_features::response::{feature_page_to_geojson, Annotations};
use api_features::response_budget::{encode, Footprint};
use ds_core::feature::{Feature, FeaturePage, Geometry, PropertyValue};
use ds_core::heap::Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ROOT: &str = "https://api.example.com/features";

/// Feature `i` with a geometry of `vertices` and, if `described`, properties.
fn feature(i: usize, vertices: usize, described: bool) -> Feature {
    let position = |v: usize| {
        let a = v as f64 / vertices as f64 * std::f64::consts::TAU;
        [-120.0 + a.cos() / 3.0, -60.0 + a.sin() / 3.0]
    };
    let geometry = match vertices {
        0 => Geometry::Null,
        1 => Geometry::Point { x: 25.1, y: 60.2 },
        n => Geometry::MultiPolygon {
            polygons: vec![((0..n).map(position).collect(), Vec::new())],
        },
    };
    let mut properties = HashMap::from([
        ("name".into(), PropertyValue::String(format!("Area {i}"))),
        ("population".into(), PropertyValue::Integer(i as i64)),
        ("density".into(), PropertyValue::Float(i as f64 / 7.0)),
        (
            "codes".into(),
            PropertyValue::List(vec![PropertyValue::String("DBZH".into()); 5]),
        ),
    ]);
    if !described {
        properties.clear();
    }
    Feature {
        id: format!("area-{i}"),
        geometry: Arc::new(geometry),
        properties: Arc::new(properties),
        related: Vec::new(),
    }
}

/// The estimate covers what the document and its text hold, and is at most
/// 1.6 times it, so a budget refuses about what it says it does.
#[test]
fn a_footprint_covers_what_encoding_a_page_allocates() {
    for (features, vertices, described) in [
        (1000, 1, true),
        (1000, 1, false),
        (1000, 0, true),
        (50, 2_000, true),
        (1, 200_000, true),
    ] {
        let page = FeaturePage {
            features: (0..features)
                .map(|i| feature(i, vertices, described))
                .collect(),
            number_matched: Some(features),
            number_returned: features,
            next_offset: None,
            next_cursor: None,
        };
        let footprint = Footprint::of(&page.features, "areas", ROOT);
        let before = Counting::live();
        let doc = feature_page_to_geojson(
            &page,
            "areas",
            features,
            0,
            None,
            "",
            "",
            ROOT,
            &ResponseCrs::default(),
            &Annotations::default(),
        );
        // At its size, not its reserved length: the pages past it are never
        // touched.
        let (mut bytes, _) = encode(&doc, "2026-01-01T00:00:00Z", footprint.body());
        assert!(
            bytes.len() as u64 <= footprint.body() + 1024,
            "{features} × {vertices}: {} bytes of text, estimated {}",
            bytes.len(),
            footprint.body()
        );
        bytes.shrink_to_fit();
        let held = (Counting::live() - before) as f64;
        let estimate = footprint.geojson() as f64;
        assert!(
            estimate >= held * 0.99 && estimate <= held * 1.6,
            "{features} × {vertices}: {held} bytes held, estimated {estimate}"
        );
    }
}
