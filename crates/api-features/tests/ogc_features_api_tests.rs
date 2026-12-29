use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use api_features::handlers::FeaturesState;
use ds_core::config::CollectionConfig;
use ds_core::error::DataServerError;
use ds_core::feature::*;
use ds_core::feature_engine::FeatureEngine;

// ---------------------------------------------------------------------------
// Mock engine
// ---------------------------------------------------------------------------

struct MockFeatureEngine {
    features: Vec<Feature>,
    extent: Option<[f64; 4]>,
}

impl MockFeatureEngine {
    fn new() -> Self {
        let features = vec![
            Feature {
                id: "helsinki".into(),
                geometry: Geometry::Point {
                    x: 24.9384,
                    y: 60.1699,
                }
                .into(),
                properties: {
                    let mut m = HashMap::new();
                    m.insert("name".into(), PropertyValue::String("Helsinki".into()));
                    m.insert("population".into(), PropertyValue::Integer(658457));
                    m.into()
                },
                related: Vec::new(),
            },
            Feature {
                id: "tampere".into(),
                geometry: Geometry::Point {
                    x: 23.7610,
                    y: 61.4978,
                }
                .into(),
                properties: {
                    let mut m = HashMap::new();
                    m.insert("name".into(), PropertyValue::String("Tampere".into()));
                    m.insert("population".into(), PropertyValue::Integer(244315));
                    m.into()
                },
                related: Vec::new(),
            },
            Feature {
                id: "no-location".into(),
                geometry: Geometry::Null.into(),
                properties: {
                    let mut m = HashMap::new();
                    m.insert("name".into(), PropertyValue::String("Unknown".into()));
                    m.into()
                },
                related: Vec::new(),
            },
        ];
        Self {
            extent: Some([23.7610, 60.1699, 24.9384, 61.4978]),
            features,
        }
    }
}

impl FeatureEngine for MockFeatureEngine {
    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        let mut filtered: Vec<&Feature> = self.features.iter().collect();

        if let Some(bbox) = &query.bbox {
            filtered.retain(|f| {
                if let Some(b) = f.geometry.bbox() {
                    bbox.intersects_bbox(&b)
                } else {
                    false
                }
            });
        }

        let number_matched = filtered.len();
        let offset = query.offset.min(number_matched);
        let end = offset.saturating_add(query.limit).min(number_matched);
        let page: Vec<Feature> = filtered[offset..end].iter().map(|f| (*f).clone()).collect();
        let number_returned = page.len();
        let next_offset = if end < number_matched {
            Some(end)
        } else {
            None
        };

        Ok(FeaturePage {
            features: page,
            number_matched: Some(number_matched),
            number_returned,
            next_offset,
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
        self.extent
    }
}

/// The mock without a time dimension (a static file, a station inventory).
struct TimelessEngine(MockFeatureEngine);

impl FeatureEngine for TimelessEngine {
    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        self.0.get_features(query)
    }
    fn get_feature(&self, feature_id: &str) -> Result<Feature, DataServerError> {
        self.0.get_feature(feature_id)
    }
    fn feature_count(&self) -> usize {
        self.0.feature_count()
    }
    fn has_time_dimension(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn build_router() -> axum::Router {
    build_router_with(Arc::new(MockFeatureEngine::new()))
}

/// The "cities" collection over any engine.
fn build_router_with(engine: Arc<dyn FeatureEngine>) -> axum::Router {
    let mut engines = HashMap::new();
    let mut collections = HashMap::new();

    engines.insert("cities".to_string(), engine);
    collections.insert(
        "cities".to_string(),
        CollectionConfig {
            id: "cities".to_string(),
            title: "Finnish Cities".to_string(),
            description: "City points for testing".to_string(),
            data_path: None,
            apis: vec!["features".to_string()],
            engine_type: "mock".to_string(),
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

    let state = Arc::new(ArcSwap::from_pointee(FeaturesState {
        engines,
        collections,
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        vector_tileset_ids: Default::default(),
        collection_pages: Default::default(),
        discovery: Default::default(),
    }));
    api_features::router(state)
}

async fn get(uri: &str) -> (StatusCode, Value) {
    let app = build_router();
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    (status, json)
}

async fn get_with_headers(uri: &str) -> (StatusCode, axum::http::HeaderMap, Value) {
    let app = build_router();
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    (status, headers, json)
}

// ---------------------------------------------------------------------------
// Landing page tests
// ---------------------------------------------------------------------------

mod landing_page {
    use super::*;

    #[tokio::test]
    async fn returns_200() {
        let (status, _) = get("/").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn has_title() {
        let (_, json) = get("/").await;
        assert!(json["title"].is_string());
    }

    #[tokio::test]
    async fn has_required_links() {
        let (_, json) = get("/").await;
        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "self"));
        assert!(links.iter().any(|l| l["rel"] == "service-desc"));
        assert!(links.iter().any(|l| l["rel"] == "conformance"));
        assert!(links.iter().any(|l| l["rel"] == "data"));
    }

    #[tokio::test]
    async fn links_have_href_and_rel() {
        let (_, json) = get("/").await;
        let links = json["links"].as_array().unwrap();
        for link in links {
            assert!(link["href"].is_string(), "link missing href: {link}");
            assert!(link["rel"].is_string(), "link missing rel: {link}");
        }
    }

    #[tokio::test]
    async fn service_desc_link_has_openapi_type() {
        let (_, json) = get("/").await;
        let links = json["links"].as_array().unwrap();
        let desc = links.iter().find(|l| l["rel"] == "service-desc").unwrap();
        assert!(
            desc["type"].as_str().unwrap().contains("openapi"),
            "service-desc link should have OpenAPI type"
        );
    }
}

// ---------------------------------------------------------------------------
// Conformance tests
// ---------------------------------------------------------------------------

mod conformance {
    use super::*;

    #[tokio::test]
    async fn returns_200() {
        let (status, _) = get("/conformance").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn has_conforms_to() {
        let (_, json) = get("/conformance").await;
        assert!(json["conformsTo"].is_array());
    }

    #[tokio::test]
    async fn declares_core() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("conf/core")));
    }

    #[tokio::test]
    async fn declares_geojson() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("conf/geojson")));
    }

    #[tokio::test]
    async fn declares_oas30() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("conf/oas30")));
    }
}

