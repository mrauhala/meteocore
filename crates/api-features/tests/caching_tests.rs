//! Cache-Control + ETag / If-None-Match behavior (#499).
//!
//! Items responses carry a per-request `timeStamp`, so their ETag is
//! precomputed over the document with the timestamp excluded — otherwise
//! revalidation could never match. The other endpoints hash the body as-is.
//! Every tag is weak, `W/"…"`, and compared weakly (#1500).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use api_features::handlers::FeaturesState;
use ds_core::config::CollectionConfig;
use ds_core::error::DataServerError;
use ds_core::feature::*;
use ds_core::feature_engine::FeatureEngine;

struct MockFeatureEngine {
    features: Vec<Feature>,
}

impl MockFeatureEngine {
    fn new() -> Self {
        Self {
            features: vec![Feature {
                id: "helsinki".into(),
                geometry: Geometry::Point {
                    x: 24.9384,
                    y: 60.1699,
                }
                .into(),
                properties: {
                    // Several properties in a fresh-per-request HashMap: with
                    // serde_json's workspace-enabled `preserve_order`,
                    // unsorted map serialization would emit a different key
                    // order per request — the ETag/304 tests below would then
                    // fail, guarding the sorted-serialization fix.
                    let mut m = HashMap::new();
                    for (k, v) in [
                        ("name", "Helsinki"),
                        ("country", "FI"),
                        ("region", "Uusimaa"),
                        ("timezone", "Europe/Helsinki"),
                        ("kind", "capital"),
                        ("status", "active"),
                    ] {
                        m.insert(k.into(), PropertyValue::String(v.into()));
                    }
                    m.into()
                },
                related: Vec::new(),
            }],
        }
    }
}

impl FeatureEngine for MockFeatureEngine {
    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        let features: Vec<Feature> = self.features.iter().take(query.limit).cloned().collect();
        Ok(FeaturePage {
            number_matched: Some(self.features.len()),
            number_returned: features.len(),
            features,
            next_offset: None,
            next_cursor: None,
        })
    }

    fn get_feature(&self, feature_id: &str) -> Result<Feature, DataServerError> {
        self.features
            .iter()
            .find(|f| f.id == feature_id)
            .cloned()
            .ok_or_else(|| DataServerError::FeatureNotFound(feature_id.into()))
    }

    fn feature_count(&self) -> usize {
        self.features.len()
    }

    fn spatial_extent(&self) -> Option<[f64; 4]> {
        Some([23.7610, 60.1699, 24.9384, 61.4978])
    }
}

/// Vertices of each [`dense_areas`] ring, the closing one excluded.
const AREA_VERTICES: usize = 2_000;

/// A page of 100 polygons at full resolution, about 8 MB of GeoJSON: the
/// shape of a municipality-boundary collection (#1135).
fn dense_areas() -> Vec<Feature> {
    (0..100)
        .map(|i| {
            let (lon, lat) = (20.0 + (i % 10) as f64, 60.0 + (i / 10) as f64);
            let mut exterior: Vec<[f64; 2]> = (0..AREA_VERTICES)
                .map(|k| {
                    let a = std::f64::consts::TAU * k as f64 / AREA_VERTICES as f64;
                    [lon + 0.3 * a.cos(), lat + 0.2 * a.sin()]
                })
                .collect();
            exterior.push(exterior[0]);
            Feature {
                id: format!("area-{i}"),
                geometry: Geometry::Polygon {
                    exterior,
                    holes: Vec::new(),
                }
                .into(),
                properties: HashMap::from([(
                    "name".to_string(),
                    PropertyValue::String(format!("Area {i}")),
                )])
                .into(),
                related: Vec::new(),
            }
        })
        .collect()
}

/// The `areas` engine, built once: every request in this file builds a
/// router, and most never ask for `areas`.
static AREAS: LazyLock<Arc<dyn FeatureEngine>> = LazyLock::new(|| {
    Arc::new(MockFeatureEngine {
        features: dense_areas(),
    })
});

