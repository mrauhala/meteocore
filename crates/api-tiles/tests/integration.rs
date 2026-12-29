use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use api_tiles::TilesState;
use ds_core::config::CollectionConfig;
use ds_core::error::DataServerError;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile};
use ds_mvt::VectorTileCache;
use ds_render::{BuiltinColormap, LutColorMap, RenderedCache, StyleInfo};

#[path = "../../api-common/tests/support/engine_errors.rs"]
mod engine_errors;

// ---------------------------------------------------------------------------
// Mock engine
// ---------------------------------------------------------------------------

struct MockMapEngine;

impl MockMapEngine {
    fn new() -> Self {
        Self
    }

    fn make_info() -> RasterInfo {
        RasterInfo {
            // CRS:84 (lon-first) is what real WGS84 engines emit.
            native_crs: "CRS:84".to_string(),
            spatial_extent: Some([10.0, 55.0, 30.0, 70.0]),
            times: vec![
                chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
                chrono::DateTime::parse_from_rfc3339("2024-01-01T01:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ],
            parameter: "reflectivity".to_string(),
            unit: "dBZ".to_string(),
            parameters: vec![],
            vertical: None,
            // bbox [10,55,30,70] over 2000x1500 cells => 0.01° per cell.
            grid_size: Some([2000, 1500]),
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

impl MapEngine for MockMapEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let pixel_count = (width * height) as usize;
        let values: Vec<Option<f64>> = (0..pixel_count)
            .map(|i| Some(i as f64 / pixel_count as f64))
            .collect();
        Ok(RasterTile {
            width,
            height,
            values: values.into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        Self::make_info()
    }
}

/// A `MapEngine` whose `get_raster_tile` always returns `InvalidParameter`
/// — mirrors a multi-parameter PVOL collection tiled without a
/// `<site>:<quantity>` selection. Used to verify the handler returns 400,
/// not 500.
struct InvalidParamEngine;

impl MapEngine for InvalidParamEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        _width: u32,
        _height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        Err(DataServerError::InvalidParameter(
            "collection requires a `<site>:<quantity>` parameter (e.g. `fivih:DBZH`)".into(),
        ))
    }

    fn raster_info(&self) -> RasterInfo {
        MockMapEngine::make_info()
    }
}

/// A `MapEngine` whose data source kept refusing every read through all of
/// its store's retries (#1355): `get_raster_tile` is `Unavailable`, its
/// detail naming the upstream and its status.
struct ThrottledEngine;

/// What [`ThrottledEngine`] fails with, which no client may see.
const UPSTREAM: &str = "Failed to fetch GRIB message 10u/sfc: Error performing GET \
    https://bucket.example/10u.grib2 - Server returned non-2xx status code: \
    503 Service Unavailable: SlowDown";

impl MapEngine for ThrottledEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        _width: u32,
        _height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        Err(DataServerError::Unavailable(UPSTREAM.into()))
    }

    fn raster_info(&self) -> RasterInfo {
        MockMapEngine::make_info()
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn build_router() -> axum::Router {
    api_tiles::router(build_state())
}

fn build_state() -> api_tiles::AppState {
    build_state_with_wms(None)
}

/// [`build_state`] with the collection's `[wms]` config, for the
/// per-collection settings the handler reads (e.g. `webp_quality`).
fn build_state_with_wms(wms: Option<ds_core::config::WmsConfig>) -> api_tiles::AppState {
    let engine: Arc<dyn MapEngine> = Arc::new(MockMapEngine::new());
    let mut engines = HashMap::new();
    let mut collections = HashMap::new();
    let mut styles_map = HashMap::new();

    engines.insert("radar".to_string(), engine);
    collections.insert(
        "radar".to_string(),
        CollectionConfig {
            id: "radar".to_string(),
            title: "Test Radar".to_string(),
            description: "Test radar data".to_string(),
            data_path: None,
            apis: vec!["tiles".to_string()],
            engine_type: "geotiff".to_string(),
            keywords: Vec::new(),
            license: None,
            attribution: None,
            geotiff: None,
            querydata: None,
            wms,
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

    let cmap = Arc::new(LutColorMap::from_builtin(
        BuiltinColormap::Viridis,
        0.0,
        1.0,
    ));
    let mut layer_styles = HashMap::new();
    layer_styles.insert(
        "default".to_string(),
        StyleInfo {
            name: "default".to_string(),
            title: "Default".to_string(),
            palette: ds_render::builtin_palette_arc("viridis").unwrap(),
            colormap: cmap.clone(),
            min: 0.0,
            max: 1.0,
            parameter: None,
            contour: None,
        },
    );
    layer_styles.insert(
        "grayscale".to_string(),
        StyleInfo {
            name: "grayscale".to_string(),
            title: "Grayscale".to_string(),
            palette: ds_render::builtin_palette_arc("grayscale").unwrap(),
            colormap: Arc::new(LutColorMap::from_builtin(
                BuiltinColormap::Grayscale,
                0.0,
                1.0,
            )),
            min: 0.0,
            max: 1.0,
            parameter: None,
            contour: None,
        },
    );
    styles_map.insert("radar".to_string(), layer_styles);

    Arc::new(ArcSwap::from_pointee(TilesState {
        map_engines: engines,
        collections,
        styles: styles_map,
        feature_engines: HashMap::new(),
        feature_collections: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        rendered_cache: Arc::new(RenderedCache::new(16)),
        vector_tile_cache: Arc::new(VectorTileCache::new(16)),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    }))
}

/// A Tiles router backed by a caller-supplied engine, for exercising
/// engine error paths.
fn build_router_with_engine(engine: Arc<dyn MapEngine>) -> axum::Router {
    api_tiles::router(build_state_with_engine(engine))
}

/// The state behind [`build_router_with_engine`], for mounting the same
/// collection on the shared root ([`shared_router`]).
fn build_state_with_engine(engine: Arc<dyn MapEngine>) -> api_tiles::AppState {
    let mut engines = HashMap::new();
    let mut collections = HashMap::new();
    let mut styles_map = HashMap::new();
    engines.insert("radar".to_string(), engine);
    collections.insert(
        "radar".to_string(),
        CollectionConfig {
            id: "radar".to_string(),
            title: "Test Radar".to_string(),
            description: "Test radar data".to_string(),
            data_path: None,
            apis: vec!["tiles".to_string()],
            engine_type: "odim-volume".to_string(),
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
    let cmap = Arc::new(LutColorMap::from_builtin(
        BuiltinColormap::Viridis,
        0.0,
        1.0,
    ));
    let mut layer_styles = HashMap::new();
    layer_styles.insert(
        "default".to_string(),
        StyleInfo {
            name: "default".to_string(),
            title: "Default".to_string(),
            palette: ds_render::builtin_palette_arc("viridis").unwrap(),
            colormap: cmap,
            min: 0.0,
            max: 1.0,
            parameter: None,
            contour: None,
        },
    );
    styles_map.insert("radar".to_string(), layer_styles);
    Arc::new(ArcSwap::from_pointee(TilesState {
        map_engines: engines,
        collections,
        styles: styles_map,
        feature_engines: HashMap::new(),
        feature_collections: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        rendered_cache: Arc::new(RenderedCache::new(16)),
        vector_tile_cache: Arc::new(VectorTileCache::new(16)),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    }))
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

async fn get_raw(uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let app = build_router();
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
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
        assert!(links.iter().any(|l| l["rel"] == "service-doc"));
        assert!(links.iter().any(|l| l["rel"] == "conformance"));
        assert!(links.iter().any(|l| l["rel"] == "data"));
        assert!(links
            .iter()
            .any(|l| l["rel"] == api_common::rel::TILING_SCHEMES));
        assert!(!links.iter().any(|l| l["rel"] == "tiling-schemes"));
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
    async fn declares_tileset() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("conf/tileset")));
    }

    #[tokio::test]
    async fn declares_tilesets_list() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("conf/tilesets-list")));
    }

    #[tokio::test]
    async fn declares_geodata_tilesets() {
        // Collections link their `…/tiles` list with a registered
        // `tilesets-*` relation (Req 13) and the list resolves (Req 14).
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c == "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/geodata-tilesets"));
    }

    /// Map tiles take `datetime` instants and intervals and
    /// `subset=datetime(…)` (#946; `map_tile_parameters` pins the behaviour).
    #[tokio::test]
    async fn declares_datetime() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c == "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/datetime"));
    }

    /// Map Tilesets is a Maps class, declared at the shared root where map
    /// tiles sit under the map resource; the per-API Tiles service serves no
    /// map resource.
    #[tokio::test]
    async fn omits_the_maps_tilesets_class() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(!classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("ogcapi-maps-1")));
    }

    #[tokio::test]
    async fn declares_mvt() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(
            classes
                .iter()
                .any(|c| c.as_str().unwrap().ends_with("conf/mvt")),
            "conformance must include the OGC API Tiles MVT class once ?f=mvt is wired"
        );
    }

    #[tokio::test]
    async fn declares_tilematrixset() {
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("conf/tilematrixset")));
    }

    #[tokio::test]
    async fn declares_ogcapi_common_part1_and_part2() {
        // OGC API - Common Part 1 (Core) + Part 2 (Collections, JSON) — the
        // landing page / conformance / collections resources satisfy them, so
        // they are advertised for discovery (#291).
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        let has = |needle: &str| classes.iter().any(|c| c.as_str().unwrap().contains(needle));
        assert!(has("ogcapi-common-1/1.0/conf/core"), "Common Part 1 Core");
        assert!(
            has("ogcapi-common-2/1.0/conf/collections"),
            "Common Part 2 Collections"
        );
        assert!(has("ogcapi-common-2/1.0/conf/json"), "Common Part 2 JSON");
    }

    #[tokio::test]
    async fn declares_common_html_class() {
        // HTML representation of the metadata endpoints is now served via
        // `?f=html` / Accept, so the Common Part 2 HTML class is declared (#296).
        let (_, json) = get("/conformance").await;
        let classes = json["conformsTo"].as_array().unwrap();
        assert!(classes
            .iter()
            .any(|c| c.as_str().unwrap().contains("common-2/1.0/conf/html")));
    }
}

// ---------------------------------------------------------------------------
// TileMatrixSets tests
// ---------------------------------------------------------------------------

mod tile_matrix_sets {
    use super::*;