// ---------------------------------------------------------------------------
// API definition tests
// ---------------------------------------------------------------------------

mod api_definition {
    use super::*;

    #[tokio::test]
    async fn returns_200() {
        let (status, _) = get("/api").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn has_openapi_version() {
        let (_, json) = get("/api").await;
        assert!(json["openapi"].as_str().unwrap().starts_with("3.0"));
    }

    #[tokio::test]
    async fn has_info() {
        let (_, json) = get("/api").await;
        assert!(json["info"]["title"].is_string());
        assert!(json["info"]["version"].is_string());
    }

    #[tokio::test]
    async fn has_paths() {
        let (_, json) = get("/api").await;
        assert!(json["paths"].is_object());
    }

    #[tokio::test]
    async fn has_collection_item_paths() {
        let (_, json) = get("/api").await;
        let paths = json["paths"].as_object().unwrap();
        assert!(paths.contains_key("/features/collections/cities/items"));
    }
}

// ---------------------------------------------------------------------------
// Collections tests
// ---------------------------------------------------------------------------

mod collections {
    use super::*;

    #[tokio::test]
    async fn returns_200() {
        let (status, _) = get("/collections").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn has_collections_array() {
        let (_, json) = get("/collections").await;
        assert!(json["collections"].is_array());
    }

    #[tokio::test]
    async fn collections_not_empty() {
        let (_, json) = get("/collections").await;
        assert!(!json["collections"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn each_collection_has_id_and_title() {
        let (_, json) = get("/collections").await;
        for c in json["collections"].as_array().unwrap() {
            assert!(c["id"].is_string());
            assert!(c["title"].is_string());
        }
    }

    #[tokio::test]
    async fn collection_has_links() {
        let (_, json) = get("/collections").await;
        for c in json["collections"].as_array().unwrap() {
            let links = c["links"].as_array().unwrap();
            assert!(links.iter().any(|l| l["rel"] == "self"));
            assert!(links.iter().any(|l| l["rel"] == "items"));
        }
    }

    #[tokio::test]
    async fn collection_has_crs() {
        let (_, json) = get("/collections").await;
        for c in json["collections"].as_array().unwrap() {
            assert!(c["crs"].is_array());
            let crs = c["crs"].as_array().unwrap();
            assert!(crs.iter().any(|v| v.as_str().unwrap().contains("CRS84")));
        }
    }

    #[tokio::test]
    async fn collection_has_extent() {
        let (_, json) = get("/collections").await;
        let c = &json["collections"][0];
        assert!(c["extent"]["spatial"]["bbox"].is_array());
        assert!(c["extent"]["spatial"]["crs"].is_string());
    }

    #[tokio::test]
    async fn collection_detail_returns_200() {
        let (status, _) = get("/collections/cities").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn collection_detail_has_id() {
        let (_, json) = get("/collections/cities").await;
        assert_eq!(json["id"], "cities");
    }

    #[tokio::test]
    async fn collection_detail_omits_nonstandard_apis_field() {
        // `apis` is a vendor extension with no OGC schema; it must not leak
        // into the standard collection JSON.
        let (_, json) = get("/collections/cities").await;
        assert!(
            json.get("apis").is_none(),
            "apis must not be present in the standard collection JSON"
        );
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) = get("/collections/nonexistent").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// At the shared root a raster collection exists without feature
    /// items; the items 404 must not claim the collection is missing
    /// (#811).
    #[tokio::test]
    async fn items_404_says_no_feature_items() {
        for uri in ["/collections/raster/items", "/collections/raster/items/1"] {
            let (status, json) = get(uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            let description = json["description"].as_str().unwrap_or_default();
            assert!(
                description.contains("no feature items"),
                "{uri}: {description}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Vector-tile discovery tests
// ---------------------------------------------------------------------------

mod vector_tile_discovery {
    use super::*;

    fn build_router_with_tiles() -> axum::Router {
        api_features::router(build_state_with_tiles())
    }

    fn build_state_with_tiles() -> api_features::handlers::AppState {
        // State seeded with a collection that advertises both Features and
        // Tiles, mirroring how server/admin.rs would wire a real geojson
        // collection that the operator opted into vector tiles for.
        let engine: Arc<dyn FeatureEngine> = Arc::new(MockFeatureEngine::new());
        let mut engines = HashMap::new();
        let mut collections = HashMap::new();
        engines.insert("cities".to_string(), engine);
        collections.insert(
            "cities".to_string(),
            CollectionConfig {
                id: "cities".to_string(),
                title: "Finnish Cities".to_string(),
                description: "City points for testing".to_string(),
                data_path: None,
                apis: vec!["features".to_string(), "tiles".to_string()],
                engine_type: "mock".to_string(),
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
        Arc::new(ArcSwap::from_pointee(FeaturesState {
            engines,
            collections,
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            vector_tileset_ids: ["cities".to_string()].into(),
            collection_pages: Default::default(),
            discovery: Default::default(),
        }))
    }

    async fn fetch(uri: &str) -> Value {
        let app = build_router_with_tiles();
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn collection_with_tiles_api_still_omits_apis_array() {
        // Even when the operator wires both Features and Tiles, the vendor
        // `apis` field stays out of the standard collection JSON — discovery
        // is via the `tilesets-vector` link asserted below.
        let json = fetch("/collections/cities").await;
        assert!(
            json.get("apis").is_none(),
            "apis must not be present in the standard collection JSON"
        );
    }

    #[tokio::test]
    async fn collection_with_tiles_api_emits_tileset_link() {
        let json = fetch("/collections/cities").await;
        let links = json["links"].as_array().expect("links must be present");
        let tileset_link = links
            .iter()
            .find(|l| {
                l["rel"].as_str() == Some("http://www.opengis.net/def/rel/ogc/1.0/tilesets-vector")
            })
            .expect("collection with apis=[tiles] must advertise a vector tileset link");
        // Per OGC API – Tiles 1.0 §7.1 the `tilesets-vector` rel targets the
        // tilesets-list resource (returns JSON), not a tile URL template, so
        // the type is `application/json` and there is no `templated` flag.
        assert_eq!(tileset_link["type"].as_str().unwrap(), "application/json");
        assert!(
            tileset_link.get("templated").is_none(),
            "tilesets-vector link must not carry the `templated` HAL-ism: \
             it points at a concrete tilesets-list URL, not a template"
        );
        let href = tileset_link["href"].as_str().unwrap();
        // No WebMercatorQuad hardcode — the list enumerates every supported
        // TileMatrixSet, so the discovery link stays correct if another TMS
        // is added later.
        assert!(
            href.ends_with("/tiles/collections/cities/tiles"),
            "tilesets-vector href must be the tilesets-list endpoint, got: {href}"
        );
        assert!(!href.contains("WebMercatorQuad"));
        assert!(!href.contains("f=mvt"));
    }

    #[tokio::test]
    async fn collection_omits_tileset_link_when_tiles_serves_no_vector_tiles() {
        // `apis` lists tiles, but the Tiles service may only render map tiles
        // for the collection (nowcast) or register other ids (per-site
        // volumes). The link follows the vector-tile registry (#789).
        let app = {
            let mut state = (**build_state_with_tiles().load()).clone();
            state.vector_tileset_ids.clear();
            api_features::router(Arc::new(ArcSwap::from_pointee(state)))
        };
        let req = Request::builder()
            .uri("/collections/cities")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert!(!json["links"].as_array().unwrap().iter().any(|l| {
            l["rel"].as_str() == Some("http://www.opengis.net/def/rel/ogc/1.0/tilesets-vector")
        }));
    }

    #[tokio::test]
    async fn collection_without_tiles_api_does_not_emit_tileset_link() {
        // Reuse the standard `build_router()` fixture (via `get`), which
        // seeds `cities` with `apis: ["features"]` only — exactly the
        // config this assertion needs. The conditional in
        // `build_collection_metadata` must omit the `tilesets-vector`
        // link when `tiles` is absent.
        let (_, json) = get("/collections/cities").await;
        let links = json["links"].as_array().expect("links must be present");
        assert!(
            !links.iter().any(|l| {
                l["rel"].as_str() == Some("http://www.opengis.net/def/rel/ogc/1.0/tilesets-vector")
            }),
            "collection without `tiles` in apis must not emit a tilesets-vector link"
        );
    }
}

// ---------------------------------------------------------------------------
// Items tests
// ---------------------------------------------------------------------------

mod items {
    use super::*;

    #[tokio::test]
    async fn returns_200() {
        let (status, _) = get("/collections/cities/items").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn returns_geojson_content_type() {
        let (_, headers, _) = get_with_headers("/collections/cities/items").await;
        let ct = headers.get("content-type").unwrap().to_str().unwrap();
        assert!(
            ct.contains("application/geo+json"),
            "Expected geo+json content type, got: {ct}"
        );
    }

    #[tokio::test]
    async fn is_feature_collection() {
        let (_, json) = get("/collections/cities/items").await;
        assert_eq!(json["type"], "FeatureCollection");
    }

    #[tokio::test]
    async fn has_features_array() {
        let (_, json) = get("/collections/cities/items").await;
        assert!(json["features"].is_array());
    }

    #[tokio::test]
    async fn has_number_matched() {
        let (_, json) = get("/collections/cities/items").await;
        assert!(json["numberMatched"].is_number());
        assert_eq!(json["numberMatched"], 3);
    }

    #[tokio::test]
    async fn has_number_returned() {
        let (_, json) = get("/collections/cities/items").await;
        assert!(json["numberReturned"].is_number());
    }

    #[tokio::test]
    async fn has_timestamp() {
        let (_, json) = get("/collections/cities/items").await;
        assert!(json["timeStamp"].is_string());
    }

    #[tokio::test]
    async fn has_links() {
        let (_, json) = get("/collections/cities/items").await;
        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "self"));
    }

    #[tokio::test]
    async fn features_have_required_structure() {
        let (_, json) = get("/collections/cities/items").await;
        for f in json["features"].as_array().unwrap() {
            assert_eq!(f["type"], "Feature");
            assert!(f["id"].is_string());
            assert!(f.get("geometry").is_some());
            assert!(f.get("properties").is_some());
        }
    }

    #[tokio::test]
    async fn null_geometry_serialized_as_null() {
        let (_, json) = get("/collections/cities/items").await;
        let features = json["features"].as_array().unwrap();
        let no_loc = features.iter().find(|f| f["id"] == "no-location").unwrap();
        assert!(no_loc["geometry"].is_null());
    }

    #[tokio::test]
    async fn feature_links_include_self_and_collection() {
        let (_, json) = get("/collections/cities/items").await;
        let f = &json["features"][0];
        let links = f["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "self"));
        assert!(links.iter().any(|l| l["rel"] == "collection"));
    }

    #[tokio::test]
    async fn pagination_limit() {
        let (_, json) = get("/collections/cities/items?limit=1").await;
        assert_eq!(json["numberReturned"], 1);
        assert_eq!(json["numberMatched"], 3);
        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "next"));
    }

    #[tokio::test]
    async fn pagination_offset() {
        let (_, json) = get("/collections/cities/items?limit=1&offset=1").await;
        assert_eq!(json["numberReturned"], 1);
        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "prev"));
    }

    #[tokio::test]
    async fn bbox_filter() {
        // Bbox covering only Helsinki area
        let (_, json) = get("/collections/cities/items?bbox=24.5,60.0,25.5,60.5").await;
        assert_eq!(json["numberMatched"], 1);
        let features = json["features"].as_array().unwrap();
        assert_eq!(features[0]["id"], "helsinki");
    }

    #[tokio::test]
    async fn bbox_no_match() {
        let (_, json) = get("/collections/cities/items?bbox=0.0,0.0,1.0,1.0").await;
        assert_eq!(json["numberMatched"], 0);
    }

    #[tokio::test]
    async fn invalid_bbox_returns_400() {
        let (status, _) = get("/collections/cities/items?bbox=not,valid,bbox,here").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) = get("/collections/nonexistent/items").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn limit_clamped_to_max() {
        // limit > MAX_LIMIT (1000) should be clamped, not error
        let (status, _) = get("/collections/cities/items?limit=9999").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn limit_zero_clamped_to_one() {
        // limit=0 clamped to 1 per spec minimum
        let (status, json) = get("/collections/cities/items?limit=0").await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["numberReturned"].as_u64().unwrap() >= 1);
    }
}

// ---------------------------------------------------------------------------
// Single item tests
// ---------------------------------------------------------------------------

mod single_item {
    use super::*;

    #[tokio::test]
    async fn returns_200() {
        let (status, _) = get("/collections/cities/items/helsinki").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn returns_geojson_content_type() {
        let (_, headers, _) = get_with_headers("/collections/cities/items/helsinki").await;
        let ct = headers.get("content-type").unwrap().to_str().unwrap();
        assert!(ct.contains("application/geo+json"));
    }

    #[tokio::test]
    async fn is_feature() {
        let (_, json) = get("/collections/cities/items/helsinki").await;
        assert_eq!(json["type"], "Feature");
        assert_eq!(json["id"], "helsinki");
    }

    #[tokio::test]
    async fn has_geometry() {
        let (_, json) = get("/collections/cities/items/helsinki").await;
        assert_eq!(json["geometry"]["type"], "Point");
    }

    #[tokio::test]
    async fn has_properties() {
        let (_, json) = get("/collections/cities/items/helsinki").await;
        assert_eq!(json["properties"]["name"], "Helsinki");
    }

    #[tokio::test]
    async fn has_links() {
        let (_, json) = get("/collections/cities/items/helsinki").await;
        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "self"));
        assert!(links.iter().any(|l| l["rel"] == "collection"));
    }

    #[tokio::test]
    async fn not_found_returns_404() {
        let (status, _) = get("/collections/cities/items/nonexistent").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn null_geometry_feature() {
        let (status, json) = get("/collections/cities/items/no-location").await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["geometry"].is_null());
    }
}

// ---------------------------------------------------------------------------
// Error response tests
// ---------------------------------------------------------------------------

mod errors {
    use super::*;

    #[tokio::test]
    async fn error_responses_have_code_and_description() {
        let (_, json) = get("/collections/nonexistent").await;
        assert!(json["code"].is_string());
        assert!(json["description"].is_string());
    }

    /// An `f` given twice on a metadata route is the JSON 400 every other
    /// bad parameter gets, naming it, not axum's plain text (#1121).
    /// `/collections` already rejected it through `CollectionRequest`. A
    /// single `f` still negotiates.
    #[tokio::test]
    async fn repeated_format_on_metadata_routes_is_the_json_400() {
        for path in ["/", "/conformance", "/collections", "/collections/cities"] {
            let uri = format!("{path}?f=json&f=html");
            let req = Request::builder().uri(&uri).body(Body::empty()).unwrap();
            let resp = build_router().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(resp.headers()["content-type"], "application/json", "{uri}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["code"], "BadRequest", "{uri}");
            let description = json["description"].as_str().unwrap();
            assert!(
                description.contains("duplicate field `f`")
                    || description.contains("Duplicate collection query parameter 'f'"),
                "{uri}: {description}"
            );
            for f in ["json", "html"] {
                let req = Request::builder()
                    .uri(format!("{path}?f={f}"))
                    .body(Body::empty())
                    .unwrap();
                let resp = build_router().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{path}?f={f}");
            }
        }
    }

    #[tokio::test]
    async fn bad_bbox_returns_400_with_error_body() {
        let (status, json) = get("/collections/cities/items?bbox=invalid").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["code"].is_string());
    }

    /// A single feature takes only `f` and `crs` (#681, #685): any other
    /// parameter would be ignored with a 200, so it is a 400.
    #[tokio::test]
    async fn item_rejects_everything_but_f_and_crs() {
        for query in ["f=json", "crs=EPSG%3A3067", "f=json&crs=EPSG%3A4326"] {
            let (status, _) = get(&format!("/collections/cities/items/helsinki?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}");
        }
        for query in [
            "bbox-crs=EPSG%3A3067",
            "crs=EPSG%3A32635",
            "crs=EPSG%3A3067&crs=EPSG%3A3067",
            "properties=name",
            "name=Helsinki",
            "f=json&f=html",
        ] {
            let (status, json) = get(&format!("/collections/cities/items/helsinki?{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert!(json["description"].as_str().is_some(), "{query}");
        }
    }

    #[tokio::test]
    async fn datetime_on_a_collection_without_time_is_400() {
        // A time-aware engine takes it (the mock ignores it, but that is
        // the engine's business); one without a time dimension must not
        // return its whole set as if filtered (#682).
        let (status, _) = get("/collections/cities/items?datetime=2026-01-01T00:00:00Z").await;
        assert_eq!(status, StatusCode::OK);
        let app = build_router_with(Arc::new(TimelessEngine(MockFeatureEngine::new())));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/collections/cities/items?datetime=2026-01-01T00:00:00Z")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = build_router_with(Arc::new(TimelessEngine(MockFeatureEngine::new())))
            .oneshot(
                Request::builder()
                    .uri("/collections/cities/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A blank `datetime`, as a form submits an empty field, is no filter
    /// (#1500): not a 400, even on a collection without time.
    #[tokio::test]
    async fn a_blank_datetime_is_absent() {
        let (_, all) = get("/collections/cities/items").await;
        for blank in ["", "%20"] {
            let (status, json) = get(&format!("/collections/cities/items?datetime={blank}")).await;
            assert_eq!(status, StatusCode::OK, "{blank:?}: {json}");
            assert_eq!(json["features"], all["features"], "{blank:?}");
            let resp = build_router_with(Arc::new(TimelessEngine(MockFeatureEngine::new())))
                .oneshot(
                    Request::builder()
                        .uri(format!("/collections/cities/items?datetime={blank}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{blank:?}");
        }
    }

    #[tokio::test]
    async fn invalid_datetime_returns_400() {
        let (status, json) = get("/collections/cities/items?datetime=not-a-date").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["code"].is_string());
        let (status, _) =
            get("/collections/cities/items?datetime=2026-01-02T00:00:00Z/2026-01-01T00:00:00Z")
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "reversed interval");
    }

    /// Status, request-log reason and JSON body of one request against `app`.
    async fn get_error_reason(app: axum::Router, uri: &str) -> (StatusCode, Option<String>, Value) {
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let reason = resp
            .extensions()
            .get::<ds_core::error::ErrorReason>()
            .map(|r| r.0.clone());
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, reason, serde_json::from_slice(&body).unwrap())
    }

    /// The server's request-logging middleware writes the `ErrorReason`
    /// response extension as the log line's `error` field (#119). Every
    /// Features error carries one, and it is the body's `code: description`.
    #[tokio::test]
    async fn error_responses_carry_the_request_log_reason() {
        let (status, reason, _) =
            get_error_reason(build_router(), "/collections/cities/items?bbox=invalid").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let reason = reason.expect("a 400 must attach an ErrorReason");
        assert!(reason.starts_with("BadRequest: Invalid bbox: "), "{reason}");

        for uri in [
            "/collections/nonexistent",
            "/collections/nonexistent/items",
            "/collections/cities/items/nope",
            "/collections/cities/items/helsinki?crs=EPSG%3A2393",
            "/collections/cities/items?sortby=bogus",
            "/collections/cities/items?f=xml",
            "/collections?unknown=1",
        ] {
            let (status, reason, body) = get_error_reason(build_router(), uri).await;
            assert!(status.is_client_error(), "{uri}: {status}");
            let expected = format!(
                "{}: {}",
                body["code"].as_str().unwrap(),
                body["description"].as_str().unwrap()
            );
            assert_eq!(reason.as_deref(), Some(expected.as_str()), "{uri}");
        }
    }

    /// An engine whose every read fails with internal detail in the message.
    struct FailingEngine;

    const INTERNAL_DETAIL: &str = "connection refused at 10.0.0.5:5432";

    impl FeatureEngine for FailingEngine {
        fn get_features(&self, _query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            Err(DataServerError::Engine(INTERNAL_DETAIL.into()))
        }
        fn get_feature(&self, _feature_id: &str) -> Result<Feature, DataServerError> {
            Err(DataServerError::Storage(INTERNAL_DETAIL.into()))
        }
        fn feature_count(&self) -> usize {
            0
        }
    }

    #[tokio::test]
    async fn internal_error_reason_is_redacted() {
        for uri in [
            "/collections/cities/items",
            "/collections/cities/items/helsinki",
        ] {
            let app = build_router_with(Arc::new(FailingEngine));
            let (status, reason, body) = get_error_reason(app, uri).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}");
            assert_eq!(
                reason.as_deref(),
                Some("ServerError: Internal server error"),
                "{uri}: 5xx must attach the generic reason, never the engine error"
            );
            assert!(!body.to_string().contains("10.0.0.5"), "{uri}: {body}");
        }
    }
}

// ---------------------------------------------------------------------------
// OGC API - Common - Part 4: Searchable Collections — handler wiring smoke
// ---------------------------------------------------------------------------

mod part4_searchable {
    use super::*;

    #[tokio::test]
    async fn conformance_does_not_claim_incomplete_searchable_collections() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(!classes.iter().any(|c| c
            .as_str()
            .unwrap()
            .contains("common-4/1.0/conf/searchable-collections")));
    }

    #[tokio::test]
    async fn collections_has_match_counts() {
        let (status, json) = get("/collections").await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["numberMatched"].is_number());
        assert!(json["numberReturned"].is_number());
    }

    #[tokio::test]
    async fn invalid_bbox_is_400() {
        let (status, _) = get("/collections?bbox=1,2,3").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

// ---------------------------------------------------------------------------
// Content negotiation — ?f=json|html (OGC API Common Part 2 conf/html, #296)
// ---------------------------------------------------------------------------
mod content_negotiation {
    use super::*;

    async fn get_raw(uri: &str, accept: Option<&str>) -> (StatusCode, String, String) {
        let mut builder = Request::builder().uri(uri);
        if let Some(a) = accept {
            builder = builder.header("accept", a);
        }
        let resp = build_router()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, ct, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn f_html_serves_html() {
        let (status, ct, body) = get_raw("/collections?f=html", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.starts_with("text/html"), "content-type was {ct}");
        assert!(body.contains("<!DOCTYPE html>"));
    }

    #[tokio::test]
    async fn collection_detail_serves_html() {
        let (status, ct, _) = get_raw("/collections/cities?f=html", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.starts_with("text/html"), "content-type was {ct}");
    }

    #[tokio::test]
    async fn unknown_f_is_400() {
        let (status, _, _) = get_raw("/collections?f=xml", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn accept_header_selects_html() {
        let (status, ct, _) = get_raw("/collections", Some("text/html")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(ct.starts_with("text/html"), "content-type was {ct}");
    }

    /// Negotiated responses carry `Vary: Accept` so shared caches don't serve
    /// the wrong representation.
    #[tokio::test]
    async fn negotiated_responses_set_vary_accept() {
        for uri in [
            "/collections",
            "/collections?f=html",
            "/collections/cities",
            "/conformance",
            "/",
        ] {
            let resp = build_router()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let vary = resp
                .headers()
                .get("vary")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert!(
                vary.to_ascii_lowercase().contains("accept"),
                "{uri}: missing Vary: Accept (got {vary:?})"
            );
        }
    }
}

/// Keywords + license surface in the Features collection JSON (symmetric path,
/// tested per-crate so a regression in this builder is caught — review on PR #324).
mod metadata_extras {
    use super::*;

    fn state_with(
        keywords: Vec<String>,
        license: Option<ds_core::config::LicenseConfig>,
    ) -> axum::Router {
        let mut engines = HashMap::new();
        let mut collections = HashMap::new();
        engines.insert(
            "cities".to_string(),
            Arc::new(MockFeatureEngine::new()) as Arc<dyn FeatureEngine>,
        );
        collections.insert(
            "cities".to_string(),
            CollectionConfig {
                id: "cities".to_string(),
                title: "Finnish Cities".to_string(),
                description: "City points for testing".to_string(),
                data_path: None,
                apis: vec!["features".to_string()],
                engine_type: "mock".to_string(),
                keywords,
                license,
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
        let state = Arc::new(ArcSwap::from_pointee(FeaturesState {
            engines,
            collections,
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            vector_tileset_ids: Default::default(),
            collection_pages: Default::default(),
            discovery: Default::default(),
        }));
        api_features::router(state)
    }

    async fn collection_json(
        keywords: Vec<String>,
        license: Option<ds_core::config::LicenseConfig>,
    ) -> Value {
        let app = state_with(keywords, license);
        let req = Request::builder()
            .uri("/collections/cities")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    async fn q_count(q: &str) -> u64 {
        let app = state_with(vec!["thunderstorm".into()], None);
        let req = Request::builder().uri(q).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        json["numberMatched"].as_u64().unwrap()
    }

    #[tokio::test]
    async fn keyword_is_matched_by_q_search() {
        // End-to-end guard for config.keywords -> tuple -> CollectionMatch
        // (Features drops the time slot, so keywords land at a different tuple
        // index than the other APIs — worth its own check).
        assert_eq!(q_count("/collections?q=thunderstorm").await, 1);
        assert_eq!(q_count("/collections?q=zzznotaword").await, 0);
    }

    #[tokio::test]
    async fn keywords_and_license_surface_in_json() {
        let lic = ds_core::config::LicenseConfig {
            title: "CC-BY-4.0".into(),
            url: None,
            media_type: None,
        };
        let json = collection_json(vec!["cities".into(), "Finland".into()], Some(lic)).await;
        assert_eq!(json["keywords"], serde_json::json!(["cities", "Finland"]));
        let link = json["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["rel"] == "license")
            .expect("a rel=license link");
        assert_eq!(link["href"], "https://spdx.org/licenses/CC-BY-4.0.html");
        assert_eq!(link["title"], "CC-BY-4.0");
    }

    #[tokio::test]
    async fn no_keywords_or_license_when_unset() {
        let json = collection_json(Vec::new(), None).await;
        assert!(json.get("keywords").is_none());
        assert!(json["links"]
            .as_array()
            .unwrap()
            .iter()
            .all(|l| l["rel"] != "license"));
    }
}

mod feature_html {
    use super::*;

    async fn request(uri: &str, accept: &str) -> (StatusCode, String, String) {
        let resp = build_router()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("accept", accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let ct = resp.headers()["content-type"].to_str().unwrap().to_owned();
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        (status, ct, body)
    }

    #[tokio::test]
    async fn feature_routes_negotiate_formats() {
        for path in [
            "/collections/cities/items",
            "/collections/cities/items/helsinki",
        ] {
            for (suffix, accept, html) in [
                ("", "*/*", false),
                ("", "application/geo+json", false),
                ("", "text/html", true),
                ("?f=html", "application/geo+json", true),
                ("?f=json", "text/html", false),
                ("?f=application/geo%2Bjson", "text/html", false),
                ("?f=%20Application%2FGeo%2BJSON%20", "text/html", false),
                ("?f=application%2Fjson", "text/html", false),
                ("?f=text%2Fhtml", "application/geo+json", true),
                ("", "text/html;q=0", false),
            ] {
                let (status, ct, body) = request(&format!("{path}{suffix}"), accept).await;
                assert_eq!(status, StatusCode::OK, "{path}{suffix}");
                if html {
                    assert!(ct.starts_with("text/html"));
                    assert!(body.contains("<!DOCTYPE html>"));
                    assert!(body.contains("<table class=\""));
                    assert!(body.contains("Helsinki"));
                    assert!(body.contains("maplibre-gl.js"));
                    let alternate = body
                        .split("id=\"json-link\" href=\"")
                        .nth(1)
                        .unwrap()
                        .split('"')
                        .next()
                        .unwrap();
                    assert!(alternate.contains("f=json"));
                    assert!(body.contains("rel=\"alternate\" type=\"application/geo+json\""));
                    if path.ends_with("/helsinki") {
                        assert!(body.contains("Geometry (Point)"));
                        assert!(body.contains("typed-properties"));
                    } else {
                        assert!(!body.contains("<details class=\"geometry-details\""));
                        assert!(body.contains("Map · current page"));
                    }
                } else {
                    assert_eq!(ct, "application/geo+json");
                    let doc: Value = serde_json::from_str(&body).unwrap();
                    assert!(doc["links"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|l| l["rel"] == "alternate" && l["type"] == "text/html"));
                }
            }
            assert_eq!(
                request(&format!("{path}?f=xml"), "text/html").await.0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                request(&format!("{path}?f=json&f=html"), "text/html")
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
        }
        assert_eq!(
            request("/collections/cities/items/missing?f=html", "text/html")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request("/collections/missing/items?f=html", "text/html")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn html_pagination_and_empty_results() {
        let (_, _, html) = request(
            "/collections/cities/items?f=html&limit=1&offset=1&bbox=20,50,30,70",
            "*/*",
        )
        .await;
        assert!(!html.contains("rel=\"next\""));
        assert!(html.contains("rel=\"prev\""));
        assert!(html.contains("offset=0&amp;limit=1&amp;bbox=20,50,30,70&amp;f=html"));
        let (_, _, empty) = request("/collections/cities/items?f=html&bbox=0,0,1,1", "*/*").await;
        assert!(empty.contains("No features match this query."));
        assert!(!empty.contains("maplibre-gl.js"));
        let (_, _, collection) = request("/collections/cities?f=html", "*/*").await;
        assert!(collection.contains("/features/collections/cities/items?f=html"));
    }

    async fn request_from(app: axum::Router, uri: &str) -> (StatusCode, String) {
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// The mock with what #1143 adds: a label, summary columns, a line on
    /// what an item is, and properties to filter and sort by.
    struct Described(MockFeatureEngine);

    impl FeatureEngine for Described {
        fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            self.0.get_features(query)
        }
        fn get_feature(&self, feature_id: &str) -> Result<Feature, DataServerError> {
            self.0.get_feature(feature_id)
        }
        fn filterables(&self) -> FilterableProperties {
            Arc::new(["name".to_owned(), "population".to_owned()].into())
        }
        fn sortables(&self) -> &[Sortable] {
            const POPULATION: Sortable =
                Sortable::new("population", "Population", SortableType::Integer);
            &[POPULATION]
        }
        fn label(&self, feature: &Feature) -> Option<String> {
            let name = feature.properties.get("name")?.as_str()?;
            Some(format!("City of {name}"))
        }
        fn summary_properties(&self) -> &[&'static str] {
            &["population"]
        }
        fn items_description(&self) -> Option<&'static str> {
            Some("One point per city.")
        }
    }

    /// #1143: the datetime control is there whenever `/items` takes
    /// `datetime`, whether or not the collection advertises a span.
    #[tokio::test]
    async fn datetime_control_follows_the_time_dimension() {
        let uri = "/collections/cities/items?f=html";
        let (_, timed) = request_from(build_router(), uri).await;
        // The script on the page names the attribute too.
        let picker = "<input type=\"datetime-local\" step=\"1\" data-datetime-start";
        assert!(timed.contains(picker));
        let timeless = build_router_with(Arc::new(TimelessEngine(MockFeatureEngine::new())));
        let (_, timeless) = request_from(timeless, uri).await;
        assert!(!timeless.contains(picker));
    }

    /// #1143: past the end, `prev` is the last page with features, in JSON
    /// and HTML alike, and the map says the page is empty.
    #[tokio::test]
    async fn prev_past_the_end_points_at_the_last_page() {
        let (_, doc) = get("/collections/cities/items?limit=2&offset=10").await;
        let prev = doc["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["rel"] == "prev")
            .unwrap();
        assert_eq!(
            prev["href"],
            "/features/collections/cities/items?offset=2&limit=2&f=json"
        );
        let (_, _, html) =
            request("/collections/cities/items?limit=2&offset=10&f=html", "*/*").await;
        assert!(html.contains(
            "href=\"/features/collections/cities/items?offset=2&amp;limit=2&amp;f=html\""
        ));
        assert!(html.contains("No features on this page."));
    }

    /// #1143: the engine's label is the feature's `title`; its summary
    /// properties are the first columns; the collection overview says what
    /// an item is and lists what it filters and sorts by, each opening the
    /// builder at that property.
    #[tokio::test]
    async fn engine_labels_columns_and_overview() {
        let app = || build_router_with(Arc::new(Described(MockFeatureEngine::new())));
        let (_, json) = request_from(app(), "/collections/cities/items/helsinki").await;
        let doc: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(doc["properties"]["title"], "City of Helsinki");
        let (_, html) = request_from(app(), "/collections/cities/items?f=html").await;
        assert!(html.contains("<th scope=\"col\" data-property-cell>population</th></tr>"));
        let (_, overview) = request_from(app(), "/collections/cities?f=html").await;
        assert!(overview.contains("<p class=\"items-note\">One point per city.</p>"));
        let items = "/features/collections/cities/items?f=html";
        assert!(overview.contains(&format!("<span class=\"row-label\">Filter by</span><span class=\"chip-row\"><a class=\"chip\" href=\"{items}#filter=name\">name</a><a class=\"chip\" href=\"{items}#filter=population\">population</a></span>")), "{overview}");
        assert!(overview.contains(&format!(
            "<span class=\"row-label\">Sort by</span><span class=\"chip-row\"><a class=\"chip\" href=\"{items}#sort=population\">population</a></span>"
        )));
        // A collection with neither has no rows.
        let (_, plain) = request_from(build_router(), "/collections/cities?f=html").await;
        assert!(!plain.contains("row-label\">Filter by"));
        assert!(!plain.contains("class=\"items-note\""));
    }

    #[tokio::test]
    async fn html_conformance_and_openapi_are_advertised() {
        let (_, doc) = get("/conformance").await;
        assert!(doc["conformsTo"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/html"));
        let (_, api) = get("/api").await;
        for path in [
            "/features/collections/cities/items",
            "/features/collections/cities/items/{featureId}",
        ] {
            let operation = &api["paths"][path]["get"];
            assert!(operation["responses"]["200"]["content"]["text/html"].is_object());
            assert!(operation["responses"]["200"]["content"]["application/geo+json"].is_object());
            assert!(operation["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "f"));
        }
    }
}

#[tokio::test]
async fn swagger_docs_and_local_assets_obey_security_policy() {
    // Nest under a prefix to catch asset URLs that only work at the root.
    let app = axum::Router::new().nest("/prefix/service", build_router());
    let docs = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/prefix/service/api/docs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(docs.status(), StatusCode::OK);
    assert_eq!(
        docs.headers()["content-security-policy"],
        ds_core::openapi::SWAGGER_UI_CSP
    );
    assert_eq!(docs.headers()["x-content-type-options"], "nosniff");
    let bytes = axum::body::to_bytes(docs.into_body(), 100_000)
        .await
        .unwrap();
    let html = std::str::from_utf8(&bytes).unwrap();
    assert!(!html.contains("unpkg.com"));
    assert!(!html.contains("<script>"));
    for name in [
        "swagger-ui-5.33.0.js",
        "swagger-ui-5.33.0.css",
        "init.js",
        "layout.css",
    ] {
        assert!(html.contains(&format!("docs/{name}")));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/prefix/service/api/docs/{name}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let (mime, embedded) = ds_core::openapi::swagger_ui_asset(name).unwrap();
        assert_eq!(response.headers()["content-type"], mime);
        let bytes = axum::body::to_bytes(response.into_body(), 2_000_000)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), embedded);
    }
    let missing = app
        .oneshot(
            Request::builder()
                .uri("/prefix/service/api/docs/not-vendored.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}
