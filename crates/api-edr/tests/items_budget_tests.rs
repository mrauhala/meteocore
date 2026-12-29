//! #1610: EDR `items` bodies are admitted by the EDR response budget. The
//! budget is process-wide and sized once, so this binary sets it and holds
//! one test.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use tower::ServiceExt;

use api_edr::handlers::EdrState;
use api_edr::response_budget_metrics as metrics;
use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{Feature, FeaturePage, FeatureQuery, Geometry};
use ds_core::feature_engine::FeatureEngine;
use ds_core::model::{CoverageResponse, LocationSnapshot};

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
}

impl EdrEngine for Areas {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(Arc::new(LocationSnapshot::new(Vec::new())))
    }

    fn query_location(
        &self,
        location_id: &str,
        _datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _parameters: Option<&[String]>,
        _z: Option<&[f64]>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        Err(DataServerError::LocationNotFound(location_id.into()))
    }

    fn get_parameters(&self) -> Vec<String> {
        vec!["temperature".into()]
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        None
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        None
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec!["area".into()]
    }
}

fn app() -> axum::Router {
    let config: CollectionConfig = serde_json::from_value(serde_json::json!({
        "id": "areas", "title": "Areas", "description": "",
        "engine_type": "csv", "apis": ["edr"],
    }))
    .unwrap();
    api_edr::router(Arc::new(ArcSwap::from_pointee(EdrState {
        engines: HashMap::from([("areas".into(), Arc::new(Areas) as Arc<dyn EdrEngine>)]),
        feature_engines: HashMap::from([(
            "areas".into(),
            Arc::new(Areas) as Arc<dyn FeatureEngine>,
        )]),
        collections: HashMap::from([("areas".into(), config)]),
        styles: HashMap::new(),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    })))
}

async fn get(app: &axum::Router, query: &str) -> Response {
    let uri = format!("/collections/areas/items{query}");
    app.clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn items_are_admitted_before_they_are_built() {
    std::env::set_var("MC_EDR_RESPONSE_MEMORY_MB", "1");
    let app = app();
    assert_eq!(metrics(), (0, 1 << 20, 0));

    // A page no budget of this size can hold is a 400 naming `limit`, not
    // counted as shed.
    let refused = get(&app, "?limit=1000").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let body = refused.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("smaller limit"));
    // So is one item of that size.
    let refused = get(&app, "/coast").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(metrics(), (0, 1 << 20, 0));

    // A page that fits stays charged until it is delivered: unread pages
    // fill the budget, and the next is shed.
    let mut unread = Vec::new();
    let shed = loop {
        let response = get(&app, "?limit=6").await;
        if response.status() != StatusCode::OK {
            break response;
        }
        unread.push(response);
        assert!(unread.len() < 50, "unread pages are not charged");
    };
    assert!(!unread.is_empty());
    assert_eq!(shed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(shed.headers()["retry-after"], "1");
    assert_eq!(metrics().2, 1);
    drop(unread);
    assert_eq!(metrics().0, 0);

    for query in ["?limit=2&f=html", "?limit=6"] {
        let response = get(&app, query).await;
        assert_eq!(response.status(), StatusCode::OK, "{query}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("edrqueryendpoint"));
    }
}
