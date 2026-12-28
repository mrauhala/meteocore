//! EDR queries over STAC windows whose host has stopped answering (#1418).
//! Their on-demand listings end at the 30 s EDR deadline and give their query
//! slots back, which every collection shares. Before, each listing went on
//! for up to ten minutes past its client's 504 and kept its slot.
//!
//! In a test binary of its own: it takes every EDR query slot of the process,
//! and waits the real deadline out.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use ds_core::config::{CollectionConfig, GeoTiffConfig};
use ds_core::edr_engine::EdrEngine;
use engine_geotiff::GeoTiffEngine;

/// A STAC API that answers its collection and never its items.
async fn stalled_stac() -> String {
    let collection = || async { axum::Json(serde_json::json!({ "extent": {} })) };
    let items = || async { std::future::pending::<StatusCode>().await };
    let app = axum::Router::new()
        .route("/collections/radar", axum::routing::get(collection))
        .route("/collections/radar/items", axum::routing::get(items));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn engine(id: &str, data_path: Option<&str>, config: serde_json::Value) -> Arc<dyn EdrEngine> {
    let config: GeoTiffConfig = serde_json::from_value(config).unwrap();
    Arc::new(GeoTiffEngine::new(id, data_path, &config).unwrap())
}

async fn position(router: &axum::Router, id: &str, datetime: &str) -> StatusCode {
    let uri = format!("/collections/{id}/position?coords=POINT(25.4%2064.64)&datetime={datetime}");
    let request = Request::get(uri).body(Body::empty()).unwrap();
    router.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn listings_give_their_query_slots_back_at_the_deadline() {
    let base = stalled_stac().await;
    let stac = engine(
        "stac",
        None,
        serde_json::json!({
            "parameter": "reflectivity", "unit": "dBZ",
            "stac_url": format!("{base}/collections/radar/items"),
            "stac_asset_allowlist": [format!("{base}/data/")],
        }),
    );
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/radar-tm35fin");
    let local = engine(
        "local",
        Some(fixtures),
        serde_json::json!({
            "filename_template": "radar_tm35_%Y%m%dT%H%MZ.tif",
            "parameter": "reflectivity", "unit": "dBZ",
        }),
    );
    let collection = |id: &str| -> (String, CollectionConfig) {
        let config = serde_json::json!({
            "id": id, "title": id, "description": id, "engine_type": "geotiff",
        });
        (id.to_string(), serde_json::from_value(config).unwrap())
    };
    let router = api_edr::router(Arc::new(ArcSwap::from_pointee(
        api_edr::handlers::EdrState {
            engines: HashMap::from([("stac".into(), stac), ("local".into(), local)]),
            feature_engines: HashMap::new(),
            collections: HashMap::from([collection("stac"), collection("local")]),
            discovery: Default::default(),
            styles: HashMap::new(),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        },
    )));

    // Every slot lists a window of its own.
    let queries: Vec<_> = (0..ds_executor::query_workers())
        .map(|i| {
            let router = router.clone();
            let datetime = format!("2026-04-{:02}T00:00:00Z", i + 1);
            tokio::spawn(async move { position(&router, "stac", &datetime).await })
        })
        .collect();
    for query in queries {
        assert_eq!(query.await.unwrap(), StatusCode::GATEWAY_TIMEOUT);
    }

    let asked = Instant::now();
    let status = position(&router, "local", "2026-04-06T06:40:00Z").await;
    assert_eq!(status, StatusCode::OK);
    assert!(asked.elapsed() < Duration::from_secs(10), "a slot was free");
}