fn build_router() -> axum::Router {
    let engine: Arc<dyn FeatureEngine> = Arc::new(MockFeatureEngine::new());
    let mut engines: HashMap<String, Arc<dyn FeatureEngine>> = HashMap::new();
    let mut collections = HashMap::new();
    engines.insert("cities".to_string(), engine);
    collections.insert(
        "cities".to_string(),
        CollectionConfig {
            id: "cities".to_string(),
            title: "Cities".to_string(),
            description: "Test collection".to_string(),
            data_path: None,
            apis: vec!["features".to_string()],
            engine_type: "geojson".to_string(),
            keywords: Vec::new(),
            license: None,
            attribution: None,
            geotiff: None,
            querydata: None,
            wms: None,
            grib: None,
            zarr: None,
            odim: None,
            cap: None,
            postgis: None,
            nowcast: None,
            station_grid: None,
            period: None,
            bufr: None,
            satellite: None,
            netcdf: None,
            csv: None,
            preview: None,
            derive_wind: None,
            derive_geopotential_height: None,
            discovery: None,
            derive_humidity: None,
            allow_insecure_http: false,
            expected_interval: None,
        },
    );
    engines.insert("areas".to_string(), Arc::clone(&AREAS));
    let mut areas = collections["cities"].clone();
    areas.id = "areas".to_string();
    areas.title = "Areas".to_string();
    collections.insert("areas".to_string(), areas);
    api_features::router(Arc::new(ArcSwap::from_pointee(FeaturesState {
        engines,
        collections,
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        vector_tileset_ids: Default::default(),
        collection_pages: Default::default(),
        discovery: Default::default(),
    })))
}

