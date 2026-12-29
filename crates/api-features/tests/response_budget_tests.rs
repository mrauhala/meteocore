//! #1610: `/items` bodies are admitted by the Features response budget. The
//! budget is process-wide and sized once, so this binary sets it and holds
//! one test.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use tower::ServiceExt;

use api_features::handlers::FeaturesState;
use api_features::response_budget::metrics;
use ds_core::config::CollectionConfig;
use ds_core::error::DataServerError;
use ds_core::feature::{Feature, FeaturePage, FeatureQuery, Geometry};
use ds_core::feature_engine::FeatureEngine;

/// A thousand polygons of 500 vertices each; the feature `coast` has
/// 100 000.
struct Areas;

const COUNT: usize = 1000;

fn area(id: String, vertices: usize) -> Feature {
    let position = |v: usize| {
        let a = v as f64 / vertices as f64 * std::f64::consts::TAU;
        [25.0 + a.cos(), 60.0 + a.sin()]
    };
    Feature {
        id,
        geometry: Arc::new(Geometry::Polygon {
            exterior: (0..vertices).map(position).collect(),
            holes: Vec::new(),
        }),
        properties: Arc::new(HashMap::new()),
        related: Vec::new(),
    }
}

impl FeatureEngine for Areas {
    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        let n = query.limit.min(COUNT);
        Ok(FeaturePage {
            features: (0..n).map(|i| area(format!("a{i}"), 500)).collect(),
            number_matched: Some(COUNT),
            number_returned: n,
            next_offset: Some(n),
            next_cursor: None,
        })
    }

    fn get_feature(&self, _: &str) -> Result<Feature, DataServerError> {
        Ok(area("coast".into(), 100_000))
    }

    fn feature_count(&self) -> usize {
        COUNT
    }
}

fn app() -> axum::Router {
    let config: CollectionConfig = serde_json::from_value(serde_json::json!({
        "id": "areas", "title": "Areas", "description": "",
        "engine_type": "geojson", "apis": ["features"],
    }))
    .unwrap();
    api_features::router(Arc::new(ArcSwap::from_pointee(FeaturesState {
        engines: HashMap::from([("areas".into(), Arc::new(Areas) as Arc<dyn FeatureEngine>)]),
        collections: HashMap::from([("areas".into(), config)]),
        discovery: Default::default(),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        vector_tileset_ids: Default::default(),
        collection_pages: Default::default(),
    })))
}

async fn get(app: &axum::Router, query: &str) -> Response {
    let uri = format!("/collections/areas/items{query}");
    app.clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn description(response: Response) -> String {
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    body["description"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn items_are_admitted_before_they_are_built() {
    std::env::set_var("MC_FEATURES_RESPONSE_MEMORY_MB", "1");
    let app = app();
    assert_eq!(metrics(), (0, 1 << 20, 0));

    // A page no budget of this size can hold is a 400 naming `limit`, not
    // counted as shed.
    let refused = get(&app, "?limit=1000").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let message = description(refused).await;
    assert!(message.contains("smaller limit"), "{message}");
    assert_eq!(metrics(), (0, 1 << 20, 0));
    // So is one feature of that size, on its own route.
    let refused = get(&app, "/coast").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    // A page that fits as GeoJSON but not as HTML says so.
    let refused = get(&app, "?limit=6&f=html").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let page = refused.into_body().collect().await.unwrap().to_bytes();
    let page = String::from_utf8(page.to_vec()).unwrap();
    assert!(page.contains("f=json"), "{page}");

    // A page that fits is served, and stays charged for what it holds until
    // it is delivered: unread pages fill the budget, and the next is shed.
    let mut unread = Vec::new();
    let shed = loop {
        let response = get(&app, "?limit=6").await;
        if response.status() != StatusCode::OK {
            break response;
        }
        let length = metrics().0;
        assert!(length > 0 && length < 1 << 20);
        unread.push(response);
        assert!(unread.len() < 50, "unread pages are not charged");
    };
    assert!(!unread.is_empty());
    assert_eq!(shed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(shed.headers()["retry-after"], "1");
    assert_eq!(metrics().2, 1);
    drop(unread);
    assert_eq!(metrics().0, 0);

    let response = get(&app, "?limit=6").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(doc["features"].as_array().unwrap().len(), 6);
    assert_eq!(doc["timeStamp"].as_str().unwrap().len(), 20);
}