    #[tokio::test]
    async fn list_returns_200() {
        let (status, _) = get("/tileMatrixSets").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn list_has_tile_matrix_sets_array() {
        let (_, json) = get("/tileMatrixSets").await;
        assert!(json["tileMatrixSets"].is_array());
    }

    #[tokio::test]
    async fn list_contains_web_mercator_quad() {
        let (_, json) = get("/tileMatrixSets").await;
        let sets = json["tileMatrixSets"].as_array().unwrap();
        assert!(sets.iter().any(|s| s["id"] == "WebMercatorQuad"));
    }

    #[tokio::test]
    async fn list_contains_world_crs84_quad() {
        let (_, json) = get("/tileMatrixSets").await;
        let sets = json["tileMatrixSets"].as_array().unwrap();
        assert!(sets.iter().any(|s| s["id"] == "WorldCRS84Quad"));
    }

    #[tokio::test]
    async fn detail_returns_200() {
        let (status, _) = get("/tileMatrixSets/WebMercatorQuad").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn detail_has_tile_matrices() {
        let (_, json) = get("/tileMatrixSets/WebMercatorQuad").await;
        assert!(json["tileMatrices"].is_array());
        assert!(!json["tileMatrices"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_tms_returns_404() {
        let (status, _) = get("/tileMatrixSets/UnknownTMS").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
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
    async fn collection_has_tile_matrix_set_links() {
        let (_, json) = get("/collections").await;
        let c = &json["collections"][0];
        assert!(c["tileMatrixSetLinks"].is_array());
        assert!(!c["tileMatrixSetLinks"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn collection_omits_nonstandard_apis_field() {
        let (_, json) = get("/collections/radar").await;
        assert!(
            json.get("apis").is_none(),
            "apis must not be present in the standard collection JSON"
        );
    }

    #[tokio::test]
    async fn spatial_extent_has_grid_resolution() {
        let (_, json) = get("/collections/radar").await;
        let grid = json["extent"]["spatial"]["grid"]
            .as_array()
            .expect("spatial.grid must be present for raster collections");
        assert_eq!(grid.len(), 2);
        assert_eq!(grid[0]["cellsCount"], 2000);
        assert_eq!(grid[1]["cellsCount"], 1500);
    }

    #[tokio::test]
    async fn raster_collection_advertises_storage_crs() {
        let (_, json) = get("/collections/radar").await;
        // WGS84 data is lon-first -> CRS84 URI, not the lat-first EPSG:4326 one.
        assert_eq!(
            json["storageCrs"],
            "http://www.opengis.net/def/crs/OGC/1.3/CRS84"
        );
    }

    #[tokio::test]
    async fn temporal_extent_has_regular_grid_resolution() {
        let (_, json) = get("/collections/radar").await;
        let grid = &json["extent"]["temporal"]["grid"];
        assert_eq!(grid["cellsCount"], 2);
        assert_eq!(grid["resolution"], "PT1H");
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) = get("/collections/nonexistent").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

// ---------------------------------------------------------------------------
// Tilesets tests
// ---------------------------------------------------------------------------

mod tilesets {
    use super::*;

    #[tokio::test]
    async fn collection_tilesets_returns_200() {
        let (status, _) = get("/collections/radar/tiles").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn collection_tilesets_has_tilesets_array() {
        let (_, json) = get("/collections/radar/tiles").await;
        assert!(json["tilesets"].is_array());
        assert!(!json["tilesets"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) = get("/collections/nonexistent/tiles").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

// ---------------------------------------------------------------------------
// Get tile tests
// ---------------------------------------------------------------------------

mod get_tile {
    use super::*;

    #[tokio::test]
    async fn valid_tile_returns_200_png() {
        let (status, headers, body) =
            get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::OK);
        let ct = headers.get("content-type").unwrap().to_str().unwrap();
        assert_eq!(ct, "image/png");
        assert!(!body.is_empty());
        // Check PNG magic bytes
        assert!(body.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[tokio::test]
    async fn has_cache_headers() {
        let (_, headers, _) = get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0").await;
        assert!(headers.contains_key("etag"));
        assert!(headers.contains_key("cache-control"));
    }

    /// `elevation` against a collection with no vertical dimension
    /// (`MockMapEngine.raster_info().vertical` is `None`) is a 400.
    #[tokio::test]
    async fn elevation_against_non_vertical_collection_returns_400() {
        let (status, _, _) =
            get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0?elevation=0.5").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// An engine `InvalidParameter` from `get_raster_tile` (e.g. a
    /// multi-parameter PVOL collection tiled without a `<site>:<quantity>`
    /// selection) is a 400 **with the engine's message in the body**, not
    /// a 500 — parity with the maps regression test.
    #[tokio::test]
    async fn render_invalid_parameter_is_400_with_message() {
        let app = build_router_with_engine(Arc::new(InvalidParamEngine));
        let req = Request::builder()
            .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "BadRequest");
        assert!(
            json["description"]
                .as_str()
                .unwrap_or_default()
                .contains("parameter"),
            "the helpful engine message must reach the client, got {json}"
        );
    }

    /// A data source that keeps refusing the tile's reads (#1355) is a 503
    /// `SourceUnavailable` with `Retry-After: 10`, never a 500, and its body
    /// names no upstream.
    #[tokio::test]
    async fn render_from_an_unavailable_source_is_503_naming_no_upstream() {
        let app = build_router_with_engine(Arc::new(ThrottledEngine));
        let req = Request::builder()
            .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()["retry-after"], "10");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "code": "SourceUnavailable",
                "description": "Data source temporarily unavailable, try again later",
            })
        );
    }

    /// A `MapEngine` whose every render fails with
    /// `engine_errors::every_error()` at this index.
    struct Failing(usize);

    impl MapEngine for Failing {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            _width: u32,
            _height: u32,
            _time: Option<chrono::DateTime<chrono::Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            Err(engine_errors::every_error().swap_remove(self.0))
        }

        fn raster_info(&self) -> RasterInfo {
            MockMapEngine::make_info()
        }
    }

    /// Every engine error answers its class's status (#17): an absent
    /// feature is the 404 every API answers, no longer a 500. A 4xx carries
    /// the engine's message, a 5xx never.
    #[tokio::test]
    async fn every_engine_error_answers_its_class_status() {
        for (i, error) in engine_errors::every_error().iter().enumerate() {
            let app = build_router_with_engine(Arc::new(Failing(i)));
            let req = Request::builder()
                .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
                .body(Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            assert_eq!(status.as_u16(), error.class().status_code(), "{error:?}");
            assert_eq!(
                resp.headers()
                    .get("retry-after")
                    .map(|v| v.to_str().unwrap()),
                engine_errors::retry_after(error),
                "{error:?}"
            );
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&body);
            assert_eq!(
                body.contains(engine_errors::SECRET),
                status.is_client_error(),
                "{error:?}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn explicit_datetime_gets_immutable_cache() {
        let (_, headers, _) =
            get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0?datetime=2024-01-01T00:00:00Z")
                .await;
        let cc = headers.get("cache-control").unwrap().to_str().unwrap();
        assert!(cc.contains("immutable"));
    }

    #[tokio::test]
    async fn no_datetime_gets_short_cache() {
        let (_, headers, _) = get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0").await;
        let cc = headers.get("cache-control").unwrap().to_str().unwrap();
        assert!(cc.contains("must-revalidate"));
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) = get("/collections/nonexistent/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_tms_returns_400() {
        let (status, _) = get("/collections/radar/tiles/UnknownTMS/0/0/0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn out_of_range_tile_coords_returns_404() {
        // WebMercatorQuad z=0 has 1x1 tile, so row=1 is out of range
        let (status, _) = get("/collections/radar/tiles/WebMercatorQuad/0/1/0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn out_of_range_col_returns_404() {
        // WebMercatorQuad z=0 has 1x1 tile, so col=1 is out of range
        let (status, _) = get("/collections/radar/tiles/WebMercatorQuad/0/0/1").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_style_returns_404() {
        let (status, _) =
            get("/collections/radar/styles/nonexistent/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn world_crs84_quad_tile_returns_200() {
        let (status, _, body) = get_raw("/collections/radar/tiles/WorldCRS84Quad/0/0/0").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[tokio::test]
    async fn parameter_name_query_is_accepted_for_single_param_engine() {
        // `MockMapEngine.raster_info().parameters` is empty (single-band
        // engine convention). The handler must accept any `parameter-name=`
        // and forward it to the engine, which is free to ignore it.
        let (status, _, body) =
            get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0?parameter-name=anything").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    /// Regression for #145: the response `ETag` must be FNV-1a over the
    /// rendered bytes — not over the cache key — so a server-side fix that
    /// produces different pixels under the same `(z, x, y, style, time)`
    /// produces a fresh ETag and browsers holding the stale entry refetch
    /// instead of receiving an infinite 304. Direct check: build the same
    /// `CachedRendered` the handler does and verify the header matches.
    #[tokio::test]
    async fn etag_is_content_derived_over_response_body() {
        let (status, headers, body) =
            get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::OK);
        let actual_etag = headers.get("etag").unwrap().to_str().unwrap();
        let expected_etag = ds_render::CachedRendered::new(bytes::Bytes::from(body))
            .etag()
            .to_string();
        assert_eq!(
            actual_etag, expected_etag,
            "ETag header must be FNV-1a over the response body (content-derived), \
             not derived from the CacheKey — see #145"
        );
    }

    /// Pin the cache-HIT→304 branch specifically. The handler returns 304
    /// from two places: the cache-HIT branch (this test, asserted via
    /// `x-cache: HIT`) and the post-render MISS branch. A fresh router
    /// would still 304 — just via the MISS path — so the `x-cache`
    /// assertion is what makes "we exercised the HIT branch" testable.
    #[tokio::test]
    async fn if_none_match_after_cache_warm_returns_304_via_cache_hit() {
        let app = build_router();
        let resp_a = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let etag = resp_a
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let req = Request::builder()
            .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
            .header("If-None-Match", &etag)
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp.headers().get("etag").unwrap().to_str().unwrap(),
            etag,
            "304 response must echo the same content-derived ETag"
        );
        assert_eq!(
            resp.headers().get("x-cache").map(|v| v.to_str().unwrap()),
            Some("HIT"),
            "304 must come from the cache-HIT branch, not post-render MISS"
        );
    }

    /// Each map tile carries the render timing the server records per
    /// collection and outcome (#466): the first render is cold, the repeat a
    /// hit.
    #[tokio::test]
    async fn tile_reports_render_outcome_per_collection() {
        use ds_executor::{RenderOutcome, RenderTiming};
        let app = build_router();
        for expected in [RenderOutcome::Cold, RenderOutcome::Hit] {
            let req = Request::builder()
                .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let timing = resp.extensions().get::<RenderTiming>().unwrap();
            assert_eq!(
                (timing.collection.as_str(), timing.outcome),
                ("radar", expected)
            );
        }
    }

    /// A cold map tile reports its admission, engine read and encode phases
    /// (#147); the cached repeat ran none of them.
    #[tokio::test]
    async fn tile_reports_render_phases() {
        use ds_executor::RenderTiming;
        let app = build_router();
        let mut recorded = Vec::new();
        for _ in 0..2 {
            let req = Request::builder()
                .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let timing = resp.extensions().get::<RenderTiming>().unwrap();
            let phases: Vec<_> = timing.phases.iter().map(|(p, _)| p.as_str()).collect();
            recorded.push(phases);
        }
        assert_eq!(
            recorded[0],
            ["queue", "engine", "colorize", "palette", "encode"]
        );
        assert!(recorded[1].is_empty(), "a hit runs no phase");
    }

    /// Pin the post-render MISS → 304 branch. Use a fresh router (no
    /// cache-warm) so the first `If-None-Match`-bearing request must
    /// go through the full render path; assert the 304 carries
    /// `x-cache: MISS` rather than the cache-HIT branch's `HIT`. Tests
    /// the path the other test deliberately bypasses.
    #[tokio::test]
    async fn if_none_match_against_fresh_router_returns_304_via_miss_branch() {
        // Step 1: render once on a separate fresh router to learn the ETag.
        let etag = {
            let warm = build_router();
            let resp = warm
                .oneshot(
                    Request::builder()
                        .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            resp.headers()
                .get("etag")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };

        // Step 2: brand-new router with an empty cache. The handler must
        // render, compute the same content-derived ETag, see the match,
        // and 304 via the post-render branch.
        let app = build_router();
        let req = Request::builder()
            .uri("/collections/radar/tiles/WebMercatorQuad/0/0/0")
            .header("If-None-Match", &etag)
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag);
        assert_eq!(
            resp.headers().get("x-cache").map(|v| v.to_str().unwrap()),
            Some("MISS"),
            "304 must come from the post-render MISS branch, not the cache-HIT branch"
        );
    }

    /// Cross-parameter staleness protection: different `parameter-name`
    /// values must produce different rendered bytes (because the
    /// `MultiParamMockEngine` varies its output by parameter), which under
    /// content-derived ETags (#145) means different ETags. Combined with
    /// `parameter` being part of the cache key, a client switching
    /// parameters can't get a 304 against the previous parameter's entry.
    #[tokio::test]
    async fn parameter_name_changes_content_etag_on_multi_param_engine() {
        let app = build_multi_param_router();
        let resp_2t = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/collections/wx/tiles/WebMercatorQuad/0/0/0?parameter-name=2t")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let resp_10u = app
            .oneshot(
                Request::builder()
                    .uri("/collections/wx/tiles/WebMercatorQuad/0/0/0?parameter-name=10u")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let etag_2t = resp_2t.headers().get("etag").unwrap().to_str().unwrap();
        let etag_10u = resp_10u.headers().get("etag").unwrap().to_str().unwrap();
        assert_ne!(
            etag_2t, etag_10u,
            "parameter-name varies the rendered pixels, so the content-derived \
             ETag must differ — otherwise a client switching from 2t to 10u \
             would get a stale 304"
        );
    }

    #[tokio::test]
    async fn unknown_parameter_name_returns_400_for_multi_param_engine() {
        // When the engine advertises a non-empty `parameters` list, the
        // handler must validate against it and reject unknown names with a
        // helpful error rather than rendering the default with a confusing
        // colormap.
        let app = build_multi_param_router();
        let req = Request::builder()
            .uri("/collections/wx/tiles/WebMercatorQuad/0/0/0?parameter-name=nope")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = std::str::from_utf8(&body).unwrap();
        // Sorted alphabetically — "10u" < "2t" by lexicographic comparison.
        assert!(
            text.contains("Available: 10u, 2t"),
            "error body should list available parameters in sorted order; got: {text}"
        );
    }

    #[tokio::test]
    async fn known_parameter_name_is_accepted_by_multi_param_engine() {
        let app = build_multi_param_router();
        let req = Request::builder()
            .uri("/collections/wx/tiles/WebMercatorQuad/0/0/0?parameter-name=2t")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// #1091 (and #162 before it): an all-nodata map tile is encoded in the
    /// requested `f` at its `quality`, with that Content-Type — never a PNG
    /// under a JPEG or WebP request — at the default size and at a size the
    /// Scaling parameters set. JPEG, which has no alpha, is white.
    #[tokio::test]
    async fn empty_tile_is_encoded_in_the_requested_format() {
        use ds_render::{encode_jpeg, encode_png, encode_webp};
        let app = build_empty_router();
        let tile = [0u8, 0, 0, 0].repeat(256 * 256);
        let scaled = [0u8, 0, 0, 0].repeat(300 * 200);
        let size = "&width=300&height=200";
        for (format, extra, expected) in [
            ("image/jpeg", "", encode_jpeg(&tile, 256, 256, 85)),
            (
                "image/jpeg",
                "&quality=40",
                encode_jpeg(&tile, 256, 256, 40),
            ),
            ("image/webp", "", encode_webp(&tile, 256, 256, 100)),
            (
                "image/webp",
                "&quality=60",
                encode_webp(&tile, 256, 256, 60),
            ),
            ("image/png", "", encode_png(&tile, 256, 256)),
            ("image/jpeg", size, encode_jpeg(&scaled, 300, 200, 85)),
            ("image/webp", size, encode_webp(&scaled, 300, 200, 100)),
            ("image/png", size, encode_png(&scaled, 300, 200)),
        ] {
            let uri = format!("/collections/empty/tiles/WebMercatorQuad/0/0/0?f={format}{extra}");
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let headers = resp.headers().clone();
            assert_eq!(headers.get("content-type").unwrap(), format, "{uri}");
            assert_eq!(headers.get("x-cache").unwrap(), "EMPTY", "{uri}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            match format {
                "image/jpeg" => assert!(body.starts_with(&[0xFF, 0xD8, 0xFF]), "{uri}"),
                "image/webp" => {
                    assert_eq!(&body[..4], b"RIFF", "{uri}");
                    assert_eq!(&body[8..12], b"WEBP", "{uri}");
                }
                _ => assert!(body.starts_with(&[0x89, b'P', b'N', b'G']), "{uri}"),
            }
            assert_eq!(body, expected.unwrap(), "{uri}");
        }
    }

    /// Revalidating a cached empty-tile response must round-trip the
    /// `EMPTY` label, not be silently re-tagged as `MISS`. Empty tiles
    /// share the global `EMPTY_TILE_CACHED` (never inserted into
    /// `rendered_cache`), so an `If-None-Match` request always falls
    /// through to the post-render branch — which is exactly the branch
    /// the round-7 fix targets. A viewer panning over out-of-coverage
    /// areas would otherwise see `304 x-cache: MISS` for every empty
    /// tile, hiding them from dashboards filtered on `EMPTY`.
    #[tokio::test]
    async fn if_none_match_on_empty_tile_returns_304_with_x_cache_empty() {
        // Step 1: render the empty tile to capture its (deterministic) ETag.
        let app = build_empty_router();
        let etag = {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/collections/empty/tiles/WebMercatorQuad/0/0/0")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.headers().get("x-cache").unwrap(), "EMPTY");
            resp.headers()
                .get("etag")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };

        // Step 2: revalidate. The handler must reach the post-render
        // branch (empty tiles bypass `rendered_cache`), match the ETag,
        // and 304 with `x-cache: EMPTY` — forwarding the same label
        // the 200 response would carry, not the legacy hard-coded MISS.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/collections/empty/tiles/WebMercatorQuad/0/0/0")
                    .header("If-None-Match", &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag);
        assert_eq!(
            resp.headers().get("x-cache").map(|v| v.to_str().unwrap()),
            Some("EMPTY"),
            "post-render 304 must forward the `x_cache` label from the \
             match arm, not hard-code `MISS` — otherwise revalidating an \
             empty tile silently changes its dashboard category"
        );
    }
}

/// Mock engine that returns an all-`None` (all-nodata) `RasterTile` —
/// drives the empty-tile fast path that skips colorization. The
/// regression test for #162 / #1091 lives in `mod get_tile` above.
struct EmptyMockMapEngine;

impl MapEngine for EmptyMockMapEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let pixel_count = (width * height) as usize;
        Ok(RasterTile {
            width,
            height,
            values: vec![None; pixel_count].into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        MockMapEngine::make_info()
    }
}

fn build_empty_router() -> axum::Router {
    let engine: Arc<dyn MapEngine> = Arc::new(EmptyMockMapEngine);
    let mut engines = HashMap::new();
    let mut collections = HashMap::new();
    let mut styles_map = HashMap::new();

    engines.insert("empty".to_string(), engine);
    collections.insert(
        "empty".to_string(),
        CollectionConfig {
            id: "empty".to_string(),
            title: "Empty".to_string(),
            description: "All-nodata fixture for #162".to_string(),
            data_path: None,
            apis: vec!["tiles".to_string()],
            engine_type: "geotiff".to_string(),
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

    let cmap = Arc::new(LutColorMap::from_builtin(
        BuiltinColormap::Viridis,
        0.0,
        1.0,
    ));
    let mut layer_styles = HashMap::new();
    layer_styles.insert(
        "default".to_string(),
        StyleInfo {
            name: "default".to_string(),
            title: "Default".to_string(),
            palette: ds_render::builtin_palette_arc("viridis").unwrap(),
            colormap: cmap,
            min: 0.0,
            max: 1.0,
            parameter: None,
            contour: None,
        },
    );
    styles_map.insert("empty".to_string(), layer_styles);

    let state = Arc::new(ArcSwap::from_pointee(TilesState {
        map_engines: engines,
        collections,
        styles: styles_map,
        feature_engines: HashMap::new(),
        feature_collections: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        rendered_cache: Arc::new(RenderedCache::new(16)),
        vector_tile_cache: Arc::new(VectorTileCache::new(16)),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    }));
    api_tiles::router(state)
}

struct MultiParamMockEngine;

impl MapEngine for MultiParamMockEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        // Vary the pixel values by parameter so the `parameter` field on
        // the cache key actually changes the rendered bytes — the
        // cross-parameter ETag test depends on this. Fold the name into
        // a value in [0, 1] (within the style's min/max range) so the
        // colormap produces a different uniform fill per parameter.
        let fill: f64 = parameter
            .map(|p| {
                let mut h: u64 = 0xcbf29ce484222325;
                for &b in p.as_bytes() {
                    h ^= b as u64;
                    h = h.wrapping_mul(0x100000001b3);
                }
                ((h & 0xff) as f64) / 255.0
            })
            .unwrap_or(0.0);
        let pixel_count = (width * height) as usize;
        let values: Vec<Option<f64>> = vec![Some(fill); pixel_count];
        Ok(RasterTile {
            width,
            height,
            values: values.into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some([0.0, 0.0, 10.0, 10.0]),
            times: vec![],
            parameter: "2t".into(),
            unit: "K".into(),
            parameters: vec![
                ds_core::map_engine::ParameterInfo {
                    name: "2t".into(),
                    title: "Temperature".into(),
                    unit: "°C".into(),
                },
                ds_core::map_engine::ParameterInfo {
                    name: "10u".into(),
                    title: "U Wind".into(),
                    unit: "".into(),
                },
            ],
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

fn build_multi_param_router() -> axum::Router {
    let engine: Arc<dyn MapEngine> = Arc::new(MultiParamMockEngine);
    let mut engines = HashMap::new();
    let mut collections = HashMap::new();
    let mut styles_map = HashMap::new();

    engines.insert("wx".to_string(), engine);
    collections.insert(
        "wx".to_string(),
        CollectionConfig {
            id: "wx".to_string(),
            title: "Forecast".to_string(),
            description: "Test multi-param".to_string(),
            data_path: None,
            apis: vec!["tiles".to_string()],
            engine_type: "grib".to_string(),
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

    let cmap = Arc::new(LutColorMap::from_builtin(
        BuiltinColormap::Viridis,
        0.0,
        1.0,
    ));
    let mut layer_styles = HashMap::new();
    layer_styles.insert(
        "default".to_string(),
        StyleInfo {
            name: "default".to_string(),
            title: "Default".to_string(),
            palette: ds_render::builtin_palette_arc("viridis").unwrap(),
            colormap: cmap,
            min: 0.0,
            max: 1.0,
            parameter: None,
            contour: None,
        },
    );
    styles_map.insert("wx".to_string(), layer_styles);

    let state = Arc::new(ArcSwap::from_pointee(TilesState {
        map_engines: engines,
        collections,
        styles: styles_map,
        feature_engines: HashMap::new(),
        feature_collections: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        rendered_cache: Arc::new(RenderedCache::new(16)),
        vector_tile_cache: Arc::new(VectorTileCache::new(16)),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    }));
    api_tiles::router(state)
}

async fn get_on(app: axum::Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

// ---------------------------------------------------------------------------
// Parameter discovery (#279)
// ---------------------------------------------------------------------------

mod parameter_discovery {
    use super::*;

    /// The collection advertises the valid `parameter-name` values, in EDR's
    /// `parameter_names` shape, sorted by name.
    #[tokio::test]
    async fn multi_parameter_collection_lists_its_parameters() {
        let (status, json) = get_on(build_multi_param_router(), "/collections/wx").await;
        assert_eq!(status, StatusCode::OK);
        let parameters = json["parameter_names"].as_object().unwrap();
        assert_eq!(parameters.keys().collect::<Vec<_>>(), ["10u", "2t"]);
        let t2 = &parameters["2t"];
        assert_eq!(t2["type"], "Parameter");
        assert_eq!(t2["observedProperty"]["label"]["en"], "Temperature");
        assert_eq!(t2["unit"]["symbol"]["value"], "°C");
        assert!(
            parameters["10u"].get("unit").is_none(),
            "unknown unit omitted"
        );

        let (_, list) = get_on(build_multi_param_router(), "/collections").await;
        assert_eq!(
            list["collections"][0]["parameter_names"],
            json["parameter_names"]
        );
    }

    /// A single-parameter collection ignores `parameter-name`: nothing to list.
    #[tokio::test]
    async fn single_parameter_collection_lists_no_parameters() {
        let (status, json) = get("/collections/radar").await;
        assert_eq!(status, StatusCode::OK);
        assert!(json.get("parameter_names").is_none());
    }

    /// The map tile and styled map tile routes declare the selector.
    #[tokio::test]
    async fn render_routes_declare_parameter_name() {
        let (_, api) = get_on(build_multi_param_router(), "/api").await;
        assert_eq!(
            api["components"]["parameters"]["parameter-name"]["name"],
            "parameter-name"
        );
        for path in [
            "/tiles/collections/wx/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}",
            "/tiles/collections/wx/styles/{styleId}/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}",
        ] {
            let parameters = api["paths"][path]["get"]["parameters"].as_array().unwrap();
            assert!(
                parameters
                    .iter()
                    .any(|p| p["$ref"] == "#/components/parameters/parameter-name"),
                "{path}: {parameters:?}"
            );
        }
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
    async fn has_openapi_field() {
        let (_, json) = get("/api").await;
        assert!(json["openapi"].is_string());
    }

    #[tokio::test]
    async fn has_paths() {
        let (_, json) = get("/api").await;
        assert!(json["paths"].is_object());
    }

    #[tokio::test]
    async fn has_tile_path_for_collection() {
        let (_, json) = get("/api").await;
        let paths = json["paths"].as_object().unwrap();
        let has_tile_path = paths
            .keys()
            .any(|k| k.contains("radar") && k.contains("tiles") && k.contains("tileMatrix"));
        assert!(
            has_tile_path,
            "Expected a tile path for the radar collection in the OpenAPI paths"
        );
    }
}

// ---------------------------------------------------------------------------
// Styled tile tests
// ---------------------------------------------------------------------------

mod styled_tile {
    use super::*;

    #[tokio::test]
    async fn valid_style_returns_200() {
        let (status, _, body) =
            get_raw("/collections/radar/styles/default/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[tokio::test]
    async fn grayscale_style_returns_200() {
        let (status, _, body) =
            get_raw("/collections/radar/styles/grayscale/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[tokio::test]
    async fn unknown_style_returns_404() {
        let (status, _) =
            get("/collections/radar/styles/nonexistent/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) =
            get("/collections/nonexistent/styles/default/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

// ---------------------------------------------------------------------------
// Style legend tests
// ---------------------------------------------------------------------------

mod style_legend {
    use super::*;

    /// `?f=` defaults to the machine-readable legend: value range,
    /// interpolation mode and one entry per palette stop.
    #[tokio::test]
    async fn defaults_to_json_description() {
        let (status, json) = get("/collections/radar/styles/default/legend").await;
        assert_eq!(status, StatusCode::OK);

        assert_eq!(json["style"], "default");
        assert_eq!(json["title"], "Default");
        // Resolved from the engine's raster_info().
        assert_eq!(json["parameter"], "reflectivity");
        assert_eq!(json["unit"], "dBZ");
        assert_eq!(json["min"], 0.0);
        assert_eq!(json["max"], 1.0);
        assert_eq!(json["interpolation"], "linear");

        let palette = ds_render::builtin_palette("viridis").unwrap();
        let stops = json["stops"].as_array().unwrap();
        assert_eq!(stops.len(), palette.stops.len());
        assert_eq!(stops[0]["value"], palette.stops[0].value);
        assert_eq!(stops[0]["color"], "#440154");
        // Builtin palettes define no explicit nodata colour — omitted, not null.
        assert!(json.get("nodataColor").is_none());
    }

    /// A named style describes its own palette, not the default's.
    #[tokio::test]
    async fn named_style_describes_its_own_palette() {
        let (status, json) = get("/collections/radar/styles/grayscale/legend").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["style"], "grayscale");
        assert_eq!(json["title"], "Grayscale");
        let stops = json["stops"].as_array().unwrap();
        assert_eq!(
            stops.len(),
            ds_render::builtin_palette("grayscale").unwrap().stops.len()
        );
        assert_eq!(stops[0]["color"], "#000000");
        assert_eq!(stops[stops.len() - 1]["color"], "#FFFFFF");
    }

    #[tokio::test]
    async fn png_returns_a_rendered_legend_image() {
        let (status, headers, body) =
            get_raw("/collections/radar/styles/default/legend?f=png").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("content-type").unwrap(), "image/png");
        // Cacheable for a day, but NOT immutable — palettes are hot-reloadable.
        assert_eq!(
            headers.get("cache-control").unwrap(),
            "public, max-age=86400"
        );
        assert!(
            body.starts_with(&[0x89, b'P', b'N', b'G']),
            "not a PNG: {:?}",
            &body[..4.min(body.len())]
        );
    }

    #[tokio::test]
    async fn unknown_style_returns_404() {
        let (status, _) = get("/collections/radar/styles/nope/legend").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_collection_returns_404() {
        let (status, _) = get("/collections/nonexistent/styles/default/legend").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unsupported_format_returns_400() {
        let (status, _) = get("/collections/radar/styles/default/legend?f=mvt").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// The legend takes `f` and `parameter-name`; any other parameter is
    /// the tile routes' 400 naming those two, never silently ignored
    /// (#1073).
    #[tokio::test]
    async fn unknown_parameters_are_400_naming_the_accepted_ones() {
        const LEGEND: &str = "/collections/radar/styles/default/legend";
        for (query, name) in [
            ("width=100", "width"),
            ("f=png&parameter_name=t", "parameter_name"),
            ("_=1700000000000", "_"),
            ("F=png", "F"),
        ] {
            let uri = format!("{LEGEND}?{query}");
            let (status, json) = get(&uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {json}");
            assert_eq!(json["code"], "BadRequest", "{uri}");
            assert_eq!(
                json["description"],
                format!("Unknown query parameter '{name}'. Supported: f, parameter-name"),
                "{uri}"
            );
        }
        for query in [
            "",
            "f=json",
            "f=png",
            "parameter-name=reflectivity&f=image/png",
        ] {
            let uri = format!("{LEGEND}?{query}");
            let (status, _, body) = get_raw(&uri).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{uri}: {}",
                String::from_utf8_lossy(&body)
            );
        }
    }

    /// The collection metadata links every style's legend, so a client that
    /// read `/collections/{id}` can fetch the palette without guessing a URL.
    #[tokio::test]
    async fn collection_metadata_styles_link_their_legends() {
        let (_, json) = get("/collections/radar").await;
        let styles = json["styles"].as_array().unwrap();
        assert!(!styles.is_empty());
        for style in styles {
            let id = style["id"].as_str().unwrap();
            let legend = style["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["rel"] == api_common::rel::LEGEND)
                .unwrap_or_else(|| panic!("style {id} has no legend link"));
            assert_eq!(
                legend["href"],
                format!("/tiles/collections/radar/styles/{id}/legend")
            );
            assert_eq!(legend["type"], "application/json");
        }
    }

    /// The OpenAPI document advertises the endpoint (repo rule: every new
    /// endpoint updates `api_definition()`).
    #[tokio::test]
    async fn is_advertised_in_the_api_definition() {
        let (_, json) = get("/api").await;
        let path = &json["paths"]["/tiles/collections/radar/styles/{styleId}/legend"]["get"];
        assert!(
            path.is_object(),
            "legend path missing from the OpenAPI spec"
        );
        assert_eq!(
            path["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/legend"
        );
        assert!(json["components"]["schemas"]["legend"].is_object());
        // It documents exactly the query parameters the route accepts.
        let query: Vec<&str> = path["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|parameter| parameter["in"] == "query")
            .map(|parameter| parameter["name"].as_str().unwrap())
            .collect();
        assert_eq!(query, api_tiles::params::LEGEND_PARAMETERS);
    }
}

// ---------------------------------------------------------------------------
// Vector tile (MVT) tests
// ---------------------------------------------------------------------------

mod mvt {
    use super::*;
    use ds_core::feature::{Feature, FeaturePage, FeatureQuery, Geometry, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use std::sync::Arc as StdArc;

    struct PointFeatureEngine {
        features: Vec<Feature>,
        extent: Option<[f64; 4]>,
    }

    impl PointFeatureEngine {
        fn three_points() -> Self {
            let mk = |id: &str, x: f64, y: f64, name: &str| Feature {
                id: id.into(),
                geometry: StdArc::new(Geometry::Point { x, y }),
                properties: StdArc::new(
                    [("name".to_string(), PropertyValue::String(name.into()))]
                        .into_iter()
                        .collect(),
                ),
                related: Vec::new(),
            };
            Self {
                features: vec![
                    mk("1", 0.0, 0.0, "origin"),
                    mk("2", 10.0, 20.0, "northeast"),
                    mk("3", -50.0, 30.0, "atlantic"),
                ],
                extent: Some([-50.0, 0.0, 10.0, 30.0]),
            }
        }
    }

    impl FeatureEngine for PointFeatureEngine {
        fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            let bbox = query.bbox.as_ref();
            let matched: Vec<&Feature> = self
                .features
                .iter()
                .filter(|f| match (&*f.geometry, bbox) {
                    (Geometry::Point { x, y }, Some(b)) => b.contains(*x, *y),
                    _ => true,
                })
                .collect();
            let n = matched.len();
            // Honour `limit` literally to match `GeoJsonEngine`'s real
            // semantics (a previous version of the mock special-cased zero
            // as "no limit", which hid the empty-tile bug fixed alongside
            // this test).
            let take = query.limit.min(n);
            let features: Vec<Feature> = matched.into_iter().take(take).cloned().collect();
            Ok(FeaturePage {
                features,
                number_matched: Some(n),
                number_returned: take,
                next_offset: None,
                next_cursor: None,
            })
        }

        fn get_feature(&self, id: &str) -> Result<Feature, DataServerError> {
            self.features
                .iter()
                .find(|f| f.id == id)
                .cloned()
                .ok_or_else(|| DataServerError::FeatureNotFound(id.to_string()))
        }

        fn feature_count(&self) -> usize {
            self.features.len()
        }

        fn spatial_extent(&self) -> Option<[f64; 4]> {
            self.extent
        }
    }

    fn build_mvt_router() -> axum::Router {
        api_tiles::router(build_mvt_state())
    }

    /// A vector tile has no encoder quality: `quality` is a 400 on both the
    /// per-API content-negotiated route and the shared root's vector route,
    /// never silently ignored (#605).
    #[tokio::test]
    async fn quality_is_rejected_for_vector_tiles() {
        for (app, uri) in [
            (
                build_mvt_router(),
                "/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt&quality=80",
            ),
            (
                super::shared_router(build_mvt_state()),
                "/collections/places/tiles/WebMercatorQuad/0/0/0?quality=80",
            ),
        ] {
            let resp = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json["description"], "'quality' is not supported for vector tiles",
                "{uri}"
            );
        }
    }

    /// The map tile parameters are map tiles' alone: vector tiles reject
    /// each, and any unknown parameter, rather than ignore it (#605, #946).
    /// A time subset on another axis is a 400 too. Both routes.
    #[tokio::test]
    async fn map_tile_and_unknown_parameters_are_rejected_on_vector_tiles() {
        for (query, expected) in [
            ("width=512", "'width' is not supported for vector tiles"),
            ("height=512", "'height' is not supported for vector tiles"),
            (
                "scale-denominator=1e6",
                "'scale-denominator' is not supported for vector tiles",
            ),
            (
                "elevation=1",
                "'elevation' is not supported for vector tiles",
            ),
            (
                "parameter-name=x",
                "'parameter-name' is not supported for vector tiles",
            ),
            (
                "foo=1",
                "Unknown query parameter 'foo'. Supported: f, datetime, subset",
            ),
            (
                "subset=time(%222024-01-01T00:00:00Z%22)",
                "subset axis 'time' is not supported; valid axes: datetime",
            ),
        ] {
            for (app, uri) in [
                (
                    build_mvt_router(),
                    format!("/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt&{query}"),
                ),
                (
                    super::shared_router(build_mvt_state()),
                    format!("/collections/places/tiles/WebMercatorQuad/0/0/0?{query}"),
                ),
            ] {
                let resp = app
                    .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                let json: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(json["description"], expected, "{uri}");
            }
        }
    }

    fn build_mvt_state() -> api_tiles::AppState {
        let engine: Arc<dyn FeatureEngine> = Arc::new(PointFeatureEngine::three_points());
        let mut feature_engines = HashMap::new();
        let mut feature_collections = HashMap::new();
        feature_engines.insert("places".to_string(), engine);
        feature_collections.insert(
            "places".to_string(),
            CollectionConfig {
                id: "places".to_string(),
                title: "Places".to_string(),
                description: "Test points".to_string(),
                data_path: None,
                apis: vec!["tiles".to_string()],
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

        Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            feature_engines,
            feature_collections,
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(16)),
            vector_tile_cache: Arc::new(VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }))
    }

    /// A vector collection has no legend at the shared root (#792): the
    /// root's legend route answers a collection Tiles draws as a raster, so
    /// a vector one's style, were one registered, links only its tilesets,
    /// and the shared definition describes no legend for it.
    #[tokio::test]
    async fn a_vector_collection_links_no_legend_at_the_shared_root() {
        use api_common::shared::BuildingBlock;
        let state = build_mvt_state();
        let mut styled = (**state.load()).clone();
        styled.styles.insert(
            "places".into(),
            HashMap::from([(
                "default".to_string(),
                super::palette_style("default", "viridis", None),
            )]),
        );
        let block = api_tiles::TilesBlock::new(Arc::new(ArcSwap::from_pointee(styled)));
        let places = block.collection("places", "https://x").unwrap();
        let styles = places.fields["styles"].as_array().unwrap();
        assert_eq!(styles.len(), 1);
        for style in styles {
            assert!(
                style["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|l| l["rel"] != api_common::rel::LEGEND),
                "{style}"
            );
        }
        assert!(!block
            .openapi("")
            .paths
            .keys()
            .any(|path| path.ends_with("/legend")));
    }

    /// Mock engine that always returns at least one more feature than the
    /// density cap permits, regardless of the requested bbox or limit.
    /// Used to exercise the `tile-too-dense` 400 branch.
    struct OverflowingFeatureEngine {
        /// How many features to emit. The handler asks for
        /// `MAX_FEATURES_PER_TILE + 1`; the density guard fires when
        /// `features.len() > MAX_FEATURES_PER_TILE`, so any value ≥ that
        /// threshold trips the branch.
        emit: usize,
    }

    impl FeatureEngine for OverflowingFeatureEngine {
        fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            // Honour `limit` so the test still trips the guard cleanly: the
            // handler asks for `MAX + 1`, and we cap at that — returning a
            // gigantic vector here would just waste memory.
            let take = query.limit.min(self.emit);
            let f = Feature {
                id: "pt".into(),
                geometry: StdArc::new(Geometry::Point { x: 0.0, y: 0.0 }),
                properties: StdArc::new(Default::default()),
                related: Vec::new(),
            };
            let features: Vec<Feature> = std::iter::repeat_with(|| f.clone()).take(take).collect();
            let len = features.len();
            Ok(FeaturePage {
                features,
                number_matched: Some(self.emit),
                number_returned: len,
                next_offset: None,
                next_cursor: None,
            })
        }

        fn get_feature(&self, _id: &str) -> Result<Feature, DataServerError> {
            Err(DataServerError::FeatureNotFound("unused".into()))
        }

        fn feature_count(&self) -> usize {
            self.emit
        }

        fn spatial_extent(&self) -> Option<[f64; 4]> {
            Some([-180.0, -85.0, 180.0, 85.0])
        }
    }

    fn build_dense_router(emit: usize) -> axum::Router {
        build_vector_router(Arc::new(OverflowingFeatureEngine { emit }))
    }

    /// A vector-only collection `dense` served from `engine`.
    fn build_vector_router(engine: Arc<dyn FeatureEngine>) -> axum::Router {
        let mut feature_engines = HashMap::new();
        let mut feature_collections = HashMap::new();
        feature_engines.insert("dense".to_string(), engine);
        feature_collections.insert(
            "dense".to_string(),
            CollectionConfig {
                id: "dense".to_string(),
                title: "Dense".to_string(),
                description: "Always-overflow mock".to_string(),
                data_path: None,
                apis: vec!["tiles".to_string()],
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

        let state = Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            feature_engines,
            feature_collections,
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(16)),
            vector_tile_cache: Arc::new(VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }));
        api_tiles::router(state)
    }

    async fn fetch(uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let app = build_mvt_router();
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, headers, body)
    }

    /// Shared-root vector tiles (`…/tiles`, no `?f=mvt`) are the per-API
    /// service's MVT bytes; raster selectors are rejected, not ignored. A
    /// time is a vector tile's too (`vector_tile_time`).
    #[tokio::test]
    async fn shared_root_vector_tiles_match_the_per_api_service() {
        let state = build_mvt_state();
        let (status, headers, body) = get_raw_on(
            api_tiles::router(state.clone()),
            "/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let shared = shared_router(state);
        let (shared_status, shared_headers, shared_body) = get_raw_on(
            shared.clone(),
            "/collections/places/tiles/WebMercatorQuad/0/0/0",
        )
        .await;
        assert_eq!(shared_status, StatusCode::OK);
        assert_eq!(body, shared_body);
        assert_eq!(headers["etag"], shared_headers["etag"]);
        assert_eq!(
            shared_headers["content-type"],
            "application/vnd.mapbox-vector-tile"
        );
        for query in ["f=image/png", "elevation=0.5", "parameter-name=x"] {
            let (status, _, _) = get_raw_on(
                shared.clone(),
                &format!("/collections/places/tiles/WebMercatorQuad/0/0/0?{query}"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        }
        let (status, _, _) = get_raw_on(shared, "/collections/places/map/tiles").await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a vector collection has no map tiles"
        );
    }

    #[tokio::test]
    async fn vector_collection_advertises_the_registered_vector_tilesets_relation() {
        let (status, _, body) = fetch("/collections/places").await;
        assert_eq!(status, StatusCode::OK);
        let json: Value = serde_json::from_slice(&body).unwrap();
        let rels: Vec<&str> = json["links"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l["rel"].as_str())
            .collect();
        assert!(rels.contains(&api_common::rel::TILESETS_VECTOR));
        assert!(!rels.contains(&api_common::rel::TILESETS_MAP));
    }

    #[tokio::test]
    async fn pbf_route_returns_200_with_mvt_content_type() {
        let (status, headers, body) =
            fetch("/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("content-type").unwrap(),
            "application/vnd.mapbox-vector-tile"
        );
        assert!(!body.is_empty(), "MVT body must be non-empty");
        // Layer name and tag key both appear in plaintext in the protobuf.
        assert!(
            body.windows(b"places".len()).any(|w| w == b"places"),
            "layer name 'places' missing from encoded MVT"
        );
        assert!(
            body.windows(b"name".len()).any(|w| w == b"name"),
            "property key 'name' missing from encoded MVT"
        );
    }

    #[tokio::test]
    async fn pbf_route_emits_etag_and_cache_control() {
        let (_, headers, _) = fetch("/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt").await;
        let etag = headers
            .get("etag")
            .expect("ETag must be set")
            .to_str()
            .unwrap();
        // Weak (#1500): the server's compression layer gzips the tile after
        // the handler tagged it, so the tag names both forms.
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{etag}");
        assert_eq!(headers.get("cache-control").unwrap(), "public, max-age=300");
        assert_eq!(
            headers.get("x-content-type-options").unwrap(),
            "nosniff",
            "MVT responses must set nosniff to match the raster tile path"
        );
    }

    #[tokio::test]
    async fn pbf_route_if_none_match_returns_304() {
        // First fetch to learn the ETag.
        let (_, headers, _) = fetch("/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt").await;
        let etag = headers.get("etag").unwrap().clone();

        let app = build_mvt_router();
        let req = Request::builder()
            .uri("/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt")
            .header("if-none-match", &etag)
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        // The `Vary` the server's compression layer gives the tile's 200,
        // which it never adds to the empty 304 (RFC 9110 §15.4.5).
        assert_eq!(resp.headers()["vary"], "accept-encoding");

        // `If-None-Match` compares weakly (RFC 9110 §13.1.2, #1500): the
        // strong form of the same tag, which a client held before the tag
        // turned weak, revalidates too.
        let strong = etag.to_str().unwrap().trim_start_matches("W/").to_owned();
        let req = Request::builder()
            .uri("/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt")
            .header("if-none-match", strong)
            .body(Body::empty())
            .unwrap();
        let resp = build_mvt_router().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn pbf_unknown_collection_returns_404() {
        let (status, _, _) = fetch("/collections/missing/tiles/WebMercatorQuad/0/0/0?f=mvt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pbf_unsupported_tms_returns_400() {
        let (status, _, _) = fetch("/collections/places/tiles/Bogus/0/0/0?f=mvt").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn pbf_out_of_range_tile_returns_404() {
        // z=0 has only one tile (0/0/0); (0/99/99) is outside the matrix.
        let (status, _, _) = fetch("/collections/places/tiles/WebMercatorQuad/0/99/99?f=mvt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pbf_crs84_route_also_works() {
        let (status, headers, body) =
            fetch("/collections/places/tiles/WorldCRS84Quad/0/0/0?f=mvt").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("content-type").unwrap(),
            "application/vnd.mapbox-vector-tile"
        );
        assert!(!body.is_empty());
    }

    #[tokio::test]
    async fn raster_default_path_still_404s_without_map_engine() {
        // Same URL without `?f=mvt` requests a raster tile; with no MapEngine
        // registered for this collection, that must 404.
        let (status, _, _) = fetch("/collections/places/tiles/WebMercatorQuad/0/0/0").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn mvt_via_canonical_mime_token_also_works() {
        let (status, headers, body) = fetch(
            "/collections/places/tiles/WebMercatorQuad/0/0/0?f=application/vnd.mapbox-vector-tile",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("content-type").unwrap(),
            "application/vnd.mapbox-vector-tile"
        );
        assert!(!body.is_empty());
    }

    #[tokio::test]
    async fn vector_only_collection_listed_in_collections() {
        let app = build_mvt_router();
        let req = Request::builder()
            .uri("/collections")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ids: Vec<&str> = json["collections"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"places"),
            "vector-only collection 'places' must appear in /collections, got {ids:?}"
        );
        let places = json["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"].as_str() == Some("places"))
            .unwrap();
        assert_eq!(
            places["dataType"].as_str(),
            Some("vector"),
            "vector-only collection must be advertised as dataType=vector"
        );
    }

    #[tokio::test]
    async fn pbf_tile_too_dense_returns_422() {
        // One past the cap → density guard fires.
        let app = build_dense_router(api_tiles::params::MAX_FEATURES_PER_TILE + 1);
        let req = Request::builder()
            .uri("/collections/dense/tiles/WebMercatorQuad/0/0/0?f=mvt")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // 422 Unprocessable Content: the request is well-formed; only the
        // data exceeds the per-tile feature budget.
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let body_str = std::str::from_utf8(&body).unwrap_or("");
        assert!(
            body_str.contains("tile-too-dense"),
            "422 body should mention the density guard, got: {body_str}"
        );
    }

    /// A `FeatureEngine` whose every query fails with
    /// `engine_errors::every_error()` at this index.
    struct FailingFeatureEngine(usize);

    impl FeatureEngine for FailingFeatureEngine {
        fn get_features(&self, _: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            Err(engine_errors::every_error().swap_remove(self.0))
        }

        fn get_feature(&self, _id: &str) -> Result<Feature, DataServerError> {
            Err(engine_errors::every_error().swap_remove(self.0))
        }

        fn feature_count(&self) -> usize {
            0
        }

        fn spatial_extent(&self) -> Option<[f64; 4]> {
            Some([-180.0, -85.0, 180.0, 85.0])
        }
    }

    /// A vector tile's engine error answers its class's status (#17), as a
    /// map tile's does: a busy engine is a 503 to retry and a request the
    /// engine turns down a 400 with its message, where every error but an
    /// unavailable source used to be a 500. A 5xx never names the detail.
    #[tokio::test]
    async fn every_vector_tile_engine_error_answers_its_class_status() {
        for (i, error) in engine_errors::every_error().iter().enumerate() {
            let app = build_vector_router(Arc::new(FailingFeatureEngine(i)));
            let req = Request::builder()
                .uri("/collections/dense/tiles/WebMercatorQuad/0/0/0?f=mvt")
                .body(Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            assert_eq!(status.as_u16(), error.class().status_code(), "{error:?}");
            assert_eq!(
                resp.headers()
                    .get("retry-after")
                    .map(|v| v.to_str().unwrap()),
                engine_errors::retry_after(error),
                "{error:?}"
            );
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8_lossy(&body);
            assert_eq!(
                body.contains(engine_errors::SECRET),
                status.is_client_error(),
                "{error:?}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn pbf_tile_at_density_cap_returns_200() {
        // Exactly at the cap → success path. Confirms the guard's boundary
        // condition isn't off-by-one (guard fires only on `>`, not `>=`).
        let app = build_dense_router(api_tiles::params::MAX_FEATURES_PER_TILE);
        let req = Request::builder()
            .uri("/collections/dense/tiles/WebMercatorQuad/0/0/0?f=mvt")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Vector tiles select no parameter, so a vector-only collection's tile
    /// route does not declare `parameter-name` (#279).
    #[tokio::test]
    async fn vector_only_tile_route_declares_no_parameter_name() {
        let (_, api) = get_on(build_mvt_router(), "/api").await;
        let path =
            "/tiles/collections/places/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}";
        let parameters = api["paths"][path]["get"]["parameters"].as_array().unwrap();
        assert!(!parameters
            .iter()
            .any(|p| p["$ref"] == "#/components/parameters/parameter-name"));
    }

    #[tokio::test]
    async fn vector_only_tilesets_advertises_mvt_item_link() {
        let app = build_mvt_router();
        let req = Request::builder()
            .uri("/collections/places/tiles")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let any_mvt_link = json["tilesets"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|t| t["links"].as_array().unwrap())
            .any(|l| l["type"].as_str() == Some("application/vnd.mapbox-vector-tile"));
        assert!(
            any_mvt_link,
            "vector-only collection tilesets must include at least one MVT item link"
        );
    }
}

// ---------------------------------------------------------------------------
// Temporal-grid jitter (mirrors the api-maps regression test, since
// temporal_grid is duplicated across the two crates)
// ---------------------------------------------------------------------------

mod temporal_grid_jitter {
    use super::*;

    struct JitteredTimesMockEngine;

    impl MapEngine for JitteredTimesMockEngine {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<chrono::DateTime<chrono::Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            Ok(RasterTile {
                width,
                height,
                values: vec![None; (width * height) as usize].into(),
            })
        }

        fn raster_info(&self) -> RasterInfo {
            // Gaps: 3599 s, 3601 s, 3600 s -> spread 2, mean 3600 -> PT1H.
            let t = |s: &str| {
                chrono::DateTime::parse_from_rfc3339(s)
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            };
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some([10.0, 55.0, 30.0, 70.0]),
                times: vec![
                    t("2024-01-01T00:00:00Z"),
                    t("2024-01-01T00:59:59Z"),
                    t("2024-01-01T02:00:00Z"),
                    t("2024-01-01T03:00:00Z"),
                ],
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    #[tokio::test]
    async fn temporal_grid_treats_jittered_series_as_regular() {
        let engine: Arc<dyn MapEngine> = Arc::new(JitteredTimesMockEngine);
        let mut engines = HashMap::new();
        let mut collections = HashMap::new();
        engines.insert("jit".to_string(), engine);
        collections.insert(
            "jit".to_string(),
            CollectionConfig {
                id: "jit".to_string(),
                title: "Jittered".to_string(),
                description: "Jittered".to_string(),
                data_path: None,
                apis: vec!["tiles".to_string()],
                engine_type: "geotiff".to_string(),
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
        let state = Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: engines,
            collections,
            styles: HashMap::new(),
            feature_engines: HashMap::new(),
            feature_collections: HashMap::new(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(16)),
            vector_tile_cache: Arc::new(VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            discovery: Default::default(),
        }));
        let app = api_tiles::router(state);
        let req = Request::builder()
            .uri("/collections/jit")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        let grid = &json["extent"]["temporal"]["grid"];
        assert_eq!(grid["cellsCount"], 4);
        assert_eq!(grid["resolution"], "PT1H");
        assert!(grid.get("coordinates").is_none());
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
    async fn invalid_limit_is_400() {
        let (status, _) = get("/collections?limit=-1").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

// ---------------------------------------------------------------------------
// Content negotiation — ?f=json|html (OGC API Common Part 2 conf/html, #296)
// ---------------------------------------------------------------------------
mod content_negotiation {
    use super::*;

    #[tokio::test]
    async fn f_html_serves_html() {
        let (status, headers, body) = get_raw("/collections?f=html").await;
        assert_eq!(status, StatusCode::OK);
        let ct = headers.get("content-type").unwrap().to_str().unwrap();
        assert!(ct.starts_with("text/html"), "content-type was {ct}");
        assert!(String::from_utf8_lossy(&body).contains("<!DOCTYPE html>"));
    }

    #[tokio::test]
    async fn collection_detail_serves_html() {
        let (status, headers, _) = get_raw("/collections/radar?f=html").await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html"));
    }

    #[tokio::test]
    async fn unknown_f_is_400() {
        let (status, _, _) = get_raw("/collections?f=xml").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn accept_header_selects_html() {
        let app = build_router();
        let req = Request::builder()
            .uri("/collections")
            .header("accept", "text/html")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/html"), "content-type was {ct}");
    }

    /// Negotiated responses carry `Vary: Accept` so shared caches don't serve
    /// the wrong representation.
    #[tokio::test]
    async fn negotiated_responses_set_vary_accept() {
        for uri in [
            "/collections",
            "/collections?f=html",
            "/collections/radar",
            "/conformance",
            "/",
        ] {
            let (_, headers, _) = get_raw(uri).await;
            let vary = headers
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

/// Keywords + license surface in the Tiles collection JSON. api-maps/api-wms
/// had assertions already; this closes the gap for Tiles (review on PR #324).
mod metadata_extras {
    use super::*;

    fn state_with(
        keywords: Vec<String>,
        license: Option<ds_core::config::LicenseConfig>,
    ) -> axum::Router {
        let mut engines = HashMap::new();
        let mut collections = HashMap::new();
        engines.insert(
            "radar".to_string(),
            Arc::new(MockMapEngine::new()) as Arc<dyn MapEngine>,
        );
        collections.insert(
            "radar".to_string(),
            CollectionConfig {
                id: "radar".to_string(),
                title: "Test Radar".to_string(),
                description: "Test radar data".to_string(),
                data_path: None,
                apis: vec!["tiles".to_string()],
                engine_type: "geotiff".to_string(),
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
        let state = Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: engines,
            collections,
            styles: HashMap::new(),
            feature_engines: HashMap::new(),
            feature_collections: HashMap::new(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(16)),
            vector_tile_cache: Arc::new(VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            discovery: Default::default(),
        }));
        api_tiles::router(state)
    }

    async fn collection_json(
        keywords: Vec<String>,
        license: Option<ds_core::config::LicenseConfig>,
    ) -> Value {
        let app = state_with(keywords, license);
        let req = Request::builder()
            .uri("/collections/radar")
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
        // End-to-end guard for config.keywords -> tuple -> CollectionMatch.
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
        let json = collection_json(vec!["radar".into(), "weather".into()], Some(lic)).await;
        assert_eq!(json["keywords"], serde_json::json!(["radar", "weather"]));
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

// ---------------------------------------------------------------------------
// Run-less tile must track the engine's latest model run (#521)
// ---------------------------------------------------------------------------

/// Mock forecast engine whose run list can be advanced mid-test — the Tiles
/// twin of the WMS/Maps `RunSwapMockMapEngine`. A tile naming no run
/// (`subset=reference_time(…)`, #337) exercises the
/// `resolve_reference_time(time, None)` path.
struct RunSwapMockMapEngine {
    runs: Arc<std::sync::RwLock<Vec<chrono::DateTime<chrono::Utc>>>>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl MapEngine for RunSwapMockMapEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let idx = self.runs.read().unwrap().len().min(2);
        let v = 0.2 + 0.3 * idx as f64;
        Ok(RasterTile {
            width,
            height,
            values: vec![Some(v); (width * height) as usize].into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some([10.0, 55.0, 30.0, 70.0]),
            times: vec!["2026-07-11T20:00:00Z".parse().unwrap()],
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: self.runs.read().unwrap().clone(),
            native_grid: None,
        }
    }

    fn resolve_reference_time(
        &self,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        // Run-retaining engine contract (#521): None ⇒ the concrete run the
        // render would use (latest here).
        reference_time.or_else(|| self.runs.read().unwrap().last().copied())
    }
}

/// The #521 stale-run replay on the Tiles path: the no-TTL rendered cache must
/// key on the concrete latest run so a new run (or nowcast generation)
/// re-renders instead of serving the first run's pixels forever.
#[tokio::test]
async fn tile_re_renders_when_a_new_run_lands() {
    let runs = Arc::new(std::sync::RwLock::new(vec!["2026-07-11T12:00:00Z"
        .parse()
        .unwrap()]));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = build_router_with_engine(Arc::new(RunSwapMockMapEngine {
        runs: runs.clone(),
        calls: calls.clone(),
    }));
    let uri = "/collections/radar/tiles/WebMercatorQuad/2/2/1";

    // 1. Cold render under run 1.
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

    // 2. Repeat: pure cache hit under the concrete run-1 key.
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

    // 3. A new run supersedes the latest → the same request must re-render.
    //    Pre-#521 (key reference_time: None) this served the stale hit.
    runs.write()
        .unwrap()
        .push("2026-07-11T18:00:00Z".parse().unwrap());
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "new latest run must miss the run-1 cache entry and re-render"
    );
}

/// #1421: a tile naming no run, on an engine that retains runs, draws an
/// exact valid time from whichever run is the latest now, and a newer run
/// re-covers it later (a nowcast generation every few minutes, a forecast
/// run every few hours). Its tile is never `immutable`. Once the engine
/// retains no runs, the same exact step is.
#[tokio::test]
async fn an_exact_step_without_a_fixed_run_is_not_immutable() {
    const IMMUTABLE: &str = "public, max-age=86400, immutable";
    const SHORT: &str = "public, max-age=60, must-revalidate";
    let runs = Arc::new(std::sync::RwLock::new(vec!["2026-07-11T12:00:00Z"
        .parse()
        .unwrap()]));
    let app = build_router_with_engine(Arc::new(RunSwapMockMapEngine {
        runs: runs.clone(),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));
    async fn cache_control(app: &axum::Router) -> String {
        let uri = "/collections/radar/tiles/WebMercatorQuad/2/2/1?datetime=2026-07-11T20:00:00Z";
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.headers()[axum::http::header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .to_string()
    }
    // A cold render and a cache hit alike.
    assert_eq!(cache_control(&app).await, SHORT);
    assert_eq!(cache_control(&app).await, SHORT);
    runs.write().unwrap().clear();
    assert_eq!(cache_control(&app).await, IMMUTABLE);
}

/// #337: a map tile naming a run with `subset=reference_time(…)`, drawn at
/// an exact valid time, is a fixed frame: `immutable`, on the per-API tile
/// route and the shared root's map tile alike. `*` names none.
#[tokio::test]
async fn an_exact_step_of_a_named_run_is_immutable() {
    const IMMUTABLE: &str = "public, max-age=86400, immutable";
    const SHORT: &str = "public, max-age=60, must-revalidate";
    let state = build_state_with_engine(Arc::new(RunSwapMockMapEngine {
        runs: Arc::new(std::sync::RwLock::new(vec![
            "2026-07-11T12:00:00Z".parse().unwrap(),
            "2026-07-11T18:00:00Z".parse().unwrap(),
        ])),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));
    for (app, path) in [
        (
            api_tiles::router(state.clone()),
            "/collections/radar/tiles/WebMercatorQuad/2/2/1",
        ),
        (
            shared_router(state.clone()),
            "/collections/radar/map/tiles/WebMercatorQuad/2/2/1",
        ),
    ] {
        for (run, expected) in [
            (
                "&subset=reference_time(%222026-07-11T12:00:00Z%22)",
                IMMUTABLE,
            ),
            (
                "&subset=reference_time(%222026-07-11T18:00:00Z%22)",
                IMMUTABLE,
            ),
            ("&subset=reference_time(*)", SHORT),
            ("", SHORT),
        ] {
            let uri = format!("{path}?datetime=2026-07-11T20:00:00Z{run}");
            let (status, headers, _) = get_raw_on(app.clone(), &uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(
                headers[axum::http::header::CACHE_CONTROL],
                expected,
                "{uri}"
            );
        }
        let uri = format!("{path}?subset=reference_time(%222026-07-11T06:00:00Z%22)");
        let (status, _, body) = get_raw_on(app.clone(), &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["description"]
                .as_str()
                .unwrap()
                .contains("is not a model run"),
            "{json}"
        );
    }
}

/// #337: the runs are the collection's `reference_time` dimension. A
/// collection without runs has neither the dimension nor the axis: the 400
/// names `datetime`, as a vector tile's does.
#[tokio::test]
async fn reference_time_is_a_dimension_and_axis_only_with_runs() {
    let app = build_router_with_engine(Arc::new(RunSwapMockMapEngine {
        runs: Arc::new(std::sync::RwLock::new(vec!["2026-07-11T12:00:00Z"
            .parse()
            .unwrap()])),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));
    let (status, collection) = get_on(app, "/collections/radar").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        collection["extent"]["reference_time"]["grid"]["coordinates"],
        serde_json::json!(["2026-07-11T12:00:00Z"])
    );

    let (status, collection) = get("/collections/radar").await;
    assert_eq!(status, StatusCode::OK);
    assert!(collection["extent"].is_object(), "{collection}");
    assert!(collection["extent"].get("reference_time").is_none());
    let (status, json) =
        get("/collections/radar/tiles/WebMercatorQuad/0/0/0?subset=reference_time(*)").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        json["description"],
        "subset axis 'reference_time' is not supported; valid axes: datetime"
    );
}

// ---------------------------------------------------------------------------
// Per-parameter style layers
// ---------------------------------------------------------------------------

/// A multi-parameter engine, so `parameter-name=` passes the handler's
/// validation against `raster_info().parameters` and the request exercises the
/// real multi-parameter shape. Pixels are the same 0..1 ramp `MockMapEngine`
/// produces, independent of the parameter — the point of these tests is which
/// COLORMAP the handler picks, not which data.
struct MultiParamMockMapEngine;

impl MapEngine for MultiParamMockMapEngine {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        _time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        Ok(ramp_tile(width, height))
    }

    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            parameters: vec![
                ds_core::map_engine::ParameterInfo {
                    name: "T".to_string(),
                    title: "Temperature".to_string(),
                    unit: "°C".into(),
                },
                ds_core::map_engine::ParameterInfo {
                    name: "RH".to_string(),
                    title: "Relative humidity".to_string(),
                    unit: "%".into(),
                },
            ],
            ..MockMapEngine::make_info()
        }
    }
}

/// The tile `MultiParamMockMapEngine` returns, rebuilt so a test can render a
/// reference image through `ds-render` and compare bytes.
fn ramp_tile(width: u32, height: u32) -> RasterTile {
    let pixel_count = (width * height) as usize;
    let values: Vec<Option<f64>> = (0..pixel_count)
        .map(|i| Some(i as f64 / pixel_count as f64))
        .collect();
    RasterTile {
        width,
        height,
        values: values.into(),
    }
}

/// A `StyleInfo` over a named built-in palette, resolved through the same
/// `StyleContext` the server uses so `colormap` and `palette` agree.
fn palette_style(name: &str, palette: &str, parameter: Option<&str>) -> StyleInfo {
    let resolved = ds_render::StyleContext::with_builtins()
        .build_colormap(&ds_render::StyleSpec {
            colormap: Some(palette),
            ..Default::default()
        })
        .expect("built-in palette resolves");
    StyleInfo {
        name: name.to_string(),
        title: format!("{palette} over {name}"),
        colormap: resolved.colormap,
        palette: resolved.palette,
        min: resolved.min,
        max: resolved.max,
        parameter: parameter.map(str::to_string),
        contour: None,
    }
}

/// The PNG a tile request must return when rendered with `palette`.
fn reference_tile_png(palette: &str) -> Vec<u8> {
    let style = palette_style("ref", palette, None);
    ds_render::render_tile(
        &ramp_tile(256, 256),
        style.colormap.as_ref(),
        ds_render::ImageFormat::Png,
    )
    .expect("reference render succeeds")
}

/// Router whose "radar" collection registers a per-parameter style layer for
/// `T` (as the server does for `[[wms.parameters]]`, bundle parameter entries
/// and built-in parameter defaults) but not for `RH`.
fn build_param_layer_router() -> axum::Router {
    build_param_layer_router_with(Arc::new(MultiParamMockMapEngine), param_layer_styles())
}

/// The style registry the server builds for a multi-parameter collection: the
/// collection-level map plus a per-parameter map for `T` only, so `RH` has to
/// fall back to the collection map.
fn param_layer_styles() -> HashMap<String, HashMap<String, StyleInfo>> {
    HashMap::from([
        (
            "radar".to_string(),
            HashMap::from([
                (
                    "default".to_string(),
                    palette_style("default", "viridis", None),
                ),
                ("alt".to_string(), palette_style("alt", "radar_dbz", None)),
            ]),
        ),
        (
            "radar/T".to_string(),
            HashMap::from([
                (
                    "default".to_string(),
                    palette_style("default", "grayscale", Some("T")),
                ),
                (
                    "alt".to_string(),
                    palette_style("alt", "temperature", Some("T")),
                ),
            ]),
        ),
    ])
}

fn build_param_layer_router_with(
    engine: Arc<dyn MapEngine>,
    styles: HashMap<String, HashMap<String, StyleInfo>>,
) -> axum::Router {
    let mut engines = HashMap::new();
    engines.insert("radar".to_string(), engine);

    let mut collections = HashMap::new();
    collections.insert(
        "radar".to_string(),
        CollectionConfig {
            id: "radar".to_string(),
            title: "Test Radar".to_string(),
            description: "Test radar data".to_string(),
            data_path: None,
            apis: vec!["tiles".to_string()],
            engine_type: "grib".to_string(),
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

    let state = Arc::new(ArcSwap::from_pointee(TilesState {
        map_engines: engines,
        collections,
        styles,
        feature_engines: HashMap::new(),
        feature_collections: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        rendered_cache: Arc::new(RenderedCache::new(16)),
        vector_tile_cache: Arc::new(VectorTileCache::new(16)),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    }));
    api_tiles::router(state)
}

mod parameter_styles {
    use super::*;

    const TILE: &str = "/collections/radar/tiles/WebMercatorQuad/0/0/0";

    async fn fetch(uri: &str) -> (StatusCode, Vec<u8>) {
        let app = build_param_layer_router();
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, body)
    }

    async fn fetch_json(uri: &str) -> (StatusCode, Value) {
        let (status, body) = fetch(uri).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// The gap this fixes: `parameter-name=T` renders with the `radar/T`
    /// layer's colormap, not the collection-level default. Before the fix the
    /// per-parameter palette was unreachable through Tiles entirely.
    #[tokio::test]
    async fn tile_with_parameter_name_uses_the_parameter_layer_style() {
        let (status, body) = fetch(&format!("{TILE}?parameter-name=T")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            reference_tile_png("grayscale"),
            "parameter-name=T must render with the radar/T layer's grayscale palette"
        );
        assert_ne!(
            body,
            reference_tile_png("viridis"),
            "the collection-level palette must not win over the parameter layer's"
        );
    }

    /// No `parameter-name` → the collection-level style, unchanged.
    #[tokio::test]
    async fn tile_without_parameter_name_keeps_the_collection_style() {
        let (status, body) = fetch(TILE).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, reference_tile_png("viridis"));
    }

    /// A parameter with no registered style layer falls back to the
    /// collection-level map (single-parameter engines rely on this too).
    #[tokio::test]
    async fn parameter_without_a_style_layer_falls_back_to_the_collection() {
        let (status, body) = fetch(&format!("{TILE}?parameter-name=RH")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, reference_tile_png("viridis"));
    }

    /// The styled route resolves the same way — a named style is taken from
    /// the parameter layer when the request selects that parameter.
    #[tokio::test]
    async fn styled_tile_route_resolves_the_parameter_layer() {
        let (status, body) =
            fetch("/collections/radar/styles/alt/tiles/WebMercatorQuad/0/0/0?parameter-name=T")
                .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, reference_tile_png("temperature"));
        assert_ne!(body, reference_tile_png("radar_dbz"));
    }

    /// The legend follows the same resolution, so a client's drawn legend
    /// matches the pixels it gets for that parameter.
    #[tokio::test]
    async fn legend_with_unknown_parameter_name_is_a_400() {
        // Mirrors render_tile: an unknown parameter must not fall back and
        // emit a legend labelled with a parameter that doesn't exist.
        let (status, json) =
            fetch_json("/collections/radar/styles/default/legend?parameter-name=BOGUS").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(json["description"]
            .as_str()
            .unwrap_or_default()
            .contains("BOGUS"));
    }

    #[tokio::test]
    async fn legend_with_parameter_name_describes_the_parameter_style() {
        let (status, json) =
            fetch_json("/collections/radar/styles/default/legend?parameter-name=T").await;
        assert_eq!(status, StatusCode::OK);
        let grayscale = ds_render::builtin_palette("grayscale").unwrap();
        let stops = json["stops"].as_array().unwrap();
        assert_eq!(stops.len(), grayscale.stops.len());
        assert_eq!(stops[0]["color"], "#000000");
        assert_eq!(stops[stops.len() - 1]["color"], "#FFFFFF");
        // The parameter comes from the style layer, not the engine default.
        assert_eq!(json["parameter"], "T");
        assert_eq!(json["unit"], "°C");
    }

    #[tokio::test]
    async fn legend_fallback_uses_requested_parameters_unit() {
        // RH has no dedicated style layer: the collection's dBZ unit must
        // not leak into its legend when falling back to the collection style.
        let (status, json) =
            fetch_json("/collections/radar/styles/default/legend?parameter-name=RH").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["parameter"], "RH");
        assert_eq!(json["unit"], "%");
    }

    #[tokio::test]
    async fn legend_without_parameter_name_describes_the_collection_style() {
        let (status, json) = fetch_json("/collections/radar/styles/default/legend").await;
        assert_eq!(status, StatusCode::OK);
        let viridis = ds_render::builtin_palette("viridis").unwrap();
        assert_eq!(json["stops"].as_array().unwrap().len(), viridis.stops.len());
        assert_eq!(json["stops"][0]["color"], "#440154");
        assert_eq!(json["parameter"], "reflectivity");
    }

    /// The new legend query parameter is advertised (repo rule: every new
    /// query param updates `api_definition()`).
    #[tokio::test]
    async fn legend_parameter_name_is_advertised_in_the_api_definition() {
        let (status, json) = fetch_json("/api").await;
        assert_eq!(status, StatusCode::OK);
        let params = json["paths"]["/tiles/collections/radar/styles/{styleId}/legend"]["get"]
            ["parameters"]
            .as_array()
            .unwrap();
        assert!(
            params.iter().any(|p| p["name"] == "parameter-name"),
            "legend must advertise parameter-name; got {params:?}"
        );
    }
}

/// #1133: a tile without `parameter-name` draws the engine's default
/// parameter, so it must draw it with that parameter's own style, exactly
/// as a tile naming it, never with the collection-level palette.
mod default_parameter_styles {
    use super::*;

    const TILE: &str = "/collections/radar/tiles/WebMercatorQuad/0/0/0";

    /// [`MultiParamMockMapEngine`] whose default parameter is `T`, the
    /// parameter [`param_layer_styles`] gives a style layer of its own
    /// (grayscale over the collection's viridis).
    struct DefaultTMockMapEngine;

    impl MapEngine for DefaultTMockMapEngine {
        fn get_raster_tile(
            &self,
            bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<chrono::DateTime<chrono::Utc>>,
            output_crs: &OutputCrs,
            parameter: Option<&str>,
            z: Option<f64>,
            reference_time: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            MultiParamMockMapEngine.get_raster_tile(
                bbox,
                width,
                height,
                time,
                output_crs,
                parameter,
                z,
                reference_time,
            )
        }

        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                parameter: "T".to_string(),
                unit: "°C".to_string(),
                ..MultiParamMockMapEngine.raster_info()
            }
        }
    }

    fn app_with(styles: HashMap<String, HashMap<String, StyleInfo>>) -> axum::Router {
        build_param_layer_router_with(Arc::new(DefaultTMockMapEngine), styles)
    }

    fn app() -> axum::Router {
        app_with(param_layer_styles())
    }

    /// Status, `x-cache` and body of one request.
    async fn fetch(app: &axum::Router, uri: &str) -> (StatusCode, String, Vec<u8>) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let x_cache = resp
            .headers()
            .get("x-cache")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, x_cache, body)
    }

    /// The bug: the default `T` drew with the collection's viridis. It now
    /// draws with its own grayscale, the same tile as `parameter-name=T`.
    #[tokio::test]
    async fn tile_without_parameter_name_draws_the_default_parameter_style() {
        let (status, _, unnamed) = fetch(&app(), TILE).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, named) = fetch(&app(), &format!("{TILE}?parameter-name=T")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(unnamed, named, "the default parameter draws as when named");
        assert_eq!(unnamed, reference_tile_png("grayscale"));
        assert_ne!(unnamed, reference_tile_png("viridis"));

        let styled = "/collections/radar/styles/alt/tiles/WebMercatorQuad/0/0/0";
        let (_, _, unnamed) = fetch(&app(), styled).await;
        let (_, _, named) = fetch(&app(), &format!("{styled}?parameter-name=T")).await;
        assert_eq!(unnamed, named);
        assert_eq!(unnamed, reference_tile_png("temperature"));
    }

    /// The rendered cache keys on the resolved style layer and parameter,
    /// so the two requests share one entry: the second is a hit.
    #[tokio::test]
    async fn tile_without_parameter_name_shares_the_cache_entry_of_the_named_parameter() {
        let app = app();
        let (_, x_cache, unnamed) = fetch(&app, TILE).await;
        assert_eq!(x_cache, "MISS");
        let (_, x_cache, named) = fetch(&app, &format!("{TILE}?parameter-name=T")).await;
        assert_eq!(x_cache, "HIT", "parameter-name=T keys as the unnamed tile");
        assert_eq!(unnamed, named);
    }

    /// A style only the collection layer offers stays reachable without
    /// `parameter-name`, on the collection's palette.
    #[tokio::test]
    async fn style_missing_from_the_default_parameter_layer_keeps_the_collection_style() {
        let mut styles = param_layer_styles();
        styles.get_mut("radar/T").unwrap().remove("alt");
        let (status, _, body) = fetch(
            &app_with(styles),
            "/collections/radar/styles/alt/tiles/WebMercatorQuad/0/0/0",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, reference_tile_png("radar_dbz"));
    }

    /// The legend without `parameter-name` is the default parameter's
    /// legend: the palette drawn, not the collection's under its label.
    #[tokio::test]
    async fn legend_without_parameter_name_is_the_default_parameter_legend() {
        let legend = "/collections/radar/styles/default/legend";
        let (status, _, unnamed) = fetch(&app(), legend).await;
        assert_eq!(status, StatusCode::OK);
        let (_, _, named) = fetch(&app(), &format!("{legend}?parameter-name=T")).await;
        let unnamed: Value = serde_json::from_slice(&unnamed).unwrap();
        let named: Value = serde_json::from_slice(&named).unwrap();
        assert_eq!(unnamed, named);
        assert_eq!(unnamed["parameter"], "T");
        assert_eq!(unnamed["unit"], "°C");
        assert_eq!(unnamed["stops"][0]["color"], "#000000", "grayscale");

        let png = format!("{legend}?f=png");
        let (status, _, unnamed) = fetch(&app(), &png).await;
        assert_eq!(status, StatusCode::OK);
        let (_, _, named) = fetch(&app(), &format!("{png}&parameter-name=T")).await;
        assert_eq!(unnamed, named);
    }
}

/// Run the zero-budget case in a fresh process: RENDER_MEMORY is process-wide,
/// and mutating its environment in the parallel test suite would race.
#[tokio::test]
async fn exhausted_memory_budget_rejects_uncached_tile() {
    const CHILD: &str = "MC_TILE_MEMORY_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "exhausted_memory_budget_rejects_uncached_tile",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("MC_RENDER_MEMORY_MB", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let (status, headers, body) = get_raw("/collections/radar/tiles/WebMercatorQuad/0/0/0").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    assert!(
        serde_json::from_slice::<Value>(&body).is_ok(),
        "structured error response"
    );
    assert_eq!(ds_executor::budget::RENDER_MEMORY.available(), 0);
    assert_eq!(ds_executor::budget::RENDER_MEMORY.rejected(), 1);
}

/// The Tiles routes of the shared OGC API root (#789), mounted at the root.
fn shared_router(state: api_tiles::AppState) -> axum::Router {
    use api_common::shared::BuildingBlock;
    api_tiles::TilesBlock::new(state)
        .routes()
        .layer(axum::Extension(api_common::Mount("")))
}

async fn get_raw_on(app: axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let resp = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

/// Shared-root map tiles (Tiles Table 8 `…/map/tiles`) are the per-API
/// service's tiles: same handler, renderer and cache, so the same bytes.
#[tokio::test]
async fn shared_root_map_tiles_match_the_per_api_service() {
    let state = build_state();
    for (per_api, shared) in [
        (
            "/collections/radar/tiles/WebMercatorQuad/1/0/1",
            "/collections/radar/map/tiles/WebMercatorQuad/1/0/1",
        ),
        (
            "/collections/radar/styles/grayscale/tiles/WebMercatorQuad/1/0/1",
            "/collections/radar/styles/grayscale/map/tiles/WebMercatorQuad/1/0/1",
        ),
    ] {
        let (status, headers, body) = get_raw_on(api_tiles::router(state.clone()), per_api).await;
        assert_eq!(status, StatusCode::OK, "{per_api}");
        let (shared_status, shared_headers, shared_body) =
            get_raw_on(shared_router(state.clone()), shared).await;
        assert_eq!(shared_status, StatusCode::OK, "{shared}");
        assert_eq!(body, shared_body, "{shared}");
        assert_eq!(headers["etag"], shared_headers["etag"]);
        assert_eq!(headers["content-type"], shared_headers["content-type"]);
    }
    // Vector tiles have their own path at the shared root.
    let (status, _, _) = get_raw_on(
        shared_router(state.clone()),
        "/collections/radar/map/tiles/WebMercatorQuad/0/0/0?f=mvt",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = get_raw_on(shared_router(state), "/collections/radar/tiles").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a raster collection has no vector tiles"
    );
}

/// #894: map tiles take the OGC API - Maps Background parameters, which Map
/// Tilesets `/req/tilesets/tiles-parameters` asks of the shared root's
/// `{map}/tiles` once Background is declared, and the per-API service's map
/// tiles take them too. Areas with no data take the `bgcolor` and
/// `transparent` a map gives them; the background keys the rendered cache;
/// a bad value is a JSON 400 naming the valid forms.
#[tokio::test]
async fn map_tiles_take_the_maps_background_parameters() {
    use ds_render::{encode_jpeg, encode_png};
    let solid = |pixel: [u8; 4]| pixel.repeat(256 * 256);
    let empty = build_empty_router();
    for (query, expected) in [
        ("", encode_png(&solid([0, 0, 0, 0]), 256, 256)),
        (
            "?transparent=false",
            encode_png(&solid([255, 255, 255, 255]), 256, 256),
        ),
        (
            "?bgcolor=0xFF0000",
            encode_png(&solid([255, 0, 0, 255]), 256, 256),
        ),
        (
            "?bgcolor=red&transparent=true",
            encode_png(&solid([255, 0, 0, 0]), 256, 256),
        ),
        (
            "?f=image/jpeg&bgcolor=navy",
            encode_jpeg(&solid([0, 0, 0x80, 255]), 256, 256, 85),
        ),
        // A tile never reaches past its CRS: the void parameters paint
        // nothing.
        (
            "?void-color=red&void-transparent=false",
            encode_png(&solid([0, 0, 0, 0]), 256, 256),
        ),
    ] {
        let uri = format!("/collections/empty/tiles/WebMercatorQuad/0/0/0{query}");
        let (status, headers, body) = get_raw_on(empty.clone(), &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(headers["x-cache"], "EMPTY", "{uri}");
        assert_eq!(body, expected.unwrap(), "{uri}");
    }

    for (shared, paths) in [
        (
            false,
            [
                "/collections/radar/tiles/WebMercatorQuad/1/0/1",
                "/collections/radar/styles/default/tiles/WorldCRS84Quad/1/0/1",
            ],
        ),
        (
            true,
            [
                "/collections/radar/map/tiles/WebMercatorQuad/1/0/1",
                "/collections/radar/styles/default/map/tiles/WorldCRS84Quad/1/0/1",
            ],
        ),
    ] {
        // A fresh rendered cache for each surface.
        let app = if shared {
            shared_router(build_state())
        } else {
            api_tiles::router(build_state())
        };
        for path in paths {
            let (status, headers, transparent) = get_raw_on(app.clone(), path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers["x-cache"], "MISS", "{path}");
            let opaque = format!("{path}?transparent=false&bgcolor=white");
            let (status, headers, body) = get_raw_on(app.clone(), &opaque).await;
            assert_eq!(status, StatusCode::OK, "{opaque}");
            assert_eq!(headers["x-cache"], "MISS", "{opaque}: shared an entry");
            // Every pixel is drawn and opaque: the same image, keyed apart.
            assert_eq!(body, transparent, "{opaque}");
            let (_, headers, _) = get_raw_on(app.clone(), &format!("{path}?bgcolor=white")).await;
            assert_eq!(headers["x-cache"], "HIT", "{path}");

            for (query, description) in [
                ("transparent=no", "transparent 'no' must be true or false"),
                (
                    "bgcolor=0xFFFF",
                    "bgcolor '0xFFFF' must be a hexadecimal colour 0xRRGGBB (or #RRGGBB) or a \
                     W3C web colour name, such as 0x336699, white or SteelBlue",
                ),
            ] {
                let uri = format!("{path}?{query}");
                let (status, _, body) = get_raw_on(app.clone(), &uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                let json: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(json["code"], "BadRequest", "{uri}");
                assert_eq!(json["description"], description, "{uri}");
            }
        }
    }
}

/// Styled map tilesets: one list per style, each tileset naming its style and
/// linking to its own resource; an unknown style is 404.
#[tokio::test]
async fn shared_root_lists_styled_map_tilesets() {
    let app = shared_router(build_state());
    let (status, _, body) =
        get_raw_on(app.clone(), "/collections/radar/styles/grayscale/map/tiles").await;
    assert_eq!(status, StatusCode::OK);
    let list: Value = serde_json::from_slice(&body).unwrap();
    for tileset in list["tilesets"].as_array().unwrap() {
        assert_eq!(tileset["style"]["id"], "grayscale");
        assert_eq!(tileset["dataType"], "map");
        let links = tileset["links"].as_array().unwrap();
        let own = links.iter().find(|l| l["rel"] == "self").unwrap()["href"]
            .as_str()
            .unwrap();
        assert!(own.starts_with("/collections/radar/styles/grayscale/map/tiles/"));
        let (status, _, _) = get_raw_on(app.clone(), own).await;
        assert_eq!(status, StatusCode::OK, "{own}");
        let item = links.iter().find(|l| l["rel"] == "item").unwrap()["href"]
            .as_str()
            .unwrap();
        assert!(item.starts_with(own) && item.ends_with("/{tileMatrix}/{tileRow}/{tileCol}"));
    }
    let (status, _, _) = get_raw_on(app, "/collections/radar/styles/nope/map/tiles").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Tiles Req 10 B / abstract test A.9: each tileset list entry links to its
/// full tileset resource at `…/tiles/{tileMatrixSetId}`, which resolves to
/// Req 8 metadata (tiling scheme, templated tile links).
#[tokio::test]
async fn tileset_list_entries_link_to_resolvable_tileset_resources() {
    let (status, list) = get("/collections/radar/tiles").await;
    assert_eq!(status, StatusCode::OK);
    let tilesets = list["tilesets"].as_array().unwrap();
    assert_eq!(
        tilesets.len(),
        api_tiles::tilematrixset::SUPPORTED_TILE_MATRIX_SETS.len()
    );
    for entry in tilesets {
        let tms_id = entry["tileMatrixSetURI"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let self_href = entry["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["rel"] == "self")
            .expect("tileset list entries need a self link")["href"]
            .as_str()
            .unwrap();
        // The fixture's base URL is empty and the router is not nested.
        let path = self_href.strip_prefix("/tiles").unwrap();
        assert_eq!(path, format!("/collections/radar/tiles/{tms_id}"));
        assert!(entry["title"].as_str().is_some_and(|t| t.contains("Radar")));
        let (status, tileset) = get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(tileset["dataType"], "map");
        assert_eq!(tileset["crs"], entry["crs"]);
        assert_eq!(tileset["tileMatrixSetURI"], entry["tileMatrixSetURI"]);
        let links = tileset["links"].as_array().unwrap();
        assert!(links
            .iter()
            .any(|l| l["rel"] == api_common::rel::TILING_SCHEME
                && l["href"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("/tileMatrixSets/{tms_id}"))));
        // Req 8 E–G; NOTE 2 forbids a {tileMatrixSetId} template variable.
        let item = links
            .iter()
            .find(|l| l["rel"] == "item")
            .expect("tileset needs a templated tile link");
        assert_eq!(item["templated"], true);
        let template = item["href"].as_str().unwrap();
        assert!(template.ends_with(&format!(
            "/collections/radar/tiles/{tms_id}/{{tileMatrix}}/{{tileRow}}/{{tileCol}}"
        )));
    }
    // One kind of tiles, one path: the vector path of a collection serving
    // both kinds (#793) is not a second address here.
    let (status, _) = get("/collections/radar/vector/tiles/WebMercatorQuad").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get("/collections/radar/tiles/NotATileMatrixSet").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get("/collections/nonexistent/tiles/WebMercatorQuad").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, api) = get("/api").await;
    let paths = api["paths"].as_object().unwrap();
    assert!(paths.contains_key("/tiles/collections/radar/tiles/{tileMatrixSetId}"));
    assert!(paths.contains_key(
        "/tiles/collections/radar/styles/{styleId}/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}"
    ));
}

/// Tiles Req 13 (geodata-tilesets): the collection names its tileset list
/// with the registered relation for the kind of tiles it holds.
#[tokio::test]
async fn raster_collection_advertises_the_registered_map_tilesets_relation() {
    let (_, json) = get("/collections/radar").await;
    let links = json["links"].as_array().unwrap();
    let map = links
        .iter()
        .find(|l| l["rel"] == api_common::rel::TILESETS_MAP)
        .expect("raster collection must advertise tilesets-map");
    assert!(map["href"]
        .as_str()
        .unwrap()
        .ends_with("/tiles/collections/radar/tiles"));
    assert!(!links
        .iter()
        .any(|l| l["rel"] == api_common::rel::TILESETS_VECTOR));
    let (_, landing) = get("/").await;
    let landing = landing["links"].as_array().unwrap();
    let href = |rel: &str| {
        landing
            .iter()
            .find(|l| l["rel"] == rel)
            .map(|l| l["href"].clone())
    };
    assert!(href(api_common::rel::TILING_SCHEMES).is_some());
    assert_eq!(href("tiling-schemes"), None, "only the registered relation");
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

// ---------------------------------------------------------------------------
// Per-parameter time axes (#819)
// ---------------------------------------------------------------------------

mod per_parameter_times {
    use super::*;
    use chrono::{DateTime, Utc};

    const T0: &str = "2026-09-25T19:00:00Z";
    const T1: &str = "2026-09-25T19:10:00Z";
    const T2: &str = "2026-09-25T19:20:00Z";

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// Two parameters on different time axes, as in a satellite collection:
    /// `a` has three scans; `b`, a product that lands later, only the first
    /// two. The collection's times are the union. Records every render's
    /// `(parameter, time)`.
    /// One render's `(parameter, time)`.
    type Render = (Option<String>, Option<DateTime<Utc>>);

    #[derive(Default)]
    struct Engine {
        renders: std::sync::Mutex<Vec<Render>>,
    }

    fn times(parameter: Option<&str>) -> Vec<DateTime<Utc>> {
        match parameter {
            Some("b") => vec![t(T0), t(T1)],
            _ => vec![t(T0), t(T1), t(T2)],
        }
    }

    impl MapEngine for Engine {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            self.renders
                .lock()
                .unwrap()
                .push((parameter.map(str::to_string), time));
            Ok(RasterTile {
                width,
                height,
                values: vec![Some(0.5); (width * height) as usize].into(),
            })
        }

        fn raster_info(&self) -> RasterInfo {
            let parameter = |name: &str| ds_core::map_engine::ParameterInfo {
                name: name.to_string(),
                title: format!("Parameter {name}"),
                unit: "K".into(),
            };
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some([-180.0, -90.0, 180.0, 90.0]),
                times: times(None),
                parameter: "a".into(),
                unit: "K".into(),
                parameters: vec![parameter("a"), parameter("b")],
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }

        fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
            Some(times(Some(parameter)).into())
        }

        fn resolve_parameter_time(
            &self,
            parameter: Option<&str>,
            time: Option<DateTime<Utc>>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Option<DateTime<Utc>> {
            let times = times(parameter);
            match time {
                Some(time) => times.into_iter().rev().find(|&ts| ts <= time),
                None => times.last().copied(),
            }
        }
    }

    /// A map tile of parameter `p`, tile column `n` (0 or 1), at `time` if given.
    #[allow(non_snake_case)]
    fn URI(p: &str, n: u32, time: Option<&str>) -> String {
        let time = time.map(|t| format!("&datetime={t}")).unwrap_or_default();
        format!("/collections/radar/tiles/WebMercatorQuad/1/0/{n}?parameter-name={p}{time}")
    }

    async fn status(app: &axum::Router, uri: &str) -> StatusCode {
        app.clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    /// A datetime the parameter has nothing for yet resolves to `None` (a
    /// satellite product before its first scan): the response is revalidated
    /// rather than pinned `immutable` for a day. A resolved one stays pinned.
    #[tokio::test]
    async fn unresolved_datetime_is_not_immutable() {
        let app = build_router_with_engine(Arc::new(Engine::default()));
        let cache_control = |uri: String| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                resp.headers()["cache-control"]
                    .to_str()
                    .unwrap()
                    .to_string()
            }
        };
        let cc = cache_control(URI("a", 0, Some(T1))).await;
        assert!(cc.contains("immutable"), "{cc}");
        let cc = cache_control(URI("a", 0, Some("2026-09-25T18:50:00Z"))).await;
        assert!(
            cc.contains("must-revalidate") && !cc.contains("immutable"),
            "{cc}"
        );
    }

    /// A time on the collection's union axis but not on the parameter's own
    /// is a snap, so never `immutable` (#1415), and shares the step's tile
    /// without taking its header.
    #[tokio::test]
    async fn a_time_only_another_parameter_has_is_not_immutable() {
        const IMMUTABLE: &str = "public, max-age=86400, immutable";
        const SHORT: &str = "public, max-age=60, must-revalidate";
        let app = build_router_with_engine(Arc::new(Engine::default()));
        for (parameter, time, drawn, expected, x_cache) in [
            ("a", T2, T2, IMMUTABLE, "MISS"),
            // T2 is `a`'s: `b` draws T1, and renders it here.
            ("b", T2, T1, SHORT, "MISS"),
            ("b", T1, T1, IMMUTABLE, "HIT"),
            ("b", T2, T1, SHORT, "HIT"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(URI(parameter, 0, Some(time)))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let what = format!("{parameter} at {time}");
            assert_eq!(resp.headers()["ogcapi-datetime"], drawn, "{what}");
            assert_eq!(resp.headers()["cache-control"], expected, "{what}");
            assert_eq!(resp.headers()["x-cache"], x_cache, "{what}");
        }
    }

    /// An omitted `datetime` renders the requested parameter's latest time,
    /// and a time it lacks snaps on its own axis before the cache key is
    /// built — so the snapped request hits what the default one cached.
    #[tokio::test]
    async fn datetime_resolves_per_parameter() {
        let engine = Arc::new(Engine::default());
        let app = build_router_with_engine(engine.clone());
        let renders = |engine: &Engine| engine.renders.lock().unwrap().clone();
        let last = |engine: &Engine| renders(engine).last().cloned().unwrap();

        assert_eq!(status(&app, &URI("b", 0, None)).await, StatusCode::OK);
        assert_eq!(last(&engine), (Some("b".into()), Some(t(T1))));
        assert_eq!(status(&app, &URI("a", 0, None)).await, StatusCode::OK);
        assert_eq!(last(&engine), (Some("a".into()), Some(t(T2))));

        // T2 exists for `a` only: `b` resolves to T1, already cached above.
        let rendered = renders(&engine).len();
        assert_eq!(status(&app, &URI("b", 0, Some(T2))).await, StatusCode::OK);
        assert_eq!(renders(&engine).len(), rendered);
        // Elsewhere, the same request renders `b` at T1.
        assert_eq!(status(&app, &URI("b", 1, Some(T2))).await, StatusCode::OK);
        assert!(renders(&engine).len() > rendered);
        assert_eq!(last(&engine), (Some("b".into()), Some(t(T1))));
    }

    /// Each parameter advertises its own time axis next to the collection's
    /// union (#279), so a client knows `b` ends a timestep earlier.
    #[tokio::test]
    async fn parameters_advertise_their_own_time_axis() {
        let app = build_router_with_engine(Arc::new(Engine::default()));
        let (status, json) = get_on(app, "/collections/radar").await;
        assert_eq!(status, StatusCode::OK);
        let rfc3339 = |s: &str| t(s).to_rfc3339();
        let interval =
            |p: &str| json["parameter_names"][p]["extent"]["temporal"]["interval"].clone();
        assert_eq!(
            json["extent"]["temporal"]["interval"],
            serde_json::json!([[rfc3339(T0), rfc3339(T2)]])
        );
        assert_eq!(
            interval("a"),
            serde_json::json!([[rfc3339(T0), rfc3339(T2)]])
        );
        assert_eq!(
            interval("b"),
            serde_json::json!([[rfc3339(T0), rfc3339(T1)]])
        );
    }
}

// --- RGB composites (#819) --------------------------------------------------

mod composites {
    use super::*;
    use chrono::{DateTime, Utc};
    use ds_core::map_engine::{select_common_time, CompositeChannel, CompositeDef};
    use ds_render::{CompositeSpec, ImageFormat};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    const T0: &str = "2026-09-25T19:00:00Z";
    const T1: &str = "2026-09-25T19:10:00Z";
    const T2: &str = "2026-09-25T19:20:00Z";
    const RGB: &str = "rgb";

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// Red `a - b` over -10..40, green `b` over 0..100, blue `a` inverted
    /// over 100..0.
    fn rgb() -> CompositeDef {
        let channel = |parameter: &str, minus: Option<&str>, min, max| CompositeChannel {
            parameter: parameter.into(),
            minus: minus.map(String::from),
            min,
            max,
            gamma: 1.0,
        };
        CompositeDef {
            name: RGB.into(),
            title: "A and B".into(),
            channels: [
                channel("a", Some("b"), -10.0, 40.0),
                channel("b", None, 0.0, 100.0),
                channel("a", None, 100.0, 0.0),
            ],
        }
    }

    /// One band's tile: 50 (`a`) or 20 (`b`) plus the scan's ten-minute
    /// step, so each scan draws its own pixels.
    fn band(parameter: &str, time: DateTime<Utc>, w: u32, h: u32) -> RasterTile {
        let step = ((time - t(T0)).num_minutes() / 10) as f64;
        let value = if parameter == "a" { 50.0 } else { 20.0 } + step;
        RasterTile {
            width: w,
            height: h,
            values: vec![Some(value); (w * h) as usize].into(),
        }
    }

    /// One `get_raster_tiles` call: its bands and time.
    type Call = (Vec<String>, Option<DateTime<Utc>>);

    /// Two bands on their own time axes, like a satellite collection, and
    /// one composite over both. The axes can change under a running router.
    struct Engine {
        axes: Mutex<BTreeMap<&'static str, Vec<DateTime<Utc>>>>,
        calls: Mutex<Vec<Call>>,
    }

    impl Engine {
        fn new(a: &[&str], b: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                axes: Mutex::new(BTreeMap::from([
                    ("a", a.iter().map(|s| t(s)).collect()),
                    ("b", b.iter().map(|s| t(s)).collect()),
                ])),
                calls: Mutex::default(),
            })
        }

        fn add_scan(&self, band: &'static str, time: &str) {
            let mut axes = self.axes.lock().unwrap();
            let axis = axes.get_mut(band).unwrap();
            axis.push(t(time));
            axis.sort();
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        fn axis(&self, band: &str) -> Vec<DateTime<Utc>> {
            self.axes.lock().unwrap()[band].clone()
        }
    }

    impl MapEngine for Engine {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let parameter = parameter.unwrap_or("a");
            if parameter == RGB {
                return Err(DataServerError::InvalidParameter("not a band".into()));
            }
            let time = time.unwrap_or_else(|| *self.axis(parameter).last().unwrap());
            Ok(band(parameter, time, width, height))
        }

        fn get_raster_tiles(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            parameters: &[&str],
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<Vec<RasterTile>, DataServerError> {
            self.calls
                .lock()
                .unwrap()
                .push((parameters.iter().map(|p| p.to_string()).collect(), time));
            let time = time.expect("a composite renders the time it was keyed on");
            Ok(parameters
                .iter()
                .map(|p| band(p, time, width, height))
                .collect())
        }

        fn raster_info(&self) -> RasterInfo {
            let parameter = |name: &str| ds_core::map_engine::ParameterInfo {
                name: name.to_string(),
                title: format!("Band {name}"),
                unit: "K".into(),
            };
            let mut times: Vec<DateTime<Utc>> = self
                .axes
                .lock()
                .unwrap()
                .values()
                .flatten()
                .copied()
                .collect();
            times.sort();
            times.dedup();
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some([-180.0, -85.0, 180.0, 85.0]),
                times,
                parameter: "a".into(),
                unit: "K".into(),
                parameters: vec![parameter("a"), parameter("b")],
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }

        fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
            if parameter == RGB {
                let b = self.axis("b");
                let shared: Vec<DateTime<Utc>> = self
                    .axis("a")
                    .into_iter()
                    .filter(|t| b.contains(t))
                    .collect();
                return Some(shared.into());
            }
            Some(self.axis(parameter).into())
        }

        fn resolve_parameter_time(
            &self,
            parameter: Option<&str>,
            time: Option<DateTime<Utc>>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Option<DateTime<Utc>> {
            let parameter = parameter.unwrap_or("a");
            if parameter == RGB {
                let (a, b) = (self.axis("a"), self.axis("b"));
                return select_common_time(&[&a, &b], time);
            }
            select_common_time(&[&self.axis(parameter)], time)
        }

        fn composites(&self) -> Arc<[CompositeDef]> {
            Arc::from([rgb()])
        }
    }

    struct Reply {
        status: StatusCode,
        x_cache: String,
        cache_control: String,
        body: bytes::Bytes,
    }

    async fn fetch(app: &axum::Router, uri: &str) -> Reply {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default()
        };
        let (x_cache, cache_control) = (header("x-cache"), header("cache-control"));
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            x_cache,
            cache_control,
            body,
        }
    }

    fn json(reply: &Reply) -> Value {
        serde_json::from_slice(&reply.body).unwrap()
    }

    /// The composite's expected image at `time`: its bands composed.
    fn expected_png(w: u32, h: u32, time: &str) -> Vec<u8> {
        let tiles = vec![band("a", t(time), w, h), band("b", t(time), w, h)];
        ds_render::render_composite_tiles(
            &tiles,
            &CompositeSpec::from(&rgb()),
            ImageFormat::Png,
            None,
        )
        .unwrap()
        .unwrap()
    }

    /// A Tiles router over `engine` as collection `radar`, with a `default`
    /// and an `alt` style.
    fn router(engine: Arc<Engine>) -> axum::Router {
        let engine: Arc<dyn MapEngine> = engine;
        let styles = HashMap::from([(
            "radar".to_string(),
            HashMap::from([
                (
                    "default".to_string(),
                    palette_style("default", "viridis", None),
                ),
                ("alt".to_string(), palette_style("alt", "radar_dbz", None)),
            ]),
        )]);
        let config = CollectionConfig {
            id: "radar".to_string(),
            title: "Satellite".to_string(),
            description: "Two bands and an RGB composite".to_string(),
            data_path: None,
            apis: vec!["tiles".to_string()],
            engine_type: "satellite".to_string(),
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
        };
        let state = Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: HashMap::from([("radar".to_string(), engine)]),
            collections: HashMap::from([("radar".to_string(), config)]),
            discovery: Default::default(),
            styles,
            feature_engines: HashMap::new(),
            feature_collections: HashMap::new(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(16)),
            vector_tile_cache: Arc::new(VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }));
        api_tiles::router(state)
    }

    fn tile_uri(extra: &str) -> String {
        format!("/collections/radar/tiles/WebMercatorQuad/1/0/1?parameter-name=rgb{extra}")
    }

    /// Composing the bands is `colorize`, as a colormap's colouring is.
    #[tokio::test]
    async fn a_composite_reports_the_phases_of_a_parameter() {
        let app = router(Engine::new(&[T0], &[T0]));
        let request = Request::builder()
            .uri(tile_uri(""))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let timing = response
            .extensions()
            .get::<ds_executor::RenderTiming>()
            .unwrap();
        let ran: Vec<_> = timing.phases.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(ran, ["queue", "engine", "colorize", "palette", "encode"]);
        assert_eq!(timing.phases.image.unwrap().format, "png8");
        assert_eq!(timing.phases.view_tiles, None);
    }

    /// `parameter-name=<composite>` renders the bands composed at the time
    /// they share (T1, not `a`'s newer T2), and caches on it: a newer scan
    /// of one band leaves the tile alone (#507).
    #[tokio::test]
    async fn tile_renders_the_composite_at_the_shared_time() {
        let engine = Engine::new(&[T0, T1, T2], &[T0, T1]);
        let app = router(engine.clone());
        let first = fetch(&app, &tile_uri("")).await;
        assert_eq!(first.status, StatusCode::OK);
        assert_eq!(first.x_cache, "MISS");
        assert_eq!(first.body, expected_png(256, 256, T1));
        assert_eq!(
            engine.calls(),
            [(vec!["a".to_string(), "b".to_string()], Some(t(T1)))]
        );

        engine.add_scan("a", "2026-09-25T19:30:00Z");
        assert_eq!(fetch(&app, &tile_uri("")).await.x_cache, "HIT");
        let pinned = fetch(&app, &tile_uri(&format!("&datetime={T2}"))).await;
        assert_eq!(pinned.x_cache, "HIT");
        assert_eq!(engine.calls().len(), 1);

        engine.add_scan("b", T2);
        let moved = fetch(&app, &tile_uri("")).await;
        assert_eq!(moved.x_cache, "MISS");
        assert_eq!(moved.body, expected_png(256, 256, T2));
    }

    /// A composite is `immutable` only at a scan every band has (#1415): `a`'s
    /// newer T2 is a snap to the shared T1, and shares T1's tile.
    #[tokio::test]
    async fn only_a_scan_every_band_has_is_immutable() {
        const IMMUTABLE: &str = "public, max-age=86400, immutable";
        const SHORT: &str = "public, max-age=60, must-revalidate";
        let engine = Engine::new(&[T0, T1, T2], &[T0, T1]);
        let app = router(engine.clone());
        for (time, x_cache, expected) in [
            (T2, "MISS", SHORT),
            (T1, "HIT", IMMUTABLE),
            ("2026-09-25T19:15:00Z", "HIT", SHORT),
        ] {
            let reply = fetch(&app, &tile_uri(&format!("&datetime={time}"))).await;
            assert_eq!(reply.status, StatusCode::OK, "{time}");
            assert_eq!(reply.x_cache, x_cache, "{time}");
            assert_eq!(reply.cache_control, expected, "{time}");
        }
        assert_eq!(engine.calls().len(), 1);
        assert_eq!(engine.calls()[0].1, Some(t(T1)));
    }

    /// Bands that share no scan give an empty tile without an engine call.
    #[tokio::test]
    async fn no_shared_scan_is_an_empty_tile() {
        let engine = Engine::new(&[T0], &[T1]);
        let app = router(engine.clone());
        let reply = fetch(&app, &tile_uri(&format!("&datetime={T1}"))).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.x_cache, "EMPTY");
        assert!(engine.calls().is_empty());
    }

    /// Only the `default` style renders a composite; unknown names list
    /// the composite with the parameters.
    #[tokio::test]
    async fn composites_have_only_the_default_style() {
        let app = router(Engine::new(&[T0, T1], &[T0, T1]));
        let styled = fetch(
            &app,
            "/collections/radar/styles/alt/tiles/WebMercatorQuad/1/0/1?parameter-name=rgb",
        )
        .await;
        assert_eq!(styled.status, StatusCode::NOT_FOUND);
        let named_default = fetch(
            &app,
            "/collections/radar/styles/default/tiles/WebMercatorQuad/1/0/1?parameter-name=rgb",
        )
        .await;
        assert_eq!(named_default.status, StatusCode::OK);

        let unknown = fetch(
            &app,
            "/collections/radar/tiles/WebMercatorQuad/1/0/1?parameter-name=nope",
        )
        .await;
        assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
        assert!(json(&unknown)["description"]
            .as_str()
            .unwrap()
            .contains("Available: a, b, rgb"));
    }

    /// The collection lists the composite among `parameter_names`, and its
    /// legend is the channel list.
    #[tokio::test]
    async fn collection_and_legend_describe_the_composite() {
        let app = router(Engine::new(&[T0, T1, T2], &[T0, T1]));
        let collection = json(&fetch(&app, "/collections/radar").await);
        let composite = &collection["parameter_names"]["rgb"];
        assert_eq!(composite["observedProperty"]["label"]["en"], "A and B");
        assert!(composite.get("unit").is_none());
        assert_eq!(
            composite["extent"]["temporal"]["interval"],
            serde_json::json!([[t(T0).to_rfc3339(), t(T1).to_rfc3339()]])
        );

        let reply = fetch(
            &app,
            "/collections/radar/styles/default/legend?parameter-name=rgb",
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let legend = json(&reply);
        assert_eq!(legend["style"], "default");
        assert_eq!(legend["parameter"], "rgb");
        assert_eq!(legend["channels"][1]["label"], "b");
        assert_eq!(legend["channels"][2]["min"], 100.0);

        let png = fetch(
            &app,
            "/collections/radar/styles/default/legend?parameter-name=rgb&f=png",
        )
        .await;
        assert_eq!(png.status, StatusCode::OK);
        let expected = ds_render::render_composite_legend(
            &CompositeSpec::from(&rgb()),
            &[Some("K"), Some("K")],
            ds_render::LEGEND_DEFAULT_WIDTH,
            ds_render::LEGEND_DEFAULT_HEIGHT,
            ImageFormat::Png,
        )
        .unwrap();
        assert_eq!(png.body, expected);
        let other = fetch(
            &app,
            "/collections/radar/styles/alt/legend?parameter-name=rgb",
        )
        .await;
        assert_eq!(other.status, StatusCode::NOT_FOUND);
    }
}

// ---------------------------------------------------------------------------
// `quality` parameter and `[wms] webp_quality`
// ---------------------------------------------------------------------------

mod quality {
    use super::*;

    /// The first RIFF chunk of a WebP body: `VP8L` is lossless.
    fn webp_chunk(body: &[u8]) -> &[u8] {
        assert_eq!(&body[..4], b"RIFF", "not a WebP body");
        &body[12..16]
    }

    const TILE: &str =
        "/collections/radar/tiles/WebMercatorQuad/3/2/4?datetime=2024-01-01T00:00:00Z";

    async fn fetch(app: &axum::Router, uri: &str) -> (StatusCode, String, Vec<u8>) {
        let (status, headers, body) = get_raw_on(app.clone(), uri).await;
        let x_cache = headers
            .get("x-cache")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        (status, x_cache, body)
    }

    #[tokio::test]
    async fn lossy_and_lossless_webp_tiles_never_alias_in_the_cache() {
        let app = build_router();
        let (status, x_cache, lossless) = fetch(&app, &format!("{TILE}&f=image/webp")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(x_cache, "MISS");
        assert_eq!(webp_chunk(&lossless), b"VP8L", "default is lossless");

        let (status, x_cache, lossy) =
            fetch(&app, &format!("{TILE}&f=image/webp&quality=75")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(x_cache, "MISS", "a lossless entry must not serve lossy");
        assert_ne!(webp_chunk(&lossy), b"VP8L");

        let (_, x_cache, explicit) = fetch(&app, &format!("{TILE}&f=image/webp&quality=100")).await;
        assert_eq!(x_cache, "HIT", "100 is the lossless request");
        assert_eq!(explicit, lossless);
        let (_, x_cache, again) = fetch(&app, &format!("{TILE}&f=image/webp&quality=75")).await;
        assert_eq!(x_cache, "HIT");
        assert_eq!(again, lossy);
    }

    #[tokio::test]
    async fn collection_webp_quality_is_the_default_and_quality_overrides_it() {
        let wms: ds_core::config::WmsConfig =
            serde_json::from_value(serde_json::json!({ "webp_quality": 60 })).unwrap();
        let state = build_state_with_wms(Some(wms));
        for (app, tile) in [
            (api_tiles::router(state.clone()), TILE.to_string()),
            // The shared root's map-tile route takes the same default.
            (
                shared_router(state.clone()),
                TILE.replace("/tiles/", "/map/tiles/"),
            ),
        ] {
            let (status, _, default) = fetch(&app, &format!("{tile}&f=image/webp")).await;
            assert_eq!(status, StatusCode::OK, "{tile}");
            assert_ne!(
                webp_chunk(&default),
                b"VP8L",
                "{tile}: collection default is lossy"
            );
            let (_, x_cache, _) = fetch(&app, &format!("{tile}&f=image/webp&quality=60")).await;
            assert_eq!(x_cache, "HIT", "{tile}: the default is quality 60");
            let (_, _, lossless) = fetch(&app, &format!("{tile}&f=image/webp&quality=100")).await;
            assert_eq!(
                webp_chunk(&lossless),
                b"VP8L",
                "{tile}: explicit 100 is lossless"
            );
        }
    }

    #[tokio::test]
    async fn bad_quality_is_400() {
        let app = build_router();
        for (query, description) in [
            (
                "&f=image/webp&quality=0",
                "quality '0' must be an integer from 1 to 100",
            ),
            (
                "&f=image/jpeg&quality=200",
                "quality '200' must be an integer from 1 to 100",
            ),
            (
                "&f=image/png&quality=80",
                "quality applies only to image/jpeg and image/webp, not image/png",
            ),
        ] {
            let (status, _, body) = fetch(&app, &format!("{TILE}{query}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["description"], description, "{query}");
        }
        // The styled route validates the same way.
        let (status, _, _) = fetch(
            &app,
            "/collections/radar/styles/grayscale/tiles/WebMercatorQuad/0/0/0?quality=9",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Raster tile routes declare `quality` (repo rule: every new parameter
    /// updates `api_definition()`), and the component is the one Maps uses.
    #[tokio::test]
    async fn quality_is_in_the_api_definition() {
        let (_, api) = get("/api").await;
        let quality_ref = serde_json::json!({"$ref": "#/components/parameters/quality"});
        for path in [
            "/tiles/collections/radar/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}",
            "/tiles/collections/radar/styles/{styleId}/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}",
        ] {
            let parameters = api["paths"][path]["get"]["parameters"]
                .as_array()
                .unwrap_or_else(|| panic!("{path} missing"));
            assert!(parameters.contains(&quality_ref), "{path}");
        }
        assert_eq!(
            api["components"]["parameters"]["quality"],
            api_common::quality_parameter(ds_render::DEFAULT_JPEG_QUALITY)
        );
    }
}

/// Map tile parameters (#946): OGC API - Tiles DateTime (`datetime`
/// instants and intervals, `subset=datetime(…)`) and the OGC API - Maps
/// Scaling parameters Map Tilesets requires on map tiles (`width`, `height`,
/// `scale-denominator`), on the per-API and the shared-root routes alike.
mod map_tile_parameters {
    use super::*;
    use chrono::{DateTime, Utc};

    const T0: &str = "2026-09-25T18:00:00Z";
    const T1: &str = "2026-09-25T19:00:00Z";
    const T2: &str = "2026-09-25T20:00:00Z";

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// One render's `(time, width, height, bbox)`.
    type Render = (Option<DateTime<Utc>>, u32, u32, [f64; 4]);

    /// Hourly time steps T0, T1, T2; an instant snaps to the last step at
    /// or before it, the first before them all, as the radar engines do.
    /// Records every render; `empty` renders all-nodata.
    #[derive(Default)]
    struct Engine {
        renders: std::sync::Mutex<Vec<Render>>,
        empty: bool,
    }

    impl MapEngine for Engine {
        fn get_raster_tile(
            &self,
            bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            self.renders
                .lock()
                .unwrap()
                .push((time, width, height, bbox));
            let value = if self.empty { None } else { Some(0.5) };
            Ok(RasterTile {
                width,
                height,
                values: vec![value; (width * height) as usize].into(),
            })
        }

        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some([-180.0, -90.0, 180.0, 90.0]),
                times: vec![t(T0), t(T1), t(T2)],
                parameter: "t".into(),
                unit: "K".into(),
                parameters: Vec::new(),
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }

        fn resolve_parameter_time(
            &self,
            _parameter: Option<&str>,
            time: Option<DateTime<Utc>>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Option<DateTime<Utc>> {
            let times = self.raster_info().times;
            match time {
                Some(time) => times
                    .iter()
                    .rev()
                    .find(|ts| **ts <= time)
                    .or(times.first())
                    .copied(),
                None => times.last().copied(),
            }
        }
    }

    fn state(engine: Arc<Engine>) -> api_tiles::AppState {
        let state = build_state();
        let mut tiles = (**state.load()).clone();
        tiles.map_engines.insert("radar".into(), engine);
        Arc::new(ArcSwap::from_pointee(tiles))
    }

    /// The per-API and the shared-root router over one engine, with the
    /// map tile path prefix each serves (the default and a named style).
    fn surfaces(engine: Arc<Engine>) -> Vec<(axum::Router, &'static str)> {
        let state = state(engine);
        vec![
            (
                api_tiles::router(state.clone()),
                "/collections/radar/tiles/WebMercatorQuad",
            ),
            (
                api_tiles::router(state.clone()),
                "/collections/radar/styles/grayscale/tiles/WebMercatorQuad",
            ),
            (
                super::shared_router(state.clone()),
                "/collections/radar/map/tiles/WebMercatorQuad",
            ),
            (
                super::shared_router(state),
                "/collections/radar/styles/grayscale/map/tiles/WebMercatorQuad",
            ),
        ]
    }

    /// GET `uri`, its double quotes percent-encoded as a client sends them.
    async fn fetch(app: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        super::get_raw_on(app.clone(), &uri.replace('"', "%22")).await
    }

    fn header<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).map(|v| v.to_str().unwrap())
    }

    fn last_render(engine: &Engine) -> Render {
        *engine.renders.lock().unwrap().last().unwrap()
    }

    fn render_count(engine: &Engine) -> usize {
        engine.renders.lock().unwrap().len()
    }

    const IMMUTABLE: &str = "public, max-age=86400, immutable";
    const SHORT: &str = "public, max-age=60, must-revalidate";

    /// Width and height from a PNG's IHDR chunk.
    fn png_size(bytes: &[u8]) -> (u32, u32) {
        assert_eq!(&bytes[1..4], b"PNG");
        let be = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        (be(16), be(20))
    }

    /// `/req/collections/rc-datetime-definition` B–D on map tiles: an
    /// interval renders the latest time step inside it, reported in
    /// `OGCAPI-datetime` (`/rec/datetime/actual-datetime`), and is not pinned
    /// `immutable`: new data may land inside it.
    #[tokio::test]
    async fn datetime_interval_renders_its_latest_time_step() {
        for (query, expected) in [
            (format!("{T0}/{T1}"), T1),
            (format!("../{T1}"), T1),
            (format!("/{T1}"), T1),
            (format!("{T1}/.."), T2),
            (format!("{T0}/"), T2),
            ("2026-09-25T18:30:00Z/2026-09-25T19:30:00Z".to_string(), T1),
        ] {
            let engine = Arc::new(Engine::default());
            for (app, prefix) in surfaces(engine.clone()) {
                let uri = format!("{prefix}/1/0/1?datetime={query}");
                let (status, headers, _) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(header(&headers, "ogcapi-datetime"), Some(expected), "{uri}");
                let cache_control = header(&headers, "cache-control").unwrap();
                assert!(
                    !cache_control.contains("immutable"),
                    "{uri}: {cache_control}"
                );
            }
            assert_eq!(last_render(&engine).0, Some(t(expected)), "{query}");
        }
    }

    /// An instant still snaps to the last step at or before it
    /// (`/per/datetime/closest`) and reports the step rendered. Only an
    /// instant on the axis keeps the `immutable` pin (#1415): a landing frame
    /// would change what this URL draws.
    #[tokio::test]
    async fn datetime_instant_snaps_as_before() {
        let engine = Arc::new(Engine::default());
        for (app, prefix) in surfaces(engine.clone()) {
            let uri = format!("{prefix}/1/0/1?datetime=2026-09-25T19:40:00Z");
            let (status, headers, _) = fetch(&app, &uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(header(&headers, "ogcapi-datetime"), Some(T1), "{uri}");
            assert_eq!(header(&headers, "cache-control"), Some(SHORT), "{uri}");
        }
        assert_eq!(last_render(&engine).0, Some(t(T1)));
        // Without a time, the latest step, reported too.
        let engine = Arc::new(Engine::default());
        for (app, prefix) in surfaces(engine.clone()) {
            let (status, headers, _) = fetch(&app, &format!("{prefix}/1/0/1")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(header(&headers, "ogcapi-datetime"), Some(T2));
        }
    }

    /// `/req/datetime/axis`: `subset=datetime(…)` selects the time as
    /// `datetime` does, repeated or not, with partial values and `*`.
    #[tokio::test]
    async fn subset_datetime_selects_the_time() {
        for (subset, expected, immutable) in [
            (format!(r#"datetime("{T1}")"#), T1, true),
            (r#"datetime("2026-09-25T19:59:00Z")"#.to_string(), T1, false),
            (format!(r#"datetime("{T0}":"{T1}")"#), T1, false),
            (format!(r#"datetime(*:"{T1}")"#), T1, false),
            (format!(r#"datetime("{T0}":*)"#), T2, false),
            ("datetime(*)".to_string(), T2, false),
            (r#"datetime("2026-09-25T18Z")"#.to_string(), T0, false),
            (r#"datetime("2026-09-25")"#.to_string(), T2, false),
        ] {
            let engine = Arc::new(Engine::default());
            for (app, prefix) in surfaces(engine.clone()) {
                let uri = format!("{prefix}/1/0/1?subset={subset}");
                let (status, headers, _) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(header(&headers, "ogcapi-datetime"), Some(expected), "{uri}");
                let pinned = header(&headers, "cache-control")
                    .unwrap()
                    .contains("immutable");
                assert_eq!(pinned, immutable, "{uri}");
            }
            assert_eq!(last_render(&engine).0, Some(t(expected)), "{subset}");
        }
    }

    /// `immutable` only for an instant the engine draws exactly (#1415), on
    /// every map tile route. A snapped one means another frame later: past the
    /// newest step once the next lands, before the oldest as the window
    /// slides, between two once one lands in the gap. An interval is never
    /// exact, even closed, since a step can land inside it. The snapping
    /// itself stands, and `OGCAPI-datetime` names the step drawn.
    #[tokio::test]
    async fn only_an_instant_drawn_exactly_is_immutable() {
        for (query, drawn, expected) in [
            // On the axis, however it is written.
            (format!("datetime={T2}"), T2, IMMUTABLE),
            (
                "datetime=2026-09-25T22:00:00%2B02:00".to_string(),
                T2,
                IMMUTABLE,
            ),
            ("datetime=2026-09-25T20:00:00".to_string(), T2, IMMUTABLE),
            ("datetime=2026-09-25T20:00".to_string(), T2, IMMUTABLE),
            (format!(r#"subset=datetime("{T1}")"#), T1, IMMUTABLE),
            // Past the newest step, before the oldest, between two.
            ("datetime=2026-09-25T20:05:00Z".to_string(), T2, SHORT),
            ("datetime=2026-09-24T18:00:00Z".to_string(), T0, SHORT),
            ("datetime=2026-09-25T18:30:00Z".to_string(), T0, SHORT),
            (
                r#"subset=datetime("2026-09-25T18:30:00Z")"#.to_string(),
                T0,
                SHORT,
            ),
            // It reads like a step, in another offset: 18:00Z is T0, but this
            // is 17:00Z, before the oldest.
            (
                "datetime=2026-09-25T18:00:00%2B01:00".to_string(),
                T0,
                SHORT,
            ),
            // Closed intervals, the first with its end past the newest step.
            (format!("datetime={T1}/2026-09-25T20:05:00Z"), T2, SHORT),
            (
                format!(r#"subset=datetime("{T1}":"2026-09-25T20:05:00Z")"#),
                T2,
                SHORT,
            ),
            (format!("datetime={T1}/{T1}"), T1, SHORT),
            (r#"subset=datetime("2026-09-25")"#.to_string(), T2, SHORT),
            // Open intervals and `*`.
            (format!("datetime={T1}/.."), T2, SHORT),
            ("subset=datetime(*)".to_string(), T2, SHORT),
        ] {
            for (app, prefix) in surfaces(Arc::new(Engine::default())) {
                let uri = format!("{prefix}/1/0/1?{query}");
                let (status, headers, _) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(header(&headers, "ogcapi-datetime"), Some(drawn), "{uri}");
                assert_eq!(header(&headers, "cache-control"), Some(expected), "{uri}");
            }
        }
        // No time at all.
        for (app, prefix) in surfaces(Arc::new(Engine::default())) {
            let (_, headers, _) = fetch(&app, &format!("{prefix}/1/0/1")).await;
            assert_eq!(header(&headers, "cache-control"), Some(SHORT), "{prefix}");
        }
    }

    /// GET `uri` with `If-None-Match: etag`.
    async fn revalidate(app: &axum::Router, uri: &str, etag: &str) -> axum::http::Response<Body> {
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("if-none-match", etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// A snapped and an exact request for one step share its cached tile
    /// (#507), never its header (#1415): each gets its own, in either order,
    /// on the render, on a hit, and on a 304 from a hit or from a render.
    #[tokio::test]
    async fn the_header_is_the_requests_not_the_cached_tiles() {
        const TILE: &str = "/collections/radar/tiles/WebMercatorQuad/1/0/1";
        let exact = format!("{TILE}?datetime={T2}");
        let snapped = format!("{TILE}?datetime=2026-09-25T20:05:00Z");
        let expected = |uri: &str| if uri == exact { IMMUTABLE } else { SHORT };
        let mut etags = Vec::new();
        for (first, second) in [(&exact, &snapped), (&snapped, &exact)] {
            let engine = Arc::new(Engine::default());
            let app = api_tiles::router(state(engine.clone()));
            let (status, headers, _) = fetch(&app, first).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(header(&headers, "x-cache"), Some("MISS"), "{first}");
            assert_eq!(header(&headers, "cache-control"), Some(expected(first)));
            let etag = header(&headers, "etag").unwrap().to_string();
            for uri in [second, first] {
                let (status, headers, _) = fetch(&app, uri).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(header(&headers, "x-cache"), Some("HIT"), "{uri}");
                assert_eq!(header(&headers, "etag"), Some(etag.as_str()), "{uri}");
                assert_eq!(header(&headers, "cache-control"), Some(expected(uri)));
                assert_eq!(header(&headers, "ogcapi-datetime"), Some(T2), "{uri}");

                let resp = revalidate(&app, uri, &etag).await;
                assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "{uri}");
                assert_eq!(resp.headers()["x-cache"], "HIT", "{uri}");
                assert_eq!(resp.headers()["cache-control"], expected(uri), "{uri}");
            }
            assert_eq!(render_count(&engine), 1, "one tile, one render");
            etags.push(etag);
        }
        assert_eq!(etags[0], etags[1], "the same tile");
        // A 304 straight from a render, nothing cached yet.
        for uri in [&exact, &snapped] {
            let app = api_tiles::router(state(Arc::new(Engine::default())));
            let resp = revalidate(&app, uri, &etags[0]).await;
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "{uri}");
            assert_eq!(resp.headers()["x-cache"], "MISS", "{uri}");
            assert_eq!(resp.headers()["cache-control"], expected(uri), "{uri}");
        }
    }

    /// A time selection with no time step is an empty tile, 204, never
    /// rendered and never pinned: a subset entirely outside the time axis
    /// (`/req/collections/rc-subset-definition` C) or an interval holding no
    /// step (`/req/core/tc-error` B).
    #[tokio::test]
    async fn a_time_selection_without_a_time_step_is_204() {
        let engine = Arc::new(Engine::default());
        for query in [
            "datetime=2026-09-25T18:10:00Z/2026-09-25T18:50:00Z".to_string(),
            "datetime=../2026-09-25T17:00:00Z".to_string(),
            "datetime=2026-09-26T00:00:00Z/..".to_string(),
            r#"subset=datetime("2026-09-25T17:00:00Z")"#.to_string(),
            r#"subset=datetime("2026-09-25T21:00:00Z")"#.to_string(),
            r#"subset=datetime("2030":"2031")"#.to_string(),
        ] {
            for (app, prefix) in surfaces(engine.clone()) {
                let uri = format!("{prefix}/1/0/1?{query}");
                let (status, headers, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
                assert!(body.is_empty(), "{uri}");
                assert!(header(&headers, "ogcapi-datetime").is_none(), "{uri}");
                assert!(
                    !header(&headers, "cache-control")
                        .unwrap()
                        .contains("immutable"),
                    "{uri}"
                );
            }
        }
        assert_eq!(render_count(&engine), 0);
        // A `datetime` instant before the axis still snaps as it always has.
        let (app, prefix) = surfaces(engine.clone()).remove(0);
        let uri = format!("{prefix}/1/0/1?datetime=2026-09-25T17:00:00Z");
        assert_eq!(fetch(&app, &uri).await.0, StatusCode::OK);
    }

    /// `datetime` and a time subset together, any axis but `datetime`
    /// (`/req/collections/rc-subset-definition` B) and malformed values are
    /// 400s that never reach the engine.
    #[tokio::test]
    async fn conflicting_or_unknown_time_selections_are_400() {
        let engine = Arc::new(Engine::default());
        for (query, needle) in [
            (
                format!(r#"datetime={T1}&subset=datetime("{T1}")"#),
                "cannot be used together",
            ),
            (format!(r#"subset=time("{T1}")"#), "valid axes: datetime"),
            ("subset=Lat(60:61)".to_string(), "valid axes: datetime"),
            ("subset=h(100)".to_string(), "valid axes: datetime"),
            ("subset=foo(1)".to_string(), "valid axes: datetime"),
            (
                format!(r#"subset=datetime("{T0}")&subset=datetime("{T1}")"#),
                "more than once",
            ),
            ("subset=datetime(2026)".to_string(), "double-quoted"),
            ("datetime=yesterday".to_string(), "Cannot parse datetime"),
            (format!("datetime={T2}/{T0}"), "is after its end"),
        ] {
            for (app, prefix) in surfaces(engine.clone()) {
                let uri = format!("{prefix}/1/0/1?{query}");
                let (status, _, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                let json: Value = serde_json::from_slice(&body).unwrap();
                let description = json["description"].as_str().unwrap();
                assert!(description.contains(needle), "{uri}: {description}");
            }
        }
        assert_eq!(render_count(&engine), 0);
    }

    /// #507: the rendered cache keys on the time step the engine renders,
    /// so every selection resolving to T1 shares one cached tile.
    #[tokio::test]
    async fn the_cache_keys_on_the_resolved_time_step() {
        let engine = Arc::new(Engine::default());
        let (app, prefix) = surfaces(engine.clone()).remove(2);
        let uri = |query: &str| format!("{prefix}/2/1/2?{query}");
        let (_, headers, first) = fetch(&app, &uri(&format!("datetime={T0}/{T1}"))).await;
        assert_eq!(header(&headers, "x-cache"), Some("MISS"));
        assert_eq!(render_count(&engine), 1);
        for query in [
            format!("datetime={T1}"),
            "datetime=2026-09-25T19:30:00Z".to_string(),
            format!(r#"subset=datetime("{T1}")"#),
            format!(r#"subset=datetime(*:"{T1}")"#),
            format!("datetime=../{T1}"),
        ] {
            let (status, headers, body) = fetch(&app, &uri(&query)).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(header(&headers, "x-cache"), Some("HIT"), "{query}");
            assert_eq!(header(&headers, "ogcapi-datetime"), Some(T1), "{query}");
            assert_eq!(body, first, "{query}");
        }
        assert_eq!(render_count(&engine), 1);
        // The latest step is another tile.
        let (_, headers, _) = fetch(&app, &uri(&format!("datetime={T1}/.."))).await;
        assert_eq!(header(&headers, "x-cache"), Some("MISS"));
        assert_eq!(last_render(&engine).0, Some(t(T2)));
    }

    /// Maps Scaling on map tiles (Map Tilesets
    /// `/req/tilesets/tiles-parameters`): `width` and `height` override the
    /// tile matrix's 256 × 256 over the same tile area; one side alone keeps
    /// square pixels. Each size is its own cache entry.
    #[tokio::test]
    async fn width_and_height_resize_the_tile_over_its_area() {
        for surface in 0..4 {
            // A fresh cache per surface: they share one when they share state.
            let engine = Arc::new(Engine::default());
            let (app, prefix) = surfaces(engine.clone()).remove(surface);
            let (status, _, body) = fetch(&app, &format!("{prefix}/2/1/2")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(png_size(&body), (256, 256));
            let area = last_render(&engine).3;
            for (query, size) in [
                ("width=512", (512, 512)),
                ("height=100", (100, 100)),
                ("width=300&height=200", (300, 200)),
            ] {
                let uri = format!("{prefix}/2/1/2?{query}");
                let (status, headers, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(png_size(&body), size, "{uri}");
                let (_, width, height, bbox) = last_render(&engine);
                assert_eq!((width, height), size, "{uri}");
                assert_eq!(bbox, area, "{uri}: the tile matrix sets the area");
                assert_ne!(header(&headers, "x-cache"), Some("HIT"), "{uri}");
            }
        }
    }

    /// `scale-denominator` sizes the tile: a WebMercatorQuad tile at its
    /// own tile matrix's scale denominator is 256 pixels at the equator
    /// (zoom 0's tile is centred there), half the scale twice the pixels.
    #[tokio::test]
    async fn scale_denominator_sizes_the_tile() {
        let engine = Arc::new(Engine::default());
        let zoom0 = 559_082_264.028_717_8;
        for (app, prefix) in surfaces(engine.clone()) {
            for (scale, side) in [(zoom0, 256), (zoom0 / 2.0, 512)] {
                let uri = format!("{prefix}/0/0/0?scale-denominator={scale}");
                let (status, _, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                let (width, height) = png_size(&body);
                assert!(
                    width.abs_diff(side) <= 1 && height.abs_diff(side) <= 1,
                    "{uri}: {width}x{height}"
                );
            }
        }
    }

    #[tokio::test]
    async fn scaling_errors_are_400() {
        let engine = Arc::new(Engine::default());
        for (query, needle) in [
            ("width=0", "width '0' must be a positive integer"),
            ("height=abc", "height 'abc' must be a positive integer"),
            ("width=8001", "must not exceed 8000"),
            ("scale-denominator=0", "must be a positive number"),
            (
                "scale-denominator=1e6&width=256",
                "scale-denominator cannot be combined with width or height",
            ),
            // 1:1000 over a whole-world tile is millions of pixels a side.
            ("scale-denominator=1000", "must not exceed 8000"),
        ] {
            for (app, prefix) in surfaces(engine.clone()) {
                let uri = format!("{prefix}/0/0/0?{query}");
                let (status, _, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                let json: Value = serde_json::from_slice(&body).unwrap();
                let description = json["description"].as_str().unwrap();
                assert!(description.contains(needle), "{uri}: {description}");
            }
        }
        assert_eq!(render_count(&engine), 0);
    }

    /// An all-nodata tile sized by `width`/`height` is a transparent image of
    /// that size, not the 256 × 256 default.
    #[tokio::test]
    async fn an_empty_resized_tile_has_the_requested_size() {
        let engine = Arc::new(Engine {
            empty: true,
            ..Default::default()
        });
        for (app, prefix) in surfaces(engine) {
            let (status, headers, body) =
                fetch(&app, &format!("{prefix}/2/1/2?width=300&height=200")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(header(&headers, "x-cache"), Some("EMPTY"));
            assert_eq!(png_size(&body), (300, 200));
            let (_, _, body) = fetch(&app, &format!("{prefix}/2/1/2")).await;
            assert_eq!(png_size(&body), (256, 256));
        }
    }

    /// A query parameter a map tile does not take is a 400 naming the ones
    /// it does, never silently ignored (root CLAUDE.md, #605).
    #[tokio::test]
    async fn unknown_parameters_are_400() {
        let engine = Arc::new(Engine::default());
        for query in [
            "bbox=0,0,1,1",
            "crs=EPSG:4326",
            "reference_time=x",
            "foo=1&datetime=x",
        ] {
            for (app, prefix) in surfaces(engine.clone()) {
                let uri = format!("{prefix}/1/0/1?{query}");
                let (status, _, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                let json: Value = serde_json::from_slice(&body).unwrap();
                let description = json["description"].as_str().unwrap();
                assert!(
                    description.starts_with("Unknown query parameter '")
                        && description.ends_with(
                            "Supported: f, datetime, subset, width, height, scale-denominator, \
                             parameter-name, elevation, quality, bgcolor, transparent, \
                             void-color, void-transparent"
                        ),
                    "{uri}: {description}"
                );
            }
        }
        assert_eq!(render_count(&engine), 0);
        // Every parameter the workbench and the preview send is accepted.
        for (app, prefix) in surfaces(engine.clone()) {
            let uri =
                format!("{prefix}/1/0/1?f=image/webp&quality=80&datetime={T1}&parameter-name=t");
            assert_ne!(fetch(&app, &uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
        }
    }

    /// A parameter given twice fails the query extractor before the handler
    /// runs. It is the JSON 400 every other bad parameter gets, not axum's
    /// plain text (#1073): map tiles, vector tiles and the legend.
    #[tokio::test]
    async fn repeated_parameters_are_the_json_400() {
        let engine = Arc::new(Engine::default());
        let mut requests: Vec<(axum::Router, String)> = surfaces(engine.clone())
            .into_iter()
            .map(|(app, prefix)| (app, format!("{prefix}/1/0/1?width=8&width=16")))
            .collect();
        let state = state(engine.clone());
        requests.push((
            super::shared_router(state.clone()),
            "/collections/radar/tiles/WebMercatorQuad/1/0/1?datetime=a&datetime=b".into(),
        ));
        requests.push((
            api_tiles::router(state),
            "/collections/radar/styles/default/legend?f=png&f=json".into(),
        ));
        for (app, uri) in requests {
            let (status, headers, body) = fetch(&app, &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(
                header(&headers, "content-type"),
                Some("application/json"),
                "{uri}: {}",
                String::from_utf8_lossy(&body)
            );
            let json: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["code"], "BadRequest", "{uri}");
            let description = json["description"].as_str().unwrap();
            assert!(
                description.contains("duplicate field"),
                "{uri}: {description}"
            );
        }
        assert_eq!(render_count(&engine), 0);
    }

    /// An `f` given twice on a metadata route is the same JSON 400 naming
    /// it, not axum's plain text (#1121): the landing page, conformance and
    /// collection of the per-API service, and of the shared root composed
    /// over the Tiles block. `/collections` already rejected it through
    /// `CollectionRequest`. A single `f` still negotiates.
    #[tokio::test]
    async fn repeated_format_on_metadata_routes_is_the_json_400() {
        let state = state(Arc::new(Engine::default()));
        let shared = api_common::shared::router(api_common::shared::SharedApi::new(
            "",
            vec![Arc::new(api_tiles::TilesBlock::new(state.clone()))],
            vec![],
        ));
        for app in [api_tiles::router(state), shared] {
            for path in ["/", "/conformance", "/collections", "/collections/radar"] {
                let uri = format!("{path}?f=json&f=html");
                let (status, headers, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                assert_eq!(
                    header(&headers, "content-type"),
                    Some("application/json"),
                    "{uri}: {}",
                    String::from_utf8_lossy(&body)
                );
                let json: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(json["code"], "BadRequest", "{uri}");
                let description = json["description"].as_str().unwrap();
                assert!(
                    description.contains("duplicate field `f`")
                        || description.contains("Duplicate collection query parameter 'f'"),
                    "{uri}: {description}"
                );
                for f in ["json", "html"] {
                    let uri = format!("{path}?f={f}");
                    assert_eq!(fetch(&app, &uri).await.0, StatusCode::OK, "{uri}");
                }
            }
        }
    }
}

/// Vector tiles honour time (#794, #946): OGC API - Tiles DateTime on
/// `datetime` and `subset=datetime(…)`, on the per-API `?f=mvt` route and the
/// shared root's vector route alike. Only features whose temporal geometry
/// intersects the selection are encoded (`/req/collections/rc-datetime-response`
/// A), and features without one always are (B).
mod vector_tile_time {
    use super::*;
    use chrono::{DateTime, Utc};
    use ds_core::feature::{
        DatetimeInterval, Feature, FeaturePage, FeatureQuery, Geometry, PropertyValue,
    };
    use ds_core::feature_engine::FeatureEngine;

    const T0: &str = "2026-10-01T00:00:00Z";
    const T1: &str = "2026-10-01T06:00:00Z";
    const T2: &str = "2026-10-01T12:00:00Z";
    const T3: &str = "2026-10-01T18:00:00Z";

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// Points with validity intervals, like alerts: `early` [T0, T1],
    /// `late` [T2, T3], and `always`, which has no time. Applies `datetime`
    /// as an inclusive intersection, records every query's `datetime`.
    /// A feature's validity interval, `None` for one without a time.
    type Window = Option<(DateTime<Utc>, DateTime<Utc>)>;

    struct Alerts {
        features: Vec<(Feature, Window)>,
        timed: bool,
        queries: std::sync::Mutex<Vec<Option<DatetimeInterval>>>,
    }

    impl Alerts {
        fn new(timed: bool) -> Self {
            let feature = |name: &str, x: f64| Feature {
                id: name.into(),
                geometry: Arc::new(Geometry::Point { x, y: 10.0 }),
                properties: Arc::new(
                    [("name".to_string(), PropertyValue::String(name.into()))]
                        .into_iter()
                        .collect(),
                ),
                related: Vec::new(),
            };
            Self {
                features: vec![
                    (feature("early-alert", 10.0), Some((t(T0), t(T1)))),
                    (feature("late-alert", 20.0), Some((t(T2), t(T3)))),
                    (feature("always-alert", 30.0), None),
                ],
                timed,
                queries: Default::default(),
            }
        }

        fn queries(&self) -> Vec<Option<DatetimeInterval>> {
            self.queries.lock().unwrap().clone()
        }
    }

    impl FeatureEngine for Alerts {
        fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            self.queries.lock().unwrap().push(query.datetime.clone());
            let features: Vec<Feature> = self
                .features
                .iter()
                .filter(|(_, window)| match (&query.datetime, window) {
                    (Some(dt), Some((start, end))) => {
                        dt.end.is_none_or(|e| *start <= e) && dt.start.is_none_or(|s| s <= *end)
                    }
                    _ => true,
                })
                .map(|(f, _)| f.clone())
                .collect();
            let n = features.len();
            Ok(FeaturePage {
                features,
                number_matched: Some(n),
                number_returned: n,
                next_offset: None,
                next_cursor: None,
            })
        }

        fn get_feature(&self, id: &str) -> Result<Feature, DataServerError> {
            Err(DataServerError::FeatureNotFound(id.to_string()))
        }

        fn feature_count(&self) -> usize {
            self.features.len()
        }

        fn spatial_extent(&self) -> Option<[f64; 4]> {
            Some([10.0, 10.0, 30.0, 10.0])
        }

        fn temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
            self.timed.then(|| (t(T0), t(T3)))
        }

        fn has_time_dimension(&self) -> bool {
            self.timed
        }
    }

    fn state(engine: Arc<Alerts>) -> api_tiles::AppState {
        let mut feature_engines: HashMap<String, Arc<dyn FeatureEngine>> = HashMap::new();
        feature_engines.insert("alerts".to_string(), engine);
        let config: CollectionConfig = serde_json::from_value(serde_json::json!({
            "id": "alerts", "title": "Alerts", "description": "Timed alerts",
            "apis": ["tiles"], "engine_type": "cap"
        }))
        .unwrap();
        Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            feature_engines,
            feature_collections: [("alerts".to_string(), config)].into_iter().collect(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(16)),
            vector_tile_cache: Arc::new(VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }))
    }

    /// Both vector tile routes over one engine and one cache, as a URI
    /// builder taking the query (without `?`).
    /// A route and its tile URI for a query.
    type Route = (axum::Router, fn(&str) -> String);

    fn routes(engine: Arc<Alerts>) -> Vec<Route> {
        let state = state(engine);
        vec![
            (api_tiles::router(state.clone()), |q| {
                format!("/collections/alerts/tiles/WebMercatorQuad/0/0/0?f=mvt&{q}")
            }),
            (super::shared_router(state), |q| {
                format!("/collections/alerts/tiles/WebMercatorQuad/0/0/0?{q}")
            }),
        ]
    }

    async fn fetch(app: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        super::get_raw_on(app.clone(), &uri.replace('"', "%22")).await
    }

    /// The `name`s an MVT holds: MVT stores string values in plaintext.
    fn names(bytes: &[u8]) -> Vec<&'static str> {
        ["early-alert", "late-alert", "always-alert"]
            .into_iter()
            .filter(|name| {
                bytes
                    .windows(name.len())
                    .any(|window| window == name.as_bytes())
            })
            .collect()
    }

    fn interval(start: Option<&str>, end: Option<&str>) -> Option<DatetimeInterval> {
        Some(DatetimeInterval {
            start: start.map(t),
            end: end.map(t),
        })
    }

    /// An instant and intervals select the features they intersect, and
    /// the timeless one always; the engine gets Features' interval.
    #[tokio::test]
    async fn time_selects_the_intersecting_features() {
        for (query, expected, sent) in [
            (
                format!("datetime={T1}"),
                vec!["early-alert", "always-alert"],
                interval(Some(T1), Some(T1)),
            ),
            (
                "datetime=2026-10-01T09:00:00Z".to_string(),
                vec!["always-alert"],
                interval(Some("2026-10-01T09:00:00Z"), Some("2026-10-01T09:00:00Z")),
            ),
            (
                format!("datetime={T1}/{T2}"),
                vec!["early-alert", "late-alert", "always-alert"],
                interval(Some(T1), Some(T2)),
            ),
            (
                format!("datetime={T2}/.."),
                vec!["late-alert", "always-alert"],
                interval(Some(T2), None),
            ),
            (
                format!("datetime=../{T0}"),
                vec!["early-alert", "always-alert"],
                interval(None, Some(T0)),
            ),
            (
                format!(r#"subset=datetime("{T3}")"#),
                vec!["late-alert", "always-alert"],
                interval(Some(T3), Some(T3)),
            ),
            (
                r#"subset=datetime("2026-10-01T1":*)"#.replace("T1\"", "T13Z\""),
                vec!["late-alert", "always-alert"],
                interval(Some("2026-10-01T13:00:00Z"), None),
            ),
            (
                "".to_string(),
                vec!["early-alert", "late-alert", "always-alert"],
                None,
            ),
        ] {
            let engine = Arc::new(Alerts::new(true));
            for (app, uri) in routes(engine.clone()) {
                let uri = uri(&query);
                let (status, headers, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}");
                assert_eq!(headers["content-type"], MVT_CONTENT_TYPE_STR, "{uri}");
                assert_eq!(names(&body), expected, "{uri}");
            }
            // The first route encoded it; the second hit the shared cache.
            assert_eq!(engine.queries(), vec![sent], "{query}");
        }
    }

    const MVT_CONTENT_TYPE_STR: &str = "application/vnd.mapbox-vector-tile";

    /// The vector tile cache keys on the selection: a tile for one time is
    /// never served for another or for no time, and equal selections
    /// (`datetime=t` and `subset=datetime("t")`) share an entry.
    #[tokio::test]
    async fn the_cache_keys_on_the_time_selection() {
        let engine = Arc::new(Alerts::new(true));
        let (app, uri) = routes(engine.clone()).remove(1);
        let x_cache =
            |headers: &axum::http::HeaderMap| headers["x-cache"].to_str().unwrap().to_owned();
        let (_, headers, early) = fetch(&app, &uri(&format!("datetime={T0}"))).await;
        assert_eq!(x_cache(&headers), "MISS");
        assert_eq!(names(&early), ["early-alert", "always-alert"]);
        let (_, headers, late) = fetch(&app, &uri(&format!("datetime={T3}"))).await;
        assert_eq!(x_cache(&headers), "MISS");
        assert_eq!(names(&late), ["late-alert", "always-alert"]);
        let (_, headers, all) = fetch(&app, &uri("")).await;
        assert_eq!(x_cache(&headers), "MISS");
        assert_eq!(names(&all).len(), 3);
        for query in [
            format!("datetime={T0}"),
            format!(r#"subset=datetime("{T0}")"#),
            format!(r#"subset=datetime("{T0}":"{T0}")"#),
            format!("datetime={T0}/{T0}"),
        ] {
            let (status, headers, body) = fetch(&app, &uri(&query)).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(x_cache(&headers), "HIT", "{query}");
            assert_eq!(body, early, "{query}");
        }
        assert_eq!(engine.queries().len(), 3);
    }

    /// #1611: times that select the same features are encoded once and share
    /// the tile, whichever way they are written; the engine is still asked
    /// what each new time selects.
    #[tokio::test]
    async fn times_selecting_the_same_features_share_one_tile() {
        let engine = Arc::new(Alerts::new(true));
        let state = state(engine.clone());
        let cache = state.load().vector_tile_cache.clone();
        let app = api_tiles::router(state);
        let uri = |time: &str| {
            format!("/collections/alerts/tiles/WebMercatorQuad/0/0/0?f=mvt&datetime={time}")
        };
        let times = [
            T0,
            "2026-10-01T00:00:01Z",
            "2026-10-01T00:00:00Z/2026-10-01T05:00:00Z",
        ];
        let mut bodies = Vec::new();
        for time in times {
            let (status, headers, body) = fetch(&app, &uri(time)).await;
            assert_eq!(status, StatusCode::OK, "{time}");
            assert_eq!(headers["x-cache"], "MISS", "{time}");
            assert_eq!(names(&body), ["early-alert", "always-alert"], "{time}");
            bodies.push(body);
        }
        bodies.dedup();
        assert_eq!(bodies.len(), 1);
        assert_eq!(cache.metrics().churn.fills, 1, "one encode");
        for time in times {
            let (_, headers, _) = fetch(&app, &uri(time)).await;
            assert_eq!(headers["x-cache"], "HIT", "{time}");
        }
        assert_eq!(engine.queries().len(), times.len());
        let (_, _, late) = fetch(&app, &uri(T3)).await;
        assert_eq!(names(&late), ["late-alert", "always-alert"]);
    }

    /// A time subset entirely outside the collection's temporal extent is a
    /// 204 without a query (`/req/collections/rc-subset-definition` C); a
    /// `datetime` outside it filters as usual, leaving the timeless feature
    /// in the same 200 an empty selection gets.
    #[tokio::test]
    async fn a_subset_outside_the_temporal_extent_is_204() {
        let engine = Arc::new(Alerts::new(true));
        for (app, uri) in routes(engine.clone()) {
            for query in [
                r#"subset=datetime("2026-09-30T23:00:00Z")"#,
                r#"subset=datetime("2026-10-02")"#,
                r#"subset=datetime(*:"2026-09-30T00:00:00Z")"#,
            ] {
                let (status, _, body) = fetch(&app, &uri(query)).await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{query}");
                assert!(body.is_empty(), "{query}");
            }
        }
        assert!(engine.queries().is_empty());
        let (app, uri) = routes(engine.clone()).remove(1);
        let (status, _, body) = fetch(&app, &uri("datetime=2026-10-02T00:00:00Z")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(names(&body), ["always-alert"]);
    }

    /// A collection without a time dimension has no temporal geometry: every
    /// feature matches, the engine gets no filter, and the tile is the
    /// timeless one (`/req/collections/rc-datetime-response` B).
    #[tokio::test]
    async fn a_collection_without_time_matches_every_time() {
        let engine = Arc::new(Alerts::new(false));
        let (app, uri) = routes(engine.clone()).remove(1);
        let (_, _, all) = fetch(&app, &uri("")).await;
        for query in [
            format!("datetime={T1}"),
            format!(r#"subset=datetime("{T1}")"#),
            "datetime=2030-01-01T00:00:00Z/..".to_string(),
        ] {
            let (status, headers, body) = fetch(&app, &uri(&query)).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(headers["x-cache"], "HIT", "{query}");
            assert_eq!(body, all, "{query}");
        }
        assert_eq!(engine.queries(), vec![None]);
    }

    /// `datetime` with a time subset, and malformed times, are 400s on both
    /// routes.
    #[tokio::test]
    async fn conflicting_or_malformed_times_are_400() {
        let engine = Arc::new(Alerts::new(true));
        for (query, needle) in [
            (
                format!(r#"datetime={T1}&subset=datetime("{T1}")"#),
                "cannot be used together",
            ),
            ("datetime=yesterday".to_string(), "Cannot parse datetime"),
            (format!("datetime={T2}/{T0}"), "is after its end"),
            ("subset=datetime(2026)".to_string(), "double-quoted"),
        ] {
            for (app, uri) in routes(engine.clone()) {
                let uri = uri(&query);
                let (status, _, body) = fetch(&app, &uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                let json: Value = serde_json::from_slice(&body).unwrap();
                let description = json["description"].as_str().unwrap();
                assert!(description.contains(needle), "{uri}: {description}");
            }
        }
        assert!(engine.queries().is_empty());
    }
}

/// How a missed vector tile is filled (#1611).
mod vector_tile_fill {
    use super::*;
    use ds_core::feature::{Feature, FeaturePage, FeatureQuery, Geometry, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const TILE: &str = "/collections/places/tiles/WebMercatorQuad/0/0/0?f=mvt";

    /// One point carrying `text` bytes, which counts its queries and records
    /// the thread they run on.
    #[derive(Default)]
    struct Places {
        reads_on_request: bool,
        text: usize,
        /// Hold a query until this cache has counted that many hits.
        until_hits: Option<(Arc<VectorTileCache>, u64)>,
        queries: AtomicUsize,
        thread: std::sync::Mutex<Option<(std::thread::ThreadId, Option<String>)>>,
    }

    impl FeatureEngine for Places {
        fn get_features(&self, _: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            self.queries.fetch_add(1, Ordering::SeqCst);
            let thread = std::thread::current();
            *self.thread.lock().unwrap() = Some((thread.id(), thread.name().map(str::to_owned)));
            if let Some((cache, hits)) = &self.until_hits {
                let give_up = Instant::now() + Duration::from_secs(1);
                while cache.hits() < *hits && Instant::now() < give_up {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(FeaturePage {
                features: vec![Feature {
                    id: "1".into(),
                    geometry: Arc::new(Geometry::Point { x: 10.0, y: 10.0 }),
                    properties: Arc::new(HashMap::from([(
                        "text".to_string(),
                        PropertyValue::String("x".repeat(self.text)),
                    )])),
                    related: Vec::new(),
                }],
                number_matched: Some(1),
                number_returned: 1,
                next_offset: None,
                next_cursor: None,
            })
        }

        fn get_feature(&self, id: &str) -> Result<Feature, DataServerError> {
            Err(DataServerError::FeatureNotFound(id.to_string()))
        }

        fn reads_on_request(&self) -> bool {
            self.reads_on_request
        }
    }

    fn app(engine: Arc<Places>, cache: Arc<VectorTileCache>) -> axum::Router {
        let config: CollectionConfig = serde_json::from_value(serde_json::json!({
            "id": "places", "title": "Places", "description": "Places",
            "apis": ["tiles"], "engine_type": "geojson"
        }))
        .unwrap();
        api_tiles::router(Arc::new(ArcSwap::from_pointee(TilesState {
            map_engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            feature_engines: HashMap::from([(
                "places".to_string(),
                engine as Arc<dyn FeatureEngine>,
            )]),
            feature_collections: HashMap::from([("places".to_string(), config)]),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            rendered_cache: Arc::new(RenderedCache::new(1)),
            vector_tile_cache: cache,
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        })))
    }

    /// The query never runs on the worker serving the request (this test's
    /// thread, the only one of its runtime): on a blocking worker for an
    /// engine answering from memory, on the query runtime for one that reads
    /// a source per call.
    #[tokio::test]
    async fn the_query_runs_off_the_request_worker() {
        for reads_on_request in [false, true] {
            let engine = Arc::new(Places {
                reads_on_request,
                ..Default::default()
            });
            let app = app(engine.clone(), Arc::new(VectorTileCache::new(1)));
            assert_eq!(get_raw_on(app, TILE).await.0, StatusCode::OK);
            let (id, name) = engine.thread.lock().unwrap().clone().unwrap();
            assert_ne!(id, std::thread::current().id());
            assert_eq!(
                name.is_some_and(|name| name.starts_with(ds_executor::QUERY_THREAD_NAME)),
                reads_on_request
            );
        }
    }

    /// Requests that miss one tile together share one query and one encode.
    #[tokio::test]
    async fn concurrent_misses_share_one_fill() {
        const REQUESTS: usize = 8;
        let cache = Arc::new(VectorTileCache::new(1));
        let engine = Arc::new(Places {
            until_hits: Some((cache.clone(), REQUESTS as u64 - 1)),
            ..Default::default()
        });
        let app = app(engine.clone(), cache.clone());
        let requests: Vec<_> = (0..REQUESTS)
            .map(|_| tokio::spawn(get_raw_on(app.clone(), TILE)))
            .collect();
        let mut bodies = Vec::new();
        for request in requests {
            let (status, _, body) = request.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            bodies.push(body);
        }
        bodies.dedup();
        assert_eq!(bodies.len(), 1);
        assert_eq!(engine.queries.load(Ordering::SeqCst), 1);
        assert_eq!(cache.metrics().churn.fills, 1);
        assert_eq!((cache.hits(), cache.misses()), (REQUESTS as u64 - 1, 1));
    }

    /// An encode reserves its estimate from the render memory and gives it
    /// back; one estimated over the whole budget takes the whole budget and
    /// is served, not refused. In a process of its own, as
    /// `exhausted_memory_budget_rejects_uncached_tile`.
    #[tokio::test]
    async fn the_encode_reserves_render_memory() {
        const CHILD: &str = "MC_VECTOR_TILE_MEMORY_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "vector_tile_fill::the_encode_reserves_render_memory",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("MC_RENDER_MEMORY_MB", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let memory = &ds_executor::budget::RENDER_MEMORY;
        const BUDGET: u64 = 1024 * 1024;
        for (text, whole) in [(10_000, false), (2_000_000, true)] {
            let engine = Arc::new(Places {
                text,
                ..Default::default()
            });
            let app = app(engine, Arc::new(VectorTileCache::new(0)));
            memory.take_peak();
            let (status, _, body) = get_raw_on(app, TILE).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.len() > text);
            let peak = memory.take_peak();
            assert!(peak >= body.len() as u64 || whole, "{peak}");
            assert_eq!(peak == BUDGET, whole, "{peak}");
            assert_eq!(memory.available(), BUDGET);
        }
        assert_eq!(memory.rejected(), 0);
    }
}