async fn get_response(uri: &str, if_none_match: Option<&str>) -> axum::response::Response {
    let mut req = Request::builder().uri(uri);
    if let Some(inm) = if_none_match {
        req = req.header(header::IF_NONE_MATCH, inm);
    }
    build_router()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn header_str(resp: &axum::response::Response, name: header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn metadata_endpoints_carry_short_cache_control_and_etag() {
    for uri in ["/", "/conformance", "/collections", "/collections/cities"] {
        let resp = get_response(uri, None).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            header_str(&resp, header::CACHE_CONTROL),
            Some("public, max-age=60"),
            "{uri}"
        );
        assert!(header_str(&resp, header::ETAG).is_some(), "{uri}");
    }
}

#[tokio::test]
async fn items_etag_excludes_the_response_timestamp() {
    let resp = get_response("/collections/cities/items", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = header_str(&resp, header::ETAG).unwrap().to_owned();
    let body = resp.into_body().collect().await.unwrap().to_bytes();

    // The advertised ETag must equal the hash of the document with the
    // per-request timeStamp blanked — proving revalidation is immune to the
    // generation time (and that the middleware honoured the precomputed tag).
    let mut doc: Value = serde_json::from_slice(&body).unwrap();
    assert!(doc["timeStamp"].as_str().is_some_and(|t| !t.is_empty()));
    doc["timeStamp"] = json!("");
    let recomputed =
        ds_core::http_cache::weak_etag_of(serde_json::to_string(&doc).unwrap().as_bytes());
    assert_eq!(etag, recomputed);

    // And it revalidates: a second request (new timeStamp) still 304s.
    let second = get_response("/collections/cities/items", Some(&etag)).await;
    assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    let body = second.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty());

    // Weakly (RFC 9110 §13.1.2, #1500): the strong form of the tag, as a
    // client held it before the tags turned weak, matches too.
    let strong = etag.trim_start_matches("W/");
    let third = get_response("/collections/cities/items", Some(strong)).await;
    assert_eq!(third.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn items_cache_control_follows_the_datetime_window() {
    // Settled: closed interval entirely in the past.
    let resp = get_response(
        "/collections/cities/items?datetime=2024-01-01T00:00:00Z/2024-01-01T06:00:00Z",
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&resp, header::CACHE_CONTROL),
        Some("public, max-age=86400")
    );

    // Open-ended or absent windows stay short.
    for uri in [
        "/collections/cities/items",
        "/collections/cities/items?datetime=../2024-01-01T06:00:00Z",
        "/collections/cities/items?datetime=2024-01-01T00:00:00Z/..",
        // The open side left empty.
        "/collections/cities/items?datetime=/2024-01-01T06:00:00Z",
        "/collections/cities/items?datetime=2024-01-01T00:00:00Z/",
    ] {
        let resp = get_response(uri, None).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            header_str(&resp, header::CACHE_CONTROL),
            Some("public, max-age=60"),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn single_feature_revalidates_to_304() {
    let first = get_response("/collections/cities/items/helsinki", None).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        header_str(&first, header::CACHE_CONTROL),
        Some("public, max-age=60")
    );
    let etag = header_str(&first, header::ETAG).unwrap().to_owned();

    let second = get_response("/collections/cities/items/helsinki", Some(&etag)).await;
    assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(header_str(&second, header::ETAG), Some(etag.as_str()));
    let body = second.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty());
}

#[tokio::test]
async fn error_responses_are_left_alone() {
    let resp = get_response("/collections/cities/items/nope", None).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(resp.headers().get(header::ETAG).is_none());
    assert!(resp.headers().get(header::CACHE_CONTROL).is_none());
}

#[tokio::test]
async fn feature_representations_have_distinct_stable_etags_and_vary() {
    for path in [
        "/collections/cities/items",
        "/collections/cities/items/helsinki",
    ] {
        let json = get_response(path, None).await;
        let json_etag = header_str(&json, header::ETAG).unwrap().to_owned();
        assert_eq!(header_str(&json, header::VARY), Some("accept"));
        // Same URL, selected by Accept: this catches shared-cache poisoning.
        let request = |etag: &str| {
            Request::builder()
                .uri(path)
                .header(header::ACCEPT, "text/html")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap()
        };
        let html = build_router().oneshot(request(&json_etag)).await.unwrap();
        assert_eq!(html.status(), StatusCode::OK);
        assert_eq!(header_str(&html, header::VARY), Some("accept"));
        assert_eq!(
            header_str(&html, header::CACHE_CONTROL),
            Some("public, max-age=60")
        );
        let html_etag = header_str(&html, header::ETAG).unwrap().to_owned();
        assert_ne!(html_etag, json_etag);
        let cached = build_router().oneshot(request(&html_etag)).await.unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(header_str(&cached, header::VARY), Some("accept"));
        assert_eq!(header_str(&cached, header::ETAG), Some(html_etag.as_str()));
        assert_eq!(
            header_str(&cached, header::CACHE_CONTROL),
            Some("public, max-age=60")
        );
        assert!(cached
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());
        assert_eq!(
            get_response(path, Some(&html_etag)).await.status(),
            StatusCode::OK
        );
    }
    let html = get_response(
        "/collections/cities/items?f=html&datetime=2020-01-01T00:00:00Z/2020-01-02T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(
        header_str(&html, header::CACHE_CONTROL),
        Some(ds_core::http_cache::CACHE_CONTROL_SETTLED)
    );
}

async fn body_text(resp: axum::response::Response) -> String {
    String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap()
}

/// The listing's map draws simplified shapes within a vertex budget, so a
/// page of large polygons stays small (#1135). The page is rendered once:
/// its ETag is the hash of that render with the generation time blank, and
/// an identical request revalidates.
#[tokio::test]
async fn items_html_of_large_polygons_stays_within_a_byte_budget() {
    let uri = "/collections/areas/items?f=html&limit=100";
    let first = get_response(uri, None).await;
    assert_eq!(first.status(), StatusCode::OK);
    let etag = header_str(&first, header::ETAG).unwrap().to_owned();
    let html = body_text(first).await;
    // Full resolution embedded about 8 MB of map data here.
    assert!(html.len() < 400_000, "{} bytes", html.len());
    let map_data = html
        .split_once("<div id=\"map-data\" hidden>")
        .and_then(|(_, rest)| rest.split_once("</div>"))
        .map(|(data, _)| data)
        .unwrap();
    assert!(
        map_data.len() < 64_000,
        "{} bytes of map data",
        map_data.len()
    );
    let map: Value = serde_json::from_str(
        &map_data
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
    .unwrap();
    let drawn = map["features"].as_array().unwrap();
    assert_eq!(drawn.len(), 100, "every feature of the page is drawn");
    for feature in drawn {
        let ring = feature["geometry"]["coordinates"][0].as_array().unwrap();
        assert_eq!(feature["geometry"]["type"], "Polygon");
        assert!((4..100).contains(&ring.len()), "{} positions", ring.len());
        assert_eq!(ring.first(), ring.last());
    }

    let (head, rest) = html.split_once("<time>").unwrap();
    let (stamp, tail) = rest.split_once("</time>").unwrap();
    assert!(!stamp.is_empty(), "the page states its generation time");
    let blank = format!("{head}<time></time>{tail}");
    assert_eq!(etag, ds_core::http_cache::weak_etag_of(blank.as_bytes()));

    let second = get_response(uri, None).await;
    assert_eq!(header_str(&second, header::ETAG), Some(etag.as_str()));
    let revalidated = get_response(uri, Some(&etag)).await;
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
}

/// Only the HTML map is simplified: GeoJSON keeps every vertex.
#[tokio::test]
async fn items_geojson_keeps_every_vertex_of_large_polygons() {
    let resp = get_response("/collections/areas/items?f=json&limit=100", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let doc: Value = serde_json::from_str(&body_text(resp).await).unwrap();
    let features = doc["features"].as_array().unwrap();
    assert_eq!(features.len(), 100);
    for feature in features {
        let ring = feature["geometry"]["coordinates"][0].as_array().unwrap();
        assert_eq!(ring.len(), AREA_VERTICES + 1);
    }
}
