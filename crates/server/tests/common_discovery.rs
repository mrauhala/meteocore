//! Cross-API discovery contracts over equivalent catalogs. No storage or render
//! calls: exercise each real router/adapter, including vector-only Tiles.
use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
use axum::{
    body::Body,
    http::{header, HeaderMap, Request, StatusCode},
    Router,
};
use chrono::{DateTime, Utc};
use ds_core::proxy::TrustedProxyHeaders;
use ds_core::{
    config::CollectionConfig,
    edr_engine::EdrEngine,
    error::DataServerError,
    feature::{Feature, FeaturePage, FeatureQuery},
    feature_engine::FeatureEngine,
    map_engine::{MapEngine, OutputCrs, ParameterInfo, RasterInfo, RasterTile},
    model::{CoverageResponse, LocationSnapshot},
    native_grid::NativeGrid,
    vertical::{VerticalDimension, VerticalKind},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

#[path = "../../api-common/tests/support/openapi_schema.rs"]
mod openapi_schema;
#[path = "../../api-common/tests/support/page_policy.rs"]
mod page_policy;
#[path = "common_discovery/schema.rs"]
mod schema;
#[path = "common_discovery/tms.rs"]
mod tms;

const BASE: &str = "https://example.test/base";
/// The WIS2 discovery catalogue every fixture surface resolves records in.
const CATALOGUE: &str = "https://gdc.example.test";
const SURFACES: &[&str] = &["edr", "maps", "tiles", "vector-tiles", "features", "shared"];
const FILTERS: &str =
    "bbox=20,60,30,70&bbox-crs=CRS84&datetime=2024-01-01T00%3A30%3A00Z&q=RaDaR%20%26%20hail&query=%2Bweather%20-wind";

struct Fixture {
    bbox: Option<[f64; 4]>,
    time: Option<(DateTime<Utc>, DateTime<Utc>)>,
    times: Vec<DateTime<Utc>>,
    vertical: Option<VerticalDimension>,
    /// Render parameters, each with its own time axis if it has one (#819).
    parameters: Vec<(ParameterInfo, Option<Vec<DateTime<Utc>>>)>,
    /// `RasterInfo.native_crs`: `"CRS:84"`, or `"LCC"` as every engine
    /// labels a Lambert grid (`Crs::label`).
    native_crs: &'static str,
    /// `RasterInfo.native_grid` (#1237).
    native_grid: Option<NativeGrid>,
    /// `RasterInfo.reference_times`: model runs, the extent's
    /// `reference_time` dimension (#337).
    runs: Vec<DateTime<Utc>>,
}

impl EdrEngine for Fixture {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        panic!("metadata must not query data")
    }
    fn query_location(
        &self,
        _: &str,
        _: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _: Option<&[String]>,
        _: Option<&[f64]>,
        _: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        panic!("metadata must not query data")
    }
    fn get_parameters(&self) -> Vec<String> {
        vec![]
    }
    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.time
    }
    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        (!self.times.is_empty()).then(|| self.times.clone())
    }
    fn get_vertical_extent(&self) -> Option<VerticalDimension> {
        self.vertical.clone()
    }
    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.bbox
    }
}

/// The one feature each fixture collection holds, so crawls can follow
/// `items` links (#789 Phase 2).
fn fixture_feature() -> Feature {
    Feature {
        id: "f-1".into(),
        geometry: Arc::new(ds_core::feature::Geometry::Point { x: 25.0, y: 65.0 }),
        properties: Arc::new(HashMap::from([(
            "name".to_owned(),
            ds_core::feature::PropertyValue::String("Fixture".into()),
        )])),
        related: Vec::new(),
    }
}

impl FeatureEngine for Fixture {
    fn get_features(&self, _: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        Ok(FeaturePage {
            features: vec![fixture_feature()],
            number_matched: Some(1),
            number_returned: 1,
            next_offset: None,
            next_cursor: None,
        })
    }
    fn get_feature(&self, id: &str) -> Result<Feature, DataServerError> {
        (id == "f-1")
            .then(fixture_feature)
            .ok_or_else(|| DataServerError::FeatureNotFound(id.into()))
    }
    fn feature_count(&self) -> usize {
        1
    }
    fn spatial_extent(&self) -> Option<[f64; 4]> {
        self.bbox
    }
    fn temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.time
    }
}

impl MapEngine for Fixture {
    fn get_raster_tile(
        &self,
        _: [f64; 4],
        _: u32,
        _: u32,
        _: Option<DateTime<Utc>>,
        _: &OutputCrs,
        _: Option<&str>,
        _: Option<f64>,
        _: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        panic!("metadata must not render")
    }
    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: self.native_crs.into(),
            spatial_extent: self.bbox,
            times: self.times.clone(),
            parameter: "rain".into(),
            unit: "mm".into(),
            parameters: self.parameters.iter().map(|(p, _)| p.clone()).collect(),
            vertical: self.vertical.clone(),
            grid_size: self.bbox.map(|_| [80, 80]),
            layer_subtitle: None,
            reference_times: self.runs.clone(),
            native_grid: self.native_grid.clone(),
        }
    }
    fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
        let (_, times) = self.parameters.iter().find(|(p, _)| p.name == parameter)?;
        times.as_deref().map(Arc::from)
    }
}

fn instant(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

type Catalog = (
    HashMap<String, CollectionConfig>,
    HashMap<String, Arc<dyn EdrEngine>>,
    HashMap<String, Arc<dyn MapEngine>>,
    HashMap<String, Arc<dyn FeatureEngine>>,
);

fn catalog() -> Catalog {
    let mut configs = HashMap::new();
    let mut edr: HashMap<String, Arc<dyn EdrEngine>> = HashMap::new();
    let mut maps: HashMap<String, Arc<dyn MapEngine>> = HashMap::new();
    let mut features: HashMap<String, Arc<dyn FeatureEngine>> = HashMap::new();
    // Deliberately not ID order. Two early IDs fail different predicates; the
    // unknown extent stays eligible, so filtering after paging cannot pass.
    for id in [
        "f-wind",
        "d-match",
        "a-outside",
        "e-unknown",
        "b-old",
        "c-match",
    ] {
        let time = if id == "e-unknown" {
            None
        } else if id == "b-old" {
            Some((
                instant("2023-01-01T00:00:00Z"),
                instant("2023-01-01T01:00:00Z"),
            ))
        } else {
            Some((
                instant("2024-01-01T00:00:00Z"),
                instant("2024-01-01T01:00:00Z"),
            ))
        };
        let bbox = match id {
            "e-unknown" => None,
            "a-outside" => Some([0.0, 0.0, 1.0, 1.0]),
            _ => Some([21.0, 61.0, 29.0, 69.0]),
        };
        let times = time
            .map(|(start, end)| {
                if id == "d-match" {
                    vec![start, start + chrono::Duration::minutes(20), end]
                } else {
                    vec![start, end]
                }
            })
            .unwrap_or_default();
        let vertical = (id == "c-match")
            .then(|| VerticalDimension::new(VerticalKind::Pressure, vec![1000.0, 850.0, 700.0]));
        // One multi-parameter raster; `rain` lacks the last timestep.
        let parameters = if id == "d-match" {
            let parameter = |name: &str, title: &str, unit: &str| ParameterInfo {
                name: name.into(),
                title: title.into(),
                unit: unit.into(),
            };
            vec![
                (
                    parameter("rain", "Rain rate", "mm/h"),
                    Some(times[..2].to_vec()),
                ),
                (parameter("hail", "Hail", ""), None),
            ]
        } else {
            vec![]
        };
        // The forecast also retains two model runs (#337).
        let runs = if id == "c-match" {
            vec![
                instant("2023-12-31T18:00:00Z"),
                instant("2024-01-01T00:00:00Z"),
            ]
        } else {
            vec![]
        };
        let fixture = Arc::new(Fixture {
            bbox,
            time,
            times,
            vertical,
            parameters,
            native_crs: "CRS:84",
            native_grid: None,
            runs,
        });
        edr.insert(id.into(), fixture.clone());
        maps.insert(id.into(), fixture.clone());
        features.insert(id.into(), fixture);
        let mut config: CollectionConfig = serde_json::from_value(json!({
            "id": id, "title": if id == "f-wind" { "Wind" } else { "Radar & hail" },
            "description": format!("Discovery fixture {id}"), "keywords": ["weather"],
            "license": {"title": "CC-BY-4.0"},
            "attribution": {"title": "Met & Co", "url": "https://met.example/"}, "apis": ["edr", "maps", "tiles", "features"]
        }))
        .unwrap();
        // One collection classified for discovery (#1356).
        if id == "c-match" {
            config.discovery = Some(
                serde_json::from_value(json!({
                    "wis2_topic": "weather/prediction/forecast/medium-range/deterministic/global",
                    "wcmp2_record": "urn:wmo:md:int-ecmwf:aifs:oper:forecast"
                }))
                .unwrap(),
            );
        }
        configs.insert(id.into(), config);
    }
    (configs, edr, maps, features)
}

/// `n` collections `c-00`, `c-01`, … titled in the reverse order of their
/// ids (`c-00` is "Collection 29" of 30), so title and id order differ.
fn numbered_catalog(n: usize) -> Catalog {
    let mut catalog: Catalog = Default::default();
    let (configs, edr, maps, features) = &mut catalog;
    for i in 0..n {
        let id = format!("c-{i:02}");
        let fixture = Arc::new(Fixture {
            bbox: Some([21.0, 61.0, 29.0, 69.0]),
            time: None,
            times: vec![],
            vertical: None,
            parameters: vec![],
            native_crs: "CRS:84",
            native_grid: None,
            runs: vec![],
        });
        edr.insert(id.clone(), fixture.clone());
        maps.insert(id.clone(), fixture.clone());
        features.insert(id.clone(), fixture);
        let config: CollectionConfig = serde_json::from_value(json!({
            "id": id, "title": format!("Collection {:02}", n - 1 - i),
            "description": "Paging fixture", "apis": ["edr", "maps", "tiles", "features"]
        }))
        .unwrap();
        configs.insert(id, config);
    }
    catalog
}

fn discovery() -> ds_core::discovery::Discovery {
    ds_core::discovery::Discovery::new(ds_core::discovery::Catalogue::parse(CATALOGUE).unwrap())
}

fn maps_state(
    configs: HashMap<String, CollectionConfig>,
    maps: HashMap<String, Arc<dyn MapEngine>>,
) -> api_maps::AppState {
    // The Tiles fixture renders every collection as map tiles.
    let map_tileset_ids = configs.keys().cloned().collect();
    Arc::new(ArcSwap::from_pointee(api_maps::MapsState {
        engines: maps,
        collections: configs,
        discovery: discovery(),
        styles: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        rendered_cache: Arc::new(ds_render::RenderedCache::new(1)),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
        map_tileset_ids,
    }))
}

fn tiles_state(
    configs: HashMap<String, CollectionConfig>,
    maps: HashMap<String, Arc<dyn MapEngine>>,
    features: HashMap<String, Arc<dyn FeatureEngine>>,
    vector_only: bool,
) -> api_tiles::AppState {
    Arc::new(ArcSwap::from_pointee(api_tiles::TilesState {
        map_engines: if vector_only { HashMap::new() } else { maps },
        collections: if vector_only {
            HashMap::new()
        } else {
            configs.clone()
        },
        // Raster+vector duplicates must not duplicate catalog entries.
        feature_engines: features,
        feature_collections: configs,
        styles: HashMap::new(),
        render_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        rendered_cache: Arc::new(ds_render::RenderedCache::new(1)),
        vector_tile_cache: Arc::new(ds_mvt::VectorTileCache::new(1)),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
        discovery: discovery(),
    }))
}

fn features_state(
    configs: HashMap<String, CollectionConfig>,
    features: HashMap<String, Arc<dyn FeatureEngine>>,
) -> api_features::AppState {
    Arc::new(ArcSwap::from_pointee(api_features::FeaturesState {
        engines: features,
        // The Tiles fixture encodes every collection as vector tiles.
        vector_tileset_ids: configs.keys().cloned().collect(),
        collection_pages: Default::default(),
        collections: configs,
        discovery: discovery(),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
    }))
}

/// The shared OGC API root (#789) with the Maps, Tiles and Features blocks
/// over `catalog`, mounted at the server root below the proxy prefix.
fn shared_api_over((configs, _, maps, features): Catalog) -> api_common::shared::SharedApi {
    api_common::shared::SharedApi::new(
        "",
        vec![
            Arc::new(api_maps::MapsBlock::new(maps_state(
                configs.clone(),
                maps.clone(),
            ))),
            Arc::new(api_tiles::TilesBlock::new(tiles_state(
                configs.clone(),
                maps,
                features.clone(),
                false,
            ))),
            Arc::new(api_features::FeaturesBlock::new(features_state(
                configs, features,
            ))),
        ],
        vec![],
    )
}

fn shared_api() -> api_common::shared::SharedApi {
    shared_api_over(catalog())
}

fn app(surface: &str) -> (Router, String) {
    if surface == "shared" {
        let router = api_common::shared::router(shared_api());
        return (Router::new().nest("/base", router), "/base".into());
    }
    app_over(surface, catalog())
}

/// [`app`] over another catalog.
fn app_over(surface: &str, catalog: Catalog) -> (Router, String) {
    if surface == "shared" {
        let router = api_common::shared::router(shared_api_over(catalog));
        return (Router::new().nest("/base", router), "/base".into());
    }
    let api = if surface == "vector-tiles" {
        "tiles"
    } else {
        surface
    };
    let (configs, edr, maps, features) = catalog;
    let router = match surface {
        "edr" => api_edr::router(Arc::new(ArcSwap::from_pointee(
            api_edr::handlers::EdrState {
                engines: edr,
                feature_engines: HashMap::new(),
                collections: configs,
                discovery: discovery(),
                styles: HashMap::new(),
                base_url: BASE.into(),
                trust_proxy_headers: Default::default(),
            },
        ))),
        "features" => api_features::router(features_state(configs, features)),
        "maps" => api_maps::router(maps_state(configs, maps)),
        "tiles" | "vector-tiles" => api_tiles::router(tiles_state(
            configs,
            maps,
            features,
            surface == "vector-tiles",
        )),
        _ => unreachable!(),
    };
    let prefix = format!("/base/{api}");
    (Router::new().nest(&prefix, router), prefix)
}

async fn get(app: &Router, url: &str, accept: Option<&str>) -> (StatusCode, HeaderMap, String) {
    let path = url.strip_prefix("https://example.test").unwrap_or(url);
    let mut req = Request::builder().uri(path);
    if let Some(accept) = accept {
        req = req.header(header::ACCEPT, accept);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

async fn get_json(app: &Router, url: &str) -> Value {
    let (status, _, body) = get(app, url, None).await;
    assert_eq!(status, StatusCode::OK, "{url}: {body}");
    serde_json::from_str(&body).unwrap()
}

fn link<'a>(doc: &'a Value, rel: &str) -> &'a str {
    doc["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["rel"] == rel)
        .unwrap()["href"]
        .as_str()
        .unwrap()
}

#[tokio::test]
async fn common_metadata_validates_against_pinned_part_2_and_part_4() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        for path in ["/", "/conformance"] {
            let url = format!("{prefix}{}", path.trim_end_matches('/'));
            let doc = get_json(&app, &url).await;
            schema::assert_valid(path, &doc, surface);
        }
        for query in [
            String::new(),
            format!("?{FILTERS}&limit=1&offset=1"),
            "?query=nonexistent".into(),
            "?offset=999".into(),
        ] {
            let url = format!("{prefix}/collections{query}");
            let doc = get_json(&app, &url).await;
            schema::assert_valid("/collections", &doc, &url);
            for collection in doc["collections"].as_array().unwrap() {
                let id = collection["id"].as_str().unwrap();
                let url = format!("{prefix}/collections/{id}");
                let detail = get_json(&app, &url).await;
                schema::assert_valid("/collections/{collectionId}", &detail, &url);
                schema::assert_dimensions_valid(&detail, &url);
            }
            for rel in ["next", "prev"] {
                if doc["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|l| l["rel"] == rel)
                {
                    let url = link(&doc, rel);
                    let page = get_json(&app, url).await;
                    schema::assert_valid("/collections", &page, url);
                }
            }
        }
    }
}

/// Negative controls for the strict dimension check: the dimension shape the
/// Maps/Tiles extent builder emitted before (no reference system, no grid
/// `cellsCount`) and an out-of-domain bbox must fail.
#[test]
fn uad_dimension_check_rejects_the_previous_vertical_shape() {
    for broken in [
        json!({"extent": {"vertical": {"interval": [[0.5, 15.0]], "unit": "deg",
            "grid": {"coordinates": [0.5, 15.0]}}}}),
        json!({"extent": {"vertical": {"interval": [[0.5, 15.0]], "vrs": "x",
            "grid": {"coordinates": [0.5, 15.0]}}}}),
        json!({"extent": {"spatial": {"bbox": [[-180.125, -90.125, 179.875, 90.125]]}}}),
    ] {
        let rejected = std::panic::catch_unwind(|| {
            schema::assert_dimensions_valid(&broken, "negative control")
        });
        assert!(rejected.is_err(), "accepted {broken}");
    }
}

/// #337: a raster's model runs are the `reference_time` dimension of its
/// Maps, Tiles and shared root extent, a valid Uniform Additional Dimension
/// by its `definition`. A collection without runs has none, nor has EDR's
/// extent: EDR lists runs as instances. With a `trs` beside the `definition`
/// the dimension matches two branches of the schema's `oneOf`, so it has
/// none.
#[tokio::test]
async fn model_runs_are_a_uniform_additional_dimension() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let doc = get_json(&app, &format!("{prefix}/collections/c-match")).await;
        let dimension = &doc["extent"]["reference_time"];
        if ["maps", "tiles", "shared"].contains(surface) {
            assert_eq!(
                dimension["grid"]["coordinates"],
                json!(["2023-12-31T18:00:00Z", "2024-01-01T00:00:00Z"]),
                "{surface}: {doc}"
            );
            assert!(dimension.get("trs").is_none(), "{surface}");
        } else {
            assert!(dimension.is_null(), "{surface}: {dimension}");
        }
        schema::assert_dimensions_valid(&doc, surface);
        let other = get_json(&app, &format!("{prefix}/collections/d-match")).await;
        assert!(other["extent"].get("reference_time").is_none(), "{surface}");
    }
    let mut both = get_json(&app("maps").0, "/base/maps/collections/c-match").await;
    both["extent"]["reference_time"]["trs"] =
        json!("http://www.opengis.net/def/uom/ISO-8601/0/Gregorian");
    let rejected =
        std::panic::catch_unwind(|| schema::assert_dimensions_valid(&both, "trs and definition"));
    assert!(rejected.is_err(), "accepted {}", both["extent"]);
}

#[tokio::test]
async fn common_schema_validation_rejects_broken_nested_responses() {
    let (app, prefix) = app("maps");
    let list = get_json(&app, &format!("{prefix}/collections")).await;
    schema::assert_valid("/collections", &list, "negative-control baseline");
    for (pointer, replacement) in [
        ("/collections/0/id", json!("")),
        ("/collections/0/links/0/href", json!(123)),
        ("/collections/0/extent/spatial/bbox/0", json!([1, 2, 3])),
        (
            "/collections/0/extent/temporal/interval/0/0",
            json!("not-a-date"),
        ),
        (
            "/collections/0/extent/spatial/grid/0/cellsCount",
            json!("80"),
        ),
        ("/numberReturned", json!(-1)),
    ] {
        let mut broken = list.clone();
        *broken.pointer_mut(pointer).expect("fixture field exists") = replacement;
        schema::assert_invalid("/collections", &broken, pointer);
    }
    for pointer in [
        "/collections/0/id",
        "/collections/0/links/0/rel",
        "/collections/0/extent/spatial/grid/0/firstCoordinate",
        "/collections/0/extent/temporal/grid/firstCoordinate",
    ] {
        let mut broken = list.clone();
        let (parent, field) = pointer.rsplit_once('/').unwrap();
        assert!(broken
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field)
            .is_some());
        schema::assert_invalid("/collections", &broken, pointer);
    }
    let mut open_interval = list.clone();
    open_interval["collections"][0]["extent"]["temporal"]["interval"][0][0] = Value::Null;
    schema::assert_valid(
        "/collections",
        &open_interval,
        "OpenAPI nullable interval endpoint",
    );
    schema::assert_invalid("/", &json!({}), "missing landing links");
    schema::assert_invalid("/conformance", &json!({}), "missing conformsTo");
    schema::assert_invalid(
        "/collections/{collectionId}",
        &json!({}),
        "missing collection id/links",
    );
}

#[tokio::test]
async fn equivalent_catalogs_filter_before_paging_and_preserve_every_filter() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let doc = get_json(
            &app,
            &format!("{prefix}/collections?{FILTERS}&limit=1&offset=1"),
        )
        .await;
        assert_eq!(doc["numberMatched"], 3, "{surface}");
        for rel in ["self", "next", "prev", "alternate"] {
            assert!(link(&doc, rel).contains("query=%2Bweather%20-wind"));
        }
        assert_eq!(doc["numberReturned"], 1);
        assert_eq!(doc["collections"][0]["id"], "d-match");
        let next = get_json(&app, link(&doc, "next")).await;
        assert_eq!(next["numberMatched"], 3);
        assert_eq!(next["collections"][0]["id"], "e-unknown");
        assert!(!next["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["rel"] == "next"));
        let prev = get_json(&app, link(&doc, "prev")).await;
        assert_eq!(prev["collections"][0]["id"], "c-match");
        let alternate = link(&doc, "alternate");
        assert!(alternate.contains("f=html"));
        let (status, headers, html) = get(&app, alternate, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert!(html.contains("d-match?f=html"));
        assert!(!html.contains("c-match?f=html"));
        assert!(html.contains("RaDaR%20%26%20hail"));
        assert!(html.contains("offset=2"));
    }
}

#[tokio::test]
async fn query_text_semantics_and_encoding_agree_on_every_surface() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        for (query, expected) in [
            (
                "query=radar%20%2Bweather%20-old",
                vec!["a-outside", "c-match", "d-match", "e-unknown"],
            ),
            (
                "query=radar%20%2Bweather%20-old,wind",
                vec!["a-outside", "c-match", "d-match", "e-unknown", "f-wind"],
            ),
            ("query=-radar", vec!["f-wind"]),
            (
                "query=weather%20%2BradAR%20-old",
                vec!["a-outside", "c-match", "d-match", "e-unknown"],
            ),
            ("query=c-match", vec!["c-match"]),
            (
                "query=radar+%2Bweather+-old",
                vec!["a-outside", "c-match", "d-match", "e-unknown"],
            ),
            // An unencoded + means a space in a form query, not an operator.
            ("query=radar+weather", vec![]),
            ("q=radar&query=wind", vec![]),
            (
                "q=radar%09%26%20%20hail",
                vec!["a-outside", "b-old", "c-match", "d-match", "e-unknown"],
            ),
            (
                "query=radar%09%26%20%20hail",
                vec!["a-outside", "b-old", "c-match", "d-match", "e-unknown"],
            ),
            ("q=adar%20%26%20hail", vec![]),
            ("query=adar%20%26%20hail", vec![]),
        ] {
            let doc = get_json(&app, &format!("{prefix}/collections?{query}")).await;
            let ids: Vec<_> = doc["collections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected, "{surface}: {query}");
            assert_eq!(doc["numberMatched"], expected.len());
            let replay = get_json(&app, link(&doc, "self")).await;
            assert_eq!(replay["collections"], doc["collections"]);
        }
    }
}

/// WIS2 discovery (#1356): on every surface a classified collection's
/// description and its `/collections` entry carry the same `themes` and one
/// `describedby` link to its WCMP2 record in the surface's catalogue, and
/// `q` and `query` find it by its topic or a broader one.
#[tokio::test]
async fn wis2_topics_and_records_are_described_and_searchable_on_every_surface() {
    let themes = json!([{
        "scheme": "https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline",
        "concepts": [{
            "id": "weather/prediction/forecast/medium-range/deterministic/global",
            "title": "A prediction system that covers the entire globe",
            "url": "https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline/weather/prediction/forecast/medium-range/deterministic/global"
        }]
    }]);
    let record = json!({
        "href": format!(
            "{CATALOGUE}/collections/wis2-discovery-metadata/items/urn:wmo:md:int-ecmwf:aifs:oper:forecast"
        ),
        "rel": "describedby", "type": "application/geo+json",
        "title": "WIS2 discovery metadata (WCMP2): urn:wmo:md:int-ecmwf:aifs:oper:forecast"
    });
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let detail = get_json(&app, &format!("{prefix}/collections/c-match")).await;
        let list = get_json(&app, &format!("{prefix}/collections")).await;
        let entry = |id: &str| {
            list["collections"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["id"] == id)
                .unwrap()
                .clone()
        };
        for (what, doc) in [("detail", &detail), ("entry", &entry("c-match"))] {
            assert_eq!(doc["themes"], themes, "{surface} {what}");
            let records: Vec<&Value> = doc["links"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|l| l["rel"] == "describedby")
                .collect();
            assert_eq!(records, [&record], "{surface} {what}");
        }
        assert!(entry("d-match").get("themes").is_none(), "{surface}");
        for (query, expected) in [
            ("q=weather/prediction", vec!["c-match"]),
            (
                "q=weather%2Fprediction%2Fforecast%2Fmedium-range",
                vec!["c-match"],
            ),
            ("q=weather/predictio", vec![]),
            ("query=%2Bradar%20%2Bmedium-range", vec!["c-match"]),
        ] {
            let doc = get_json(&app, &format!("{prefix}/collections?{query}")).await;
            let ids: Vec<_> = doc["collections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected, "{surface}: {query}");
        }
    }
}

#[tokio::test]
async fn unsupported_duplicate_and_invalid_parameters_return_structured_400() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        for query in [
            "parent=x",
            "descendants=immediate",
            // `sortby` sorts by title or id only; nothing says when a
            // collection's data last changed (#1141).
            "sortby=-updated",
            "sortby=title,",
            "filter=true",
            "query=radar&query=wind",
            "query=radar&%71uery=wind",
            "query=",
            "query=radar,,wind",
            "query=radar%20%2B",
            "query=radar%20-%20hail",
            "sd=1000",
            "resolution=1",
            "typo=1",
            "limit=1&limit=2",
            "q=radar&%71=hail",
            "limit=0",
            "offset=-1",
            "bbox=1,2,3",
            "bbox-crs=EPSG:3857",
            "datetime=invalid",
            "f=xml",
        ] {
            let (status, headers, body) =
                get(&app, &format!("{prefix}/collections?{query}"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{surface} {query}: {body}");
            assert!(headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("application/json"));
            let error: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(error["code"], "BadRequest");
            assert!(!error["description"].as_str().unwrap().is_empty());
        }
    }
}

/// A request that asked for HTML, with `f=html` or a browser's `Accept`,
/// gets each error as a page with the same status on every API; any other
/// request gets the JSON body (#1132).
#[tokio::test]
async fn html_requests_get_errors_as_pages_on_every_surface() {
    let media = |headers: &HeaderMap| headers[header::CONTENT_TYPE].to_str().unwrap().to_owned();
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let catalog = format!("href=\"https://example.test{prefix}/collections?f=html\"");
        // 400: the catalog form again, holding the value, the field marked.
        for (url, accept) in [
            (
                format!("{prefix}/collections?datetime=yesterday&f=html"),
                None,
            ),
            (
                format!("{prefix}/collections?datetime=yesterday"),
                Some("text/html,*/*;q=0.8"),
            ),
        ] {
            let (status, headers, html) = get(&app, &url, accept).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{surface} {url}");
            assert!(media(&headers).starts_with("text/html"), "{surface} {url}");
            assert!(
                html.contains("aria-errormessage=\"datetime-error\""),
                "{surface}: {html}"
            );
            assert!(html.contains("value=\"yesterday\""), "{surface}");
        }
        // The same 400 without `f` or a browser's Accept: the JSON body.
        let url = format!("{prefix}/collections?datetime=yesterday");
        for accept in [None, Some("application/json")] {
            let (status, headers, body) = get(&app, &url, accept).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{surface} {accept:?}");
            assert!(
                media(&headers).starts_with("application/json"),
                "{surface} {accept:?}"
            );
            let error: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(error["code"], "BadRequest", "{surface}");
        }
        // A bad `f` is no HTML request: the JSON 400 names the first fault
        // in the order it always has, the parameters before the format.
        let (status, _, body) =
            get(&app, &format!("{prefix}/collections?f=xml&typo=1"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{surface}");
        assert!(body.contains("'typo'"), "{surface}: {body}");
        // 404: a page with a way back to the catalog, for `f=html` and for
        // a browser's Accept with no `f`; JSON otherwise.
        let url = format!("{prefix}/collections/nope");
        for (url, accept) in [
            (format!("{url}?f=html"), None),
            (
                url.clone(),
                Some("text/html,application/xhtml+xml,*/*;q=0.8"),
            ),
        ] {
            let (status, headers, html) = get(&app, &url, accept).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{surface} {accept:?}");
            assert!(
                media(&headers).starts_with("text/html"),
                "{surface} {accept:?}"
            );
            assert!(html.contains("HTTP 404"), "{surface}");
            assert!(html.contains(&catalog), "{surface}: {html}");
        }
        let (status, headers, body) = get(&app, &url, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{surface}");
        assert!(media(&headers).starts_with("application/json"), "{surface}");
        let error: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(error["code"], "NotFound", "{surface}");
    }

    // Features items: the data request form again, the field marked; a
    // feature that is not there links back to its collection.
    for surface in ["features", "shared"] {
        let (app, prefix) = app(surface);
        let items = format!("{prefix}/collections/c-match/items");
        let (status, headers, html) = get(&app, &format!("{items}?bbox=1,2,3&f=html"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{surface}");
        assert!(media(&headers).starts_with("text/html"));
        assert!(
            html.contains("aria-errormessage=\"bbox-error\""),
            "{surface}: {html}"
        );
        assert!(html.contains("value=\"1,2,3\""), "{surface}");
        assert!(html.contains("This request could not run."), "{surface}");
        // No response to date or page.
        assert!(!html.contains("Response generated"), "{surface}");
        assert!(!html.contains("Next page"), "{surface}");
        let (status, headers, _) = get(&app, &format!("{items}?bbox=1,2,3"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(media(&headers).starts_with("application/json"));
        // A bad `f` with a bad parameter: that parameter's JSON 400 first.
        for url in [
            format!("{items}?f=xml&limit=x"),
            format!("{items}/missing?f=xml&typo=1"),
        ] {
            let (status, headers, body) = get(&app, &url, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{surface} {url}");
            assert!(media(&headers).starts_with("application/json"));
            assert!(!body.contains("xml"), "{surface} {url}: {body}");
        }
        let (status, _, html) = get(&app, &format!("{items}/missing?f=html"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{surface}");
        assert!(
            html.contains(&format!(
                "href=\"https://example.test{prefix}/collections/c-match?f=html\">← Back to c-match"
            )),
            "{surface}: {html}"
        );
    }

    // Resources served only as JSON answer `f=html` with the 400 naming
    // JSON, as the legend does, and serve JSON to everyone else. Their
    // OpenAPI declares that `f` and that 400.
    let tms = "/tileMatrixSets/{tileMatrixSetId}";
    for (surface, path, template) in [
        ("tiles", "/tileMatrixSets", None),
        ("tiles", "/collections/c-match/tiles", None),
        (
            "tiles",
            "/collections/c-match/tiles/WebMercatorQuad",
            Some("/collections/c-match/tiles/{tileMatrixSetId}"),
        ),
        ("vector-tiles", "/tileMatrixSets/WebMercatorQuad", Some(tms)),
        ("maps", "/collections/c-match/styles", None),
        ("shared", "/tileMatrixSets", None),
        ("shared", "/tileMatrixSets/WebMercatorQuad", Some(tms)),
        ("shared", "/collections/c-match/styles", None),
        ("shared", "/collections/c-match/map/tiles", None),
        (
            "shared",
            "/collections/c-match/map/tiles/WebMercatorQuad",
            Some("/collections/c-match/map/tiles/{tileMatrixSetId}"),
        ),
    ] {
        let (app, prefix) = app(surface);
        let api = get_json(&app, &format!("{prefix}/api")).await;
        let key = format!(
            "{}{}",
            prefix.strip_prefix("/base").unwrap(),
            template.unwrap_or(path)
        );
        let operation = &api["paths"][&key]["get"];
        let f = operation["parameters"]
            .as_array()
            .and_then(|parameters| parameters.iter().find(|p| p["name"] == "f"));
        assert_eq!(
            f.map(|f| f["schema"]["enum"].clone()),
            Some(json!(["json", "application/json"])),
            "{surface} {key}"
        );
        let rejected = &operation["responses"]["400"]["content"];
        assert!(rejected["application/json"].is_object(), "{surface} {key}");
        assert!(rejected["text/html"].is_object(), "{surface} {key}");
        let url = format!("{prefix}{path}");
        let (status, headers, html) = get(&app, &format!("{url}?f=html"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{surface} {path}: {html}");
        assert!(media(&headers).starts_with("text/html"), "{surface} {path}");
        assert!(html.contains("Supported: json"), "{surface} {path}: {html}");
        let (status, headers, body) = get(&app, &url, Some("text/html")).await;
        assert_eq!(status, StatusCode::OK, "{surface} {path}: {body}");
        assert!(
            media(&headers).starts_with("application/json"),
            "{surface} {path}"
        );
        // Its handler reads no query, so it takes `f` and nothing else:
        // another parameter, or `f` twice, is the JSON 400 naming `f`,
        // never a 200 that ignored it (#1123).
        for (query, description) in [
            (
                "f=json&datetime=2024-01-01T00:00:00Z",
                "Unknown query parameter 'datetime'. Supported: f",
            ),
            (
                "f=json&f=json",
                "Failed to deserialize query string: duplicate field `f`",
            ),
        ] {
            let (status, headers, body) = get(&app, &format!("{url}?{query}"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{surface} {path}?{query}");
            assert!(
                media(&headers).starts_with("application/json"),
                "{surface} {path}?{query}"
            );
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                body,
                json!({"code": "BadRequest", "description": description}),
                "{surface} {path}?{query}"
            );
        }
    }
}

/// The routes that read no query string answer a parameter they do not take
/// with the JSON 400 naming `f`, the one they take (#1123): `/api` keeps
/// serving its one representation whatever `f` says. A tile path segment
/// that is not a number is the JSON 400 naming it, never the framework's
/// plain-text one; tiles outside the matrix keep their 400 and 404.
#[tokio::test]
async fn query_less_routes_and_tile_paths_answer_the_json_400() {
    async fn bad_request(app: &Router, url: &str) -> String {
        let (status, headers, body) = get(app, url, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}: {body}");
        assert!(
            headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("application/json"),
            "{url}"
        );
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["code"], "BadRequest", "{url}");
        body["description"].as_str().unwrap().to_owned()
    }

    for surface in SURFACES {
        let (app, prefix) = app(surface);
        for query in ["", "?f=json", "?f=html"] {
            let (status, _, _) = get(&app, &format!("{prefix}/api{query}"), None).await;
            assert_eq!(status, StatusCode::OK, "{surface} /api{query}");
        }
        assert_eq!(
            bad_request(&app, &format!("{prefix}/api?f=json&limit=1")).await,
            "Unknown query parameter 'limit'. Supported: f",
            "{surface}"
        );
    }

    let c = "/collections/c-match";
    for (surface, path, description) in [
        (
            "tiles",
            format!("{c}/tiles/WebMercatorQuad/abc/0/0"),
            "Invalid tileMatrix 'abc': must be a zoom level, an integer from 0 to 24",
        ),
        (
            "tiles",
            format!("{c}/tiles/WebMercatorQuad/0/x/0?f=mvt"),
            "Invalid tileRow 'x': must be a row index of the tile matrix, a non-negative integer",
        ),
        (
            "tiles",
            format!("{c}/styles/default/tiles/WebMercatorQuad/0/0/-1"),
            "Invalid tileCol '-1': must be a column index of the tile matrix, a non-negative integer",
        ),
        (
            "shared",
            format!("{c}/map/tiles/WebMercatorQuad/99999999999/0/0"),
            "Invalid tileMatrix '99999999999': must be a zoom level, an integer from 0 to 24",
        ),
        (
            "shared",
            format!("{c}/styles/default/map/tiles/WebMercatorQuad/0/1.5/0"),
            "Invalid tileRow '1.5': must be a row index of the tile matrix, a non-negative integer",
        ),
        (
            "shared",
            format!("{c}/tiles/WebMercatorQuad/0/0/abc"),
            "Invalid tileCol 'abc': must be a column index of the tile matrix, a non-negative integer",
        ),
    ] {
        let (app, prefix) = app(surface);
        let url = format!("{prefix}{path}");
        assert_eq!(bad_request(&app, &url).await, description, "{url}");
    }
    let (app, prefix) = app("tiles");
    let tiles = format!("{prefix}{c}/tiles/WebMercatorQuad");
    assert_eq!(
        bad_request(&app, &format!("{tiles}/25/0/0")).await,
        "Zoom level 25 exceeds maximum of 24"
    );
    let (status, _, body) = get(&app, &format!("{tiles}/0/1/0"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// The landing page, conformance and collection operations document the
/// JSON 400 an unsupported or repeated `f` gets, as EDR's do (#1123).
#[tokio::test]
async fn metadata_operations_document_the_format_400() {
    for surface in ["maps", "tiles", "features", "shared"] {
        let (app, prefix) = app(surface);
        let api = get_json(&app, &format!("{prefix}/api")).await;
        let m = prefix.strip_prefix("/base").unwrap();
        let mut paths = vec![
            format!("{m}/"),
            format!("{m}/conformance"),
            format!("{m}/collections/c-match"),
        ];
        if surface == "shared" {
            paths.push("/collections/{collectionId}".into());
        }
        for path in paths {
            let rejected = &api["paths"][&path]["get"]["responses"]["400"];
            assert_eq!(
                rejected["content"]["application/json"]["schema"]["required"],
                json!(["code", "description"]),
                "{surface} {path}"
            );
            assert!(
                rejected["content"]["text/html"].is_object(),
                "{surface} {path}"
            );
        }
        let (status, _, body) = get(&app, &format!("{prefix}/conformance?f=xml"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{surface}: {body}");
    }
}

#[tokio::test]
async fn accept_negotiated_html_has_explicit_format_navigation() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let (status, headers, html) = get(
            &app,
            &format!("{prefix}/collections?{FILTERS}&limit=1"),
            Some("text/html"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers
            .get_all(header::VARY)
            .iter()
            .any(|v| v.to_str().unwrap().eq_ignore_ascii_case("accept")));
        // Follow real rendered links with no Accept header.
        let marker = "href=\"";
        let links: Vec<_> = html
            .split(marker)
            .skip(1)
            .map(|s| s.split('"').next().unwrap().replace("&amp;", "&"))
            .collect();
        let next = links
            .iter()
            .find(|l| l.contains("offset=1") && l.contains("f=html"))
            .unwrap();
        let (_, headers, next_html) = get(&app, next, None).await;
        assert!(headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert!(next_html.contains("d-match?f=html"));
        let json_link = links.iter().find(|l| l.contains("f=json")).unwrap();
        let doc = get_json(&app, json_link).await;
        assert_eq!(doc["numberMatched"], 3);
        assert_eq!(doc["collections"][0]["id"], "c-match");
    }
}

/// The ids of an HTML catalog page's rows, in order.
fn row_ids(html: &str) -> Vec<String> {
    html.split("<article class=\"collection-row\">")
        .skip(1)
        .map(|row| {
            row.split("<span class=\"mono\">")
                .nth(1)
                .unwrap()
                .split('<')
                .next()
                .unwrap()
                .to_owned()
        })
        .collect()
}

/// An HTML catalog without `limit` is a page of 24 collections by title,
/// with a next link; JSON still lists every collection, by id. The HTML
/// page's JSON switch spells out its size and order, so it names the same
/// 24 collections in the same order (#1141).
#[tokio::test]
async fn html_catalog_pages_24_by_title_while_json_lists_all_by_id() {
    for surface in SURFACES {
        let (app, prefix) = app_over(surface, numbered_catalog(30));
        let (status, _, html) = get(&app, &format!("{prefix}/collections?f=html"), None).await;
        assert_eq!(status, StatusCode::OK, "{surface}");
        let rows = row_ids(&html);
        // Titles run opposite to ids: "Collection 00" is c-29.
        let by_title: Vec<String> = (6..30).rev().map(|i| format!("c-{i:02}")).collect();
        assert_eq!(rows, by_title, "{surface}");
        assert!(html.contains("<h2 id=\"results-count\">30 matching collections</h2>"));
        let next = html
            .split("rel=\"next\" href=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("a next link")
            .replace("&amp;", "&");
        assert!(next.contains("offset=24"), "{surface}: {next}");
        assert!(!next.contains("limit="), "{surface}: {next}");
        assert!(!next.contains("sortby="), "{surface}: {next}");
        let (_, _, rest) = get(&app, &next, None).await;
        assert_eq!(
            row_ids(&rest),
            ["c-05", "c-04", "c-03", "c-02", "c-01", "c-00"]
        );
        // A cleared page-size field is no limit either.
        let (_, _, cleared) = get(&app, &format!("{prefix}/collections?limit=&f=html"), None).await;
        assert_eq!(row_ids(&cleared).len(), 24, "{surface}");
        // A browser negotiates HTML with no `f`: the same defaults, and its
        // next link adds neither a page size nor an order.
        let (status, headers, browser) = get(
            &app,
            &format!("{prefix}/collections"),
            Some("text/html,application/xhtml+xml,*/*;q=0.8"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{surface}");
        assert!(headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert_eq!(row_ids(&browser), by_title, "{surface}");
        let browser_next = browser
            .split("rel=\"next\" href=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("a next link")
            .replace("&amp;", "&");
        assert!(
            browser_next.contains("offset=24"),
            "{surface}: {browser_next}"
        );
        assert!(
            !browser_next.contains("limit="),
            "{surface}: {browser_next}"
        );
        assert!(
            !browser_next.contains("sortby="),
            "{surface}: {browser_next}"
        );

        let json_link = html
            .split("id=\"json-link\" href=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap()
            .replace("&amp;", "&");
        assert!(json_link.contains("limit=24"), "{surface}: {json_link}");
        assert!(json_link.contains("sortby=title"), "{surface}: {json_link}");
        let ids = |doc: &Value| -> Vec<String> {
            doc["collections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            ids(&get_json(&app, &json_link).await),
            by_title,
            "{surface}"
        );

        let all = get_json(&app, &format!("{prefix}/collections")).await;
        assert_eq!(all["numberReturned"], 30, "{surface}");
        let by_id: Vec<String> = (0..30).map(|i| format!("c-{i:02}")).collect();
        assert_eq!(ids(&all), by_id, "{surface}");
        // JSON's HTML alternate is the same 30, by id.
        let (_, _, alternate) = get(&app, link(&all, "alternate"), None).await;
        assert_eq!(row_ids(&alternate), by_id, "{surface}");

        // sortby orders either representation.
        let sorted = get_json(&app, &format!("{prefix}/collections?sortby=-title&limit=2")).await;
        assert_eq!(ids(&sorted), ["c-00", "c-01"], "{surface}");
        assert!(link(&sorted, "next").contains("sortby=-title"), "{surface}");
        let (_, _, html) = get(
            &app,
            &format!("{prefix}/collections?sortby=id&f=html"),
            None,
        )
        .await;
        assert_eq!(row_ids(&html), by_id[..24], "{surface}");
        assert!(html.contains("<option value=\"id\" selected>ID A–Z</option>"));
    }
}

#[tokio::test]
async fn metadata_and_search_use_the_same_temporal_extent() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let detail = get_json(&app, &format!("{prefix}/collections/b-old")).await;
        assert!(detail["extent"]["temporal"]["interval"][0][0]
            .as_str()
            .unwrap()
            .starts_with("2023-"));
        if ["features", "vector-tiles"].contains(surface) {
            assert!(detail["extent"]["temporal"].get("grid").is_none());
        }
        let doc = get_json(
            &app,
            &format!("{prefix}/collections?datetime=2024-01-01T00%3A30%3A00Z"),
        )
        .await;
        assert!(
            !doc["collections"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["id"] == "b-old"),
            "{surface}"
        );
        assert!(doc["collections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "e-unknown"));
        let listed = get_json(&app, &format!("{prefix}/collections")).await;
        let old = listed["collections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "b-old")
            .unwrap();
        assert_eq!(old, &detail);
        assert_eq!(detail["keywords"], json!(["weather"]));
        // The data provider (#325), Common Part 2's member on every surface.
        assert_eq!(
            detail["attribution"], "<a href=\"https://met.example/\">Met &amp; Co</a>",
            "{surface}"
        );
        assert_eq!(detail["attributionMediaType"], "text/html", "{surface}");
        assert_eq!(
            link(&detail, "license"),
            "https://spdx.org/licenses/CC-BY-4.0.html"
        );
        // The shared license link has a `type` on every surface (EDR 1.2
        // `/req/core/rc-collection-info-links` B: all links do).
        let license = detail["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["rel"] == "license")
            .unwrap();
        assert_eq!(license["type"], "text/html", "{surface}");
        if *surface == "edr" {
            for l in detail["links"].as_array().unwrap() {
                assert!(l["type"].is_string(), "{l}");
            }
        }
        let (status, headers, _) = get(&app, link(&detail, "alternate"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
    }
}

#[tokio::test]
async fn openapi_and_conformance_are_consistent_across_surfaces() {
    let mut baseline = None;
    let mut classes_baseline = None;
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let api = get_json(&app, &format!("{prefix}/api")).await;
        let path = format!("{}/collections", prefix.strip_prefix("/base").unwrap());
        let operation = &api["paths"][&path]["get"];
        let success = &operation["responses"]["200"]["content"];
        assert!(success["application/json"].is_object());
        assert!(success["text/html"].is_object());
        assert_eq!(
            operation["responses"]["400"]["content"]["application/json"]["schema"]["required"],
            json!(["code", "description"])
        );
        let params = &operation["parameters"];
        let parameters = params.as_array().unwrap();
        assert_eq!(parameters.len(), 9);
        let limit = parameters.iter().find(|p| p["name"] == "limit").unwrap();
        assert_eq!(limit["schema"]["default"], 1000);
        assert_eq!(limit["schema"]["maximum"], 1000);
        for name in ["bbox", "q", "query", "sortby"] {
            let p = parameters.iter().find(|p| p["name"] == name).unwrap();
            assert_eq!(p["schema"]["type"], "array");
            assert_eq!(p["style"], "form");
            assert_eq!(p["explode"], false);
        }
        if let Some(ref baseline) = baseline {
            assert_eq!(params, baseline);
        }
        baseline = Some(params.clone());
        let conformance = get_json(&app, &format!("{prefix}/conformance")).await;
        let common = |scheme: &str| -> Vec<String> {
            let prefix = format!("{scheme}://www.opengis.net/spec/ogcapi-common-");
            conformance["conformsTo"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| s.starts_with(&prefix))
                .map(str::to_owned)
                .collect()
        };
        // Common Part 3 is about a collection's own schemas: `/features`
        // alone has one for every collection, its sortables (#683).
        let (schemas, shared): (Vec<String>, Vec<String>) = common("http")
            .into_iter()
            .partition(|class| class.contains("ogcapi-common-3/"));
        let part_3: &[&str] = if *surface == "features" {
            &[
                "http://www.opengis.net/spec/ogcapi-common-3/1.0/conf/schemas",
                "http://www.opengis.net/spec/ogcapi-common-3/1.0/conf/sortables",
            ]
        } else {
            &[]
        };
        assert_eq!(schemas, part_3, "{surface}");
        assert_eq!(shared.len(), 6);
        assert!(!shared.iter().any(|c| c.contains("common-4")));
        if let Some(ref baseline) = classes_baseline {
            assert_eq!(&shared, baseline);
        }
        classes_baseline = Some(shared);
        // EDR 1.2's `/req/core/conformance` A names two of them with
        // `https://`, so EDR alone adds those forms (#979).
        let https: &[&str] = if *surface == "edr" {
            &[
                "https://www.opengis.net/spec/ogcapi-common-1/1.0/conf/core",
                "https://www.opengis.net/spec/ogcapi-common-2/1.0/conf/collections",
            ]
        } else {
            &[]
        };
        assert_eq!(common("https"), https, "{surface}");
        let doc = get_json(&app, &format!("{prefix}/collections?limit=9999")).await;
        assert!(link(&doc, "self").contains("limit=1000"));
        assert_eq!(doc["numberReturned"], 6);
        let empty = get_json(&app, &format!("{prefix}/collections?offset=999")).await;
        assert_eq!(empty["numberMatched"], 6);
        assert_eq!(empty["numberReturned"], 0);
    }
}

#[tokio::test]
async fn workbench_exposes_supported_queries_and_same_resource_json_on_every_surface() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let (status, _, html) = get(
            &app,
            &format!("{prefix}/collections?{FILTERS}&limit=1&offset=1&f=html"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for control in [
            "q", "query", "bbox", "datetime", "sortby", "limit", "offset",
        ] {
            assert!(
                html.contains(&format!("name=\"{control}\""))
                    || html.contains(&format!("data-param=\"{control}\"")),
                "{surface}: {control}"
            );
        }
        for unsupported in ["sd", "resolution", "parent", "depth"] {
            assert!(!html.contains(&format!("name=\"{unsupported}\"")));
            assert!(!html.contains(&format!("data-param=\"{unsupported}\"")));
        }
        let target = html
            .split("id=\"json-link\" href=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .replace("&amp;", "&");
        let doc = get_json(&app, &target).await;
        assert_eq!(doc["collections"][0]["id"], "d-match");
        assert_eq!(doc["numberMatched"], 3);
        assert!(target.starts_with(BASE));
        assert!(html.contains("id=\"theme\""));
        let (_, _, detail) = get(&app, &format!("{prefix}/collections/d-match?f=html"), None).await;
        assert!(detail.contains("Coverage &amp; metadata"));
        assert!(detail.contains("2024-01-01"));
        assert!(detail.contains("Back to collections"));
    }
}

/// Common Part 1 Req 13 names the registered conformance relation; Features
/// and EDR (and their test suites) require the short `conformance`/`data`.
/// Every landing page carries both, pointing at the same resources. Its
/// HTML link table lists the two forms in one row and every link's type
/// (#1131: the landings once dropped the type, leaving the column empty).
#[tokio::test]
async fn landing_pages_advertise_short_and_registered_relations() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let doc = get_json(&app, &prefix).await;
        let (status, _, html) = get(&app, &format!("{prefix}?f=html"), None).await;
        assert_eq!(status, StatusCode::OK, "{surface}: {html}");
        // The JSON names its HTML form, as the HTML names the JSON (#307).
        let alternate: Vec<_> = doc["links"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["rel"] == "alternate")
            .collect();
        assert_eq!(alternate.len(), 1, "{surface}");
        assert_eq!(alternate[0]["type"], "text/html", "{surface}");
        let href = alternate[0]["href"].as_str().unwrap();
        // `nest` here serves the root without its slash only; the server, both.
        let (path, query) = href.split_once("/?").unwrap();
        let (status, headers, page) = get(&app, &format!("{path}?{query}"), None).await;
        assert_eq!(status, StatusCode::OK, "{surface}: {href}");
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(page, html, "{surface}: {href}");
        for (short, registered) in [
            ("conformance", api_common::rel::CONFORMANCE),
            ("data", api_common::rel::DATA),
        ] {
            let href = link(&doc, short);
            assert_eq!(href, link(&doc, registered), "{surface}");
            assert_eq!(
                html.matches(&format!("href=\"{href}\"")).count(),
                1,
                "{surface}: one row for {href}"
            );
            assert!(
                html.contains(&format!(
                    "<td><code>{short}</code><code>{registered}</code></td>"
                )),
                "{surface}: {html}"
            );
        }
        for media_type in doc["links"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|l| l["type"].as_str())
        {
            assert!(
                html.contains(&format!("<td>{}</td>", ds_core::html::escape(media_type))),
                "{surface}: {media_type}"
            );
        }
    }
}

/// Tiles Req 13: each registered `tilesets-*` relation must lead to tilesets
/// of the kind it names. A collection serving map and vector tiles lists one
/// tileset per tiling scheme and kind, each linking only tiles of its kind
/// and, as `self`, a resource of its own with that tileset's metadata
/// (Tiles Req 10 B, abstract test A.9; #793).
#[tokio::test]
async fn mixed_tile_collections_list_a_tileset_per_kind() {
    let (app, prefix) = app("tiles");
    let api = get_json(&app, &format!("{prefix}/api")).await;
    let mut resources = std::collections::HashSet::new();
    let doc = get_json(&app, &format!("{prefix}/collections/c-match")).await;
    for (relation, data_type, media_type) in [
        (api_common::rel::TILESETS_MAP, "map", "image/png"),
        (
            api_common::rel::TILESETS_VECTOR,
            "vector",
            "application/vnd.mapbox-vector-tile",
        ),
    ] {
        let list = get_json(&app, link(&doc, relation)).await;
        let typed: Vec<_> = list["tilesets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["dataType"] == data_type)
            .collect();
        assert_eq!(typed.len(), 2, "one {data_type} tileset per tiling scheme");
        for tileset in typed {
            let items: Vec<_> = tileset["links"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|l| l["rel"] == "item")
                .collect();
            assert!(!items.is_empty());
            assert!(items.iter().all(|l| l["type"] == media_type), "{tileset}");
            let own = link(tileset, "self");
            assert!(resources.insert(own.to_owned()), "{own} names two tilesets");
            assert_eq!(&get_json(&app, own).await, tileset, "{own}");
            let (resource, scheme) = own.rsplit_once('/').unwrap();
            assert!(resource.ends_with("/tiles"), "{own}");
            let path = resource.strip_prefix(BASE).unwrap();
            assert!(
                api["paths"][format!("{path}/{{tileMatrixSetId}}")].is_object(),
                "{path} is not in /api"
            );
            let (status, _, _) = get(&app, &format!("{resource}/no{scheme}"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
    assert_eq!(resources.len(), 4);
}

/// Every advertised JSON link below `BASE` that is not a URI template.
fn json_links(doc: &Value, out: &mut Vec<String>) {
    match doc {
        Value::Array(values) => values.iter().for_each(|v| json_links(v, out)),
        Value::Object(map) => {
            if let (Some(href), Some(_)) = (map.get("href").and_then(Value::as_str), map.get("rel"))
            {
                let media = map.get("type").and_then(Value::as_str).unwrap_or("");
                if href.starts_with(BASE)
                    && media.contains("json")
                    && map.get("templated") != Some(&json!(true))
                {
                    out.push(href.to_owned());
                }
            }
            map.values().for_each(|v| json_links(v, out));
        }
        _ => {}
    }
}

/// Maps, Tiles and Features build every link from their router's mount
/// (#789): relocated below another prefix, each advertised JSON resource —
/// feature items included — must still resolve and stay on that mount.
/// Cross-API links target the per-API Tiles service.
#[tokio::test]
async fn relocated_apis_advertise_only_resolvable_links_on_their_mount() {
    let (configs, _, maps, features) = catalog();
    let tiles = tiles_state(configs.clone(), maps.clone(), features.clone(), false);
    let app = Router::new()
        .nest(
            "/base/relocated/maps",
            api_maps::router_at(maps_state(configs.clone(), maps), "/relocated/maps"),
        )
        .nest(
            "/base/relocated/tiles",
            api_tiles::router_at(tiles.clone(), "/relocated/tiles"),
        )
        .nest(
            "/base/relocated/features",
            api_features::router_at(features_state(configs, features), "/relocated/features"),
        )
        .nest("/base/tiles", api_tiles::router(tiles));
    let legacy_tiles = format!("{BASE}{}/", api_common::mounts::TILES);
    for mount in ["/relocated/maps", "/relocated/tiles", "/relocated/features"] {
        let own = format!("{BASE}{mount}/");
        let mut queue = vec![own.clone()];
        let mut seen = std::collections::HashSet::new();
        while let Some(url) = queue.pop() {
            if !seen.insert(url.clone()) {
                continue;
            }
            assert!(
                url.starts_with(&own) || url.starts_with(&legacy_tiles),
                "{mount} advertised a link outside its mount: {url}"
            );
            // The server trims trailing slashes before routing; so does the crawl.
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            let path = path.trim_end_matches('/');
            let target = if query.is_empty() {
                path.to_owned()
            } else {
                format!("{path}?{query}")
            };
            let doc = get_json(&app, &target).await;
            assert_registered_relations_only(&url, &doc);
            let mut links = Vec::new();
            json_links(&doc, &mut links);
            queue.extend(links);
        }
        for resource in ["/conformance", "/collections", "/collections/c-match"] {
            assert!(
                seen.iter()
                    .any(|u| u.split('?').next() == Some(&format!("{own}{}", &resource[1..]))),
                "{mount}: crawl never reached {resource}; visited {seen:?}"
            );
        }
        let api = get_json(&app, &format!("{own}api")).await;
        assert!(
            api["paths"]
                .as_object()
                .unwrap()
                .keys()
                .all(|path| path.starts_with(mount)),
            "{mount}: OpenAPI paths must include the mount"
        );
    }
}

/// The server trims trailing slashes before routing; so does a crawl.
fn routable(url: &str) -> String {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let path = path.trim_end_matches('/');
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

/// Follow every advertised JSON link below `BASE` from `start`, returning each
/// visited URL with its document. Every link must resolve.
async fn crawl(app: &Router, start: &str) -> Vec<(String, Value)> {
    let mut queue = vec![start.to_owned()];
    let mut seen = std::collections::HashSet::new();
    let mut visited = Vec::new();
    while let Some(url) = queue.pop() {
        if !seen.insert(url.clone()) {
            continue;
        }
        let doc = get_json(app, &routable(&url)).await;
        let mut links = Vec::new();
        json_links(&doc, &mut links);
        queue.extend(links);
        visited.push((url, doc));
    }
    visited
}

/// #1608: every HTML page of every surface runs under the policy it is sent
/// with, its errors and the unknown path's included; Swagger UI keeps its own
/// and JSON has none. The links' base is another origin than the page's, as
/// with a `base_url` set and the page opened at `localhost`.
#[tokio::test]
async fn html_pages_run_under_their_policy_on_every_surface() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let app = api_common::csp::html_pages(app, |_| BASE.into());
        let catalog = get_json(&app, &format!("{prefix}/collections")).await;
        let mut pages = vec![
            prefix.clone(),
            format!("{prefix}/conformance"),
            format!("{prefix}/collections"),
            format!("{prefix}/collections?datetime=yesterday"),
            format!("{prefix}/collections/nope"),
        ];
        for collection in catalog["collections"].as_array().unwrap() {
            let id = collection["id"].as_str().unwrap();
            pages.push(format!("{prefix}/collections/{id}"));
            if matches!(*surface, "features" | "shared") {
                pages.push(format!("{prefix}/collections/{id}/items"));
                pages.push(format!("{prefix}/collections/{id}/items/f-1"));
            }
        }
        let mut maps = 0;
        for page in &pages {
            let sep = if page.contains('?') { '&' } else { '?' };
            let url = format!("{page}{sep}f=html");
            let (_, headers, html) = get(&app, &url, None).await;
            assert!(html.starts_with("<!DOCTYPE html>"), "{surface} {url}");
            page_policy::assert_page_runs_under_its_policy(&url, &headers, &html);
            maps += usize::from(html.contains("maplibre-gl.js"));
        }
        assert!(maps > 0, "{surface}: no page with a map");
        let (_, headers, _) = get(&app, &format!("{prefix}/collections"), None).await;
        assert!(headers.get("content-security-policy").is_none());
        let (_, headers, _) = get(&app, &format!("{prefix}/api/docs"), None).await;
        assert_eq!(
            headers["content-security-policy"],
            ds_core::openapi::SWAGGER_UI_CSP,
            "{surface}"
        );
    }
}

/// Common Part 2 §6.2 and #789: one landing page, conformance declaration,
/// OpenAPI document and catalog, each collection advertising every access
/// mechanism its blocks serve — map, map tilesets (Tiles Table 8
/// `…/map/tiles`), vector tilesets (`…/tiles`) and feature items.
#[tokio::test]
async fn shared_root_composes_maps_tiles_and_features_over_one_catalog() {
    let (app, prefix) = app("shared");
    let landing = get_json(&app, &prefix).await;
    // Features and EDR require the short `conformance`/`data` next to the
    // registered forms; every other relation is registered-only.
    for (short, registered, target) in [
        ("conformance", api_common::rel::CONFORMANCE, "/conformance"),
        ("data", api_common::rel::DATA, "/collections"),
    ] {
        assert_eq!(link(&landing, short), format!("{BASE}{target}"));
        assert_eq!(link(&landing, short), link(&landing, registered));
    }
    assert_eq!(
        link(&landing, api_common::rel::TILING_SCHEMES),
        format!("{BASE}/tileMatrixSets")
    );
    assert_eq!(link(&landing, "service-desc"), format!("{BASE}/api"));
    let classes = get_json(&app, &format!("{prefix}/conformance")).await["conformsTo"].clone();
    for class in [
        "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/core",
        "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/geodata-tilesets",
        "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/mvt",
        "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/core",
        "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/geojson",
        "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/html",
        "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/oas30",
        "http://www.opengis.net/spec/ogcapi-features-2/1.0/conf/crs",
    ] {
        assert!(
            classes.as_array().unwrap().iter().any(|c| c == class),
            "{class}"
        );
    }
    let doc = get_json(&app, &format!("{prefix}/collections/c-match")).await;
    assert_eq!(link(&doc, "self"), format!("{BASE}/collections/c-match"));
    assert_eq!(
        link(&doc, api_common::rel::MAP),
        format!("{BASE}/collections/c-match/map")
    );
    assert_eq!(
        link(&doc, api_common::rel::TILESETS_MAP),
        format!("{BASE}/collections/c-match/map/tiles")
    );
    assert_eq!(
        link(&doc, api_common::rel::TILESETS_VECTOR),
        format!("{BASE}/collections/c-match/tiles")
    );
    // Features Part 1 §7.13.2: the ETS takes the GeoJSON `items` link.
    let items = |media_type: &str| {
        doc["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["rel"] == "items" && l["type"] == media_type)
            .unwrap_or_else(|| panic!("no {media_type} items link"))["href"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        items("application/geo+json"),
        format!("{BASE}/collections/c-match/items")
    );
    assert_eq!(
        items("text/html"),
        format!("{BASE}/collections/c-match/items?f=html")
    );
    assert_eq!(doc["itemType"], "feature");
    // Maps describes the fields it shares with Tiles and Features (first
    // block wins): a map collection with feature items is still a map.
    assert_eq!(doc["dataType"], "map");
    assert!(doc["crs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "http://www.opengis.net/def/crs/EPSG/0/3067"));
    assert!(doc.get("tileMatrixSetLinks").is_none());
    let (status, _, _) = get(&app, &format!("{prefix}/collections/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Common metadata is cacheable and revalidates (matrix note [3] fixed here).
    let (_, headers, _) = get(&app, &format!("{prefix}/collections"), None).await;
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    assert!(headers.contains_key(header::CACHE_CONTROL));
    let revalidated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{prefix}/collections"))
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
    // The HTML workspace belongs to the shared root, with one root crumb.
    let (_, _, html) = get(&app, &format!("{prefix}/collections/c-match?f=html"), None).await;
    assert!(html.contains("id=\"map-controls\""));
    assert!(html.contains(&format!(
        "<a class=\"btn\" href=\"{BASE}/api/docs\">API reference ↗</a>"
    )));
    let crumbs = html.split("id=\"breadcrumbs\"").nth(1).unwrap();
    let crumbs = crumbs.split("</nav>").next().unwrap();
    assert_eq!(
        crumbs.matches(&format!("href=\"{BASE}/?f=html\"")).count(),
        1
    );
}

/// Every link the shared root advertises resolves; every tileset (list entry
/// or resource) validates against the pinned TMS 2.0 tileset schema and names
/// its own `self` resource, and every tiling scheme validates as a TMS.
#[tokio::test]
async fn shared_root_links_resolve_and_tilesets_validate_against_tms_2() {
    let (app, _) = app("shared");
    let visited = crawl(&app, &format!("{BASE}/")).await;
    let mut tilesets = 0;
    for (url, doc) in &visited {
        assert!(url.starts_with(BASE), "{url}");
        let entries: Vec<&Value> = match doc.get("tilesets") {
            Some(list) => list.as_array().unwrap().iter().collect(),
            None if doc.get("dataType").is_some() && doc.get("tileMatrixSetURI").is_some() => {
                vec![doc]
            }
            None => vec![],
        };
        for tileset in entries {
            tms::assert_tileset(tileset, url);
            assert!(
                tileset["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|l| l["rel"] == "self"),
                "{url}: shared-root tilesets each have their own resource"
            );
            tilesets += 1;
        }
        if url.contains("/tileMatrixSets/") {
            tms::assert_tile_matrix_set(doc, url);
        }
    }
    // Map, styled-map-free fixture: 6 collections × (map + vector lists and
    // resources) × 2 tiling schemes.
    assert!(
        tilesets >= 6 * 2 * 2 * 2,
        "crawl reached {tilesets} tilesets"
    );
    // Negative control: the validator is not vacuous.
    assert!(!tms::is_valid_tileset(&json!({"dataType": "map"})));
    for (url, doc) in &visited {
        assert_registered_relations_only(url, doc);
    }
}

/// Maps and Tiles advertise their relations in the registered OGC form only;
/// the pre-#789 short forms (`map`, `styles`, `legend`, `tiling-schemes`,
/// `tiles`) are gone on every surface.
fn assert_registered_relations_only(url: &str, doc: &Value) {
    let text = doc.to_string();
    for short in ["map", "styles", "legend", "tiling-schemes", "tiles"] {
        assert!(
            !text.contains(&format!("\"rel\":\"{short}\"")),
            "{url} advertises the short `{short}` relation"
        );
    }
}

/// Per-API Tiles tilesets satisfy the same TMS 2.0 schema.
#[tokio::test]
async fn per_api_tilesets_validate_against_tms_2() {
    for surface in ["tiles", "vector-tiles"] {
        let (app, prefix) = app(surface);
        let list = get_json(&app, &format!("{prefix}/collections/c-match/tiles")).await;
        for tileset in list["tilesets"].as_array().unwrap() {
            tms::assert_tileset(tileset, surface);
        }
        let tms = get_json(&app, &format!("{prefix}/tileMatrixSets/WebMercatorQuad")).await;
        tms::assert_tile_matrix_set(&tms, surface);

        // Negative controls: the schemas' `uri` format is asserted.
        let malformed = "http://www.opengis.net/def/tilematrixset/OGC/1.0/Web Mercator Quad";
        let mut tileset = list["tilesets"][0].clone();
        assert!(tileset["tileMatrixSetURI"].is_string(), "{surface}");
        tileset["tileMatrixSetURI"] = malformed.into();
        assert!(!tms::is_valid_tileset(&tileset), "{surface}");
        let mut matrix_set = tms;
        assert!(matrix_set["uri"].is_string(), "{surface}");
        matrix_set["uri"] = malformed.into();
        assert!(!tms::is_valid_tile_matrix_set(&matrix_set), "{surface}");
    }
}

/// The shared OpenAPI document is valid OpenAPI 3.0, its operation ids are
/// unique, and blocks agree on every component they both define (the
/// composer keeps the first).
#[tokio::test]
async fn shared_openapi_is_valid_and_blocks_agree_on_shared_components() {
    let (app, prefix) = app("shared");
    let doc = get_json(&app, &format!("{prefix}/api")).await;
    openapi_schema::assert_valid(&doc, "shared root");
    let mut ids = std::collections::HashSet::new();
    for item in doc["paths"].as_object().unwrap().values() {
        for operation in item.as_object().unwrap().values() {
            let id = operation["operationId"].as_str().unwrap();
            assert!(ids.insert(id.to_owned()), "duplicate operationId {id}");
        }
    }
    for path in [
        "/collections/c-match/items",
        "/collections/c-match/items/{featureId}",
        "/collections/c-match/sortables",
        "/collections/c-match/map",
        "/collections/c-match/map/tiles/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}",
        "/collections/c-match/styles/{styleId}/map/tiles",
        "/collections/c-match/tiles/{tileMatrixSetId}",
        "/tileMatrixSets/{tileMatrixSetId}",
        "/collections/{collectionId}",
    ] {
        assert!(doc["paths"].get(path).is_some(), "{path}");
    }
    use api_common::shared::BuildingBlock;
    let (configs, _, maps, features) = catalog();
    let maps_fragment =
        api_maps::MapsBlock::new(maps_state(configs.clone(), maps.clone())).openapi("");
    let tiles_fragment =
        api_tiles::TilesBlock::new(tiles_state(configs.clone(), maps, features.clone(), false))
            .openapi("");
    let features_fragment =
        api_features::FeaturesBlock::new(features_state(configs, features)).openapi("");
    let fragments = [&maps_fragment, &tiles_fragment, &features_fragment];
    for (i, later) in fragments.iter().enumerate() {
        for earlier in &fragments[..i] {
            for (section, entries) in &later.components {
                for (name, definition) in entries.as_object().unwrap() {
                    if let Some(existing) =
                        earlier.components.get(section).and_then(|m| m.get(name))
                    {
                        assert_eq!(existing, definition, "{section}/{name} differs");
                    }
                }
            }
        }
    }
    // Every Features component the shared document references exists there.
    let text = doc.to_string();
    for reference in text.split("\"$ref\":\"#").skip(1) {
        let pointer = reference.split('"').next().unwrap();
        assert!(doc.pointer(pointer).is_some(), "dangling $ref #{pointer}");
    }
}

/// Features Part 1 §7.1 scopes its requirements to feature collections, and
/// the Features test suite skips entries without a GeoJSON `items` link:
/// only collections with a feature engine get `itemType` and `items`, and
/// their items resolve at the shared root with shared-root links (#789).
#[tokio::test]
async fn shared_root_serves_items_only_for_feature_collections() {
    let (configs, edr, maps, mut features) = catalog();
    features.remove("a-outside");
    let router = api_common::shared::router(shared_api_over((configs, edr, maps, features)));
    let app = Router::new().nest("/base", router);

    let maps_only = get_json(&app, "/base/collections/a-outside").await;
    assert!(maps_only.get("itemType").is_none(), "{maps_only}");
    assert!(!maps_only["links"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["rel"] == "items"));
    let (status, _, _) = get(&app, "/base/collections/a-outside/items", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Likewise the Sortables resource (#683), which is why this root does not
    // declare its class: that one wants the link on all collections.
    let sortables = "http://www.opengis.net/def/rel/ogc/1.0/sortables";
    let has_link = |c: &Value| {
        let mut links = c["links"].as_array().unwrap().iter();
        links.any(|l| l["rel"] == sortables)
    };
    assert!(!has_link(&maps_only));
    let (status, _, _) = get(&app, "/base/collections/a-outside/sortables", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(has_link(&get_json(&app, "/base/collections/c-match").await));
    let (status, headers, body) = get(&app, "/base/collections/c-match/sortables", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/schema+json");
    let schema: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        schema["$id"],
        format!("{BASE}/collections/c-match/sortables")
    );
    let conformance = get_json(&app, "/base/conformance").await;
    assert!(!conformance.to_string().contains("/conf/sortables"));
    // Part 8 Sorting depends on that class, so it is not declared either; a
    // `sortby` is read by its rules all the same. The fixture sorts on
    // nothing, so a conforming value gets as far as that.
    assert!(!conformance.to_string().contains("ogcapi-features-8"));
    for (value, problem) in [
        ("+name", "does not support sorting"),
        ("%2Bname", "does not support sorting"),
        ("%20name", "contains a space"),
    ] {
        let url = format!("/base/collections/c-match/items?sortby={value}");
        let (status, _, body) = get(&app, &url, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert!(body.contains(problem), "{value}: {body}");
    }
    let listed = get_json(&app, "/base/collections").await;
    let feature_collections = listed["collections"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["itemType"] == "feature")
        .count();
    assert_eq!(feature_collections, 5);

    let url = "/base/collections/c-match/items?limit=5";
    let (status, headers, body) = get(&app, url, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers[header::CONTENT_TYPE], "application/geo+json");
    let items: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(items["type"], "FeatureCollection");
    assert_eq!(items["numberReturned"], 1);
    assert!(link(&items, "self").starts_with(&format!("{BASE}/collections/c-match/items?")));
    let feature = &items["features"][0];
    // Representation links carry the format they name (`?f=json`).
    let without_query = |href: &str| href.split('?').next().unwrap().to_owned();
    assert_eq!(
        without_query(link(feature, "self")),
        format!("{BASE}/collections/c-match/items/f-1")
    );
    assert_eq!(
        without_query(link(feature, "collection")),
        format!("{BASE}/collections/c-match")
    );
    let item = get_json(&app, "/base/collections/c-match/items/f-1").await;
    assert_eq!(item["properties"]["name"], "Fixture");
    let (status, _, _) = get(&app, "/base/collections/c-match/items/missing", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Items keep their conditional GET at the shared root (#499).
    assert!(headers.contains_key(header::CACHE_CONTROL));
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    let revalidated = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(url)
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);

    // The HTML items page navigates the shared root.
    let (status, headers, html) = get(&app, "/base/collections/c-match/items?f=html", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert!(html.contains(&format!("{BASE}/collections/c-match?f=html")));
    assert!(!html.contains(&format!("{BASE}/features/collections")));
}

/// Where Maps and Features both describe a collection, the shared root keeps
/// Maps' extent (block order) and discovery follows the advertised extent,
/// never feature bounds the description does not show. A collection that
/// only Features serves gets Features' extent and `crs` list, CRS84 storage
/// and `dataType: vector`.
#[tokio::test]
async fn shared_root_extent_precedence_matches_discovery() {
    let (configs, _, mut maps, mut features) = catalog();
    // Feature bounds unlike the map's: elsewhere, and a year earlier.
    features.insert(
        "d-match".into(),
        Arc::new(Fixture {
            bbox: Some([0.0, 0.0, 1.0, 1.0]),
            time: Some((
                instant("2022-01-01T00:00:00Z"),
                instant("2022-01-02T00:00:00Z"),
            )),
            times: vec![],
            vertical: None,
            parameters: vec![],
            native_crs: "CRS:84",
            native_grid: None,
            runs: vec![],
        }),
    );
    // `f-wind` is served by Features alone: no map, no tiles.
    maps.remove("f-wind");
    let mut tile_features = features.clone();
    tile_features.remove("f-wind");
    let api = api_common::shared::SharedApi::new(
        "",
        vec![
            Arc::new(api_maps::MapsBlock::new(maps_state(
                configs.clone(),
                maps.clone(),
            ))),
            Arc::new(api_tiles::TilesBlock::new(tiles_state(
                configs.clone(),
                maps,
                tile_features,
                false,
            ))),
            Arc::new(api_features::FeaturesBlock::new(features_state(
                configs, features,
            ))),
        ],
        vec![],
    );
    let app = Router::new().nest("/base", api_common::shared::router(api));

    let both = get_json(&app, "/base/collections/d-match").await;
    assert_eq!(
        both["extent"]["spatial"]["bbox"],
        json!([[21.0, 61.0, 29.0, 69.0]])
    );
    let start = |doc: &Value| {
        instant(
            doc["extent"]["temporal"]["interval"][0][0]
                .as_str()
                .unwrap(),
        )
    };
    assert_eq!(start(&both), instant("2024-01-01T00:00:00Z"));
    assert_eq!(both["itemType"], "feature");
    let ids = |doc: Value| -> Vec<String> {
        doc["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let in_2022 = ids(get_json(&app, "/base/collections?datetime=2022-01-01T12%3A00%3A00Z").await);
    assert!(!in_2022.contains(&"d-match".to_owned()), "{in_2022:?}");
    let near_null_island = ids(get_json(&app, "/base/collections?bbox=0.2,0.2,0.8,0.8").await);
    assert!(near_null_island.contains(&"a-outside".to_owned()));
    assert!(
        !near_null_island.contains(&"d-match".to_owned()),
        "{near_null_island:?}"
    );

    let crs84 = "http://www.opengis.net/def/crs/OGC/1.3/CRS84";
    let features_only = get_json(&app, "/base/collections/f-wind").await;
    assert_eq!(features_only["dataType"], "vector");
    assert_eq!(features_only["itemType"], "feature");
    assert_eq!(features_only["storageCrs"], crs84);
    assert_eq!(
        features_only["crs"],
        json!(api_features::crs::supported_uris())
    );
    assert!(!features_only["links"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["rel"] == api_common::rel::MAP));
    assert_eq!(start(&features_only), instant("2024-01-01T00:00:00Z"));
}

/// A map collection on a projected grid (engine-netcdf's MEPS, #1067:
/// `native_crs = "LCC"`, 949 × 1069 cells of 2.5 km on a Lambert
/// conformal conic) advertises neither a `storageCrs` nor a standard
/// `grid`, which would be in degrees without one; its grid is the
/// `meteocore:nativeGrid` member, CRS as WKT2 (#1237). A grid whose source
/// states EPSG:3067, the `storageCrs` it already advertises, also gets the
/// standard `storageCrsBbox` and a `grid` in metres. Neither changes
/// `storageCrs` or `crs`, and both descriptions validate, on every map
/// surface.
#[tokio::test]
async fn native_grids_are_described_without_changing_storage_crs() {
    let (mut configs, _, mut maps, features) = catalog();
    let meps = NativeGrid::new(
        ds_core::geo::Crs::LambertConformalConic {
            lat1: 63.3_f64.to_radians(),
            lat2: 63.3_f64.to_radians(),
            lat0: 63.3_f64.to_radians(),
            lon0: 15.0_f64.to_radians(),
            false_e: 0.0,
            false_n: 0.0,
            radius: Some(6_371_000.0),
        },
        None,
        [949, 1069],
        [-1_060_084.0, -1_332_469.0],
        [2500.0, 2500.0],
    );
    let tm35fin = NativeGrid::new(
        ds_core::geo::Crs::TransverseMercator {
            lat0: 0.0,
            lon0: 27.0_f64.to_radians(),
            k0: 0.9996,
            false_e: 500_000.0,
            false_n: 0.0,
            figure: ds_core::geo::Ellipsoid::WGS84,
        },
        Some(3067),
        [480, 360],
        [-196_000.0, 6_255_000.0],
        [2500.0, 5000.0],
    );
    for (id, native_crs, native_grid) in [
        ("g-projected", "LCC", meps),
        ("g-tm35fin", "EPSG:3067", tm35fin),
    ] {
        let mut config = configs["c-match"].clone();
        config.id = id.into();
        configs.insert(config.id.clone(), config);
        maps.insert(
            id.into(),
            Arc::new(Fixture {
                bbox: Some([-18.1, 49.8, 54.2, 75.2]),
                time: Some((
                    instant("2024-01-01T00:00:00Z"),
                    instant("2024-01-01T01:00:00Z"),
                )),
                times: vec![
                    instant("2024-01-01T00:00:00Z"),
                    instant("2024-01-01T01:00:00Z"),
                ],
                vertical: None,
                parameters: vec![],
                native_crs,
                native_grid,
                runs: vec![],
            }),
        );
    }
    let surfaces = [
        (
            api_maps::router(maps_state(configs.clone(), maps.clone())),
            "/base/maps",
        ),
        (
            api_tiles::router(tiles_state(
                configs.clone(),
                maps.clone(),
                features.clone(),
                false,
            )),
            "/base/tiles",
        ),
        (
            api_common::shared::router(shared_api_over((configs, HashMap::new(), maps, features))),
            "/base",
        ),
    ];
    let tm35 = "http://www.opengis.net/def/crs/EPSG/0/3067";
    for (router, prefix) in surfaces {
        let app = Router::new().nest(prefix, router);
        let url = format!("{prefix}/collections/g-projected");
        let projected = get_json(&app, &url).await;
        schema::assert_valid("/collections/{collectionId}", &projected, &url);
        assert!(projected.get("storageCrs").is_none(), "{url}: {projected}");
        let spatial = &projected["extent"]["spatial"];
        assert!(spatial.get("grid").is_none(), "{url}: {projected}");
        assert!(
            spatial.get("storageCrsBbox").is_none(),
            "{url}: {projected}"
        );
        assert!(spatial["bbox"].is_array(), "{url}");
        let member = &spatial["meteocore:nativeGrid"];
        assert!(
            member["crs"]
                .as_str()
                .is_some_and(|crs| crs.starts_with("PROJCRS[\"Lambert conformal conic\",")),
            "{url}: {member}"
        );
        assert_eq!(member["cellsCount"], json!([949, 1069]), "{url}");
        assert_eq!(member["resolution"], json!([2500.0, 2500.0]), "{url}");
        assert_eq!(member["unit"], "m", "{url}");
        assert!(
            !projected["crs"].to_string().contains("PROJCRS"),
            "{url}: no WKT among the output CRSs"
        );

        let url = format!("{prefix}/collections/g-tm35fin");
        let registered = get_json(&app, &url).await;
        schema::assert_valid("/collections/{collectionId}", &registered, &url);
        assert_eq!(registered["storageCrs"], tm35, "{url}");
        let spatial = &registered["extent"]["spatial"];
        assert_eq!(
            spatial["storageCrsBbox"],
            json!([[-196_000.0, 6_255_000.0, 1_004_000.0, 8_055_000.0]]),
            "{url}"
        );
        assert_eq!(spatial["grid"][0]["firstCoordinate"], -194_750.0, "{url}");
        assert_eq!(
            spatial["grid"][1]["relativeBounds"],
            json!([-2500.0, 2500.0]),
            "{url}"
        );
        assert_eq!(spatial["meteocore:nativeGrid"]["crs"], tm35, "{url}");

        // A CRS84 grid keeps its degree grid and gets no member.
        let crs84 = get_json(&app, &format!("{prefix}/collections/c-match")).await;
        assert!(crs84["storageCrs"].is_string(), "{prefix}: {crs84}");
        assert!(
            crs84["extent"]["spatial"]["grid"].is_array(),
            "{prefix}: {crs84}"
        );
        assert!(crs84["extent"]["spatial"]
            .get("meteocore:nativeGrid")
            .is_none());
    }
}

/// ets-ogcapi-features10 reads the `limit`, `bbox` and `datetime` definitions
/// of each items operation: both surfaces declare them as Features Part 1
/// does, `style: form` and `explode: false` included.
#[tokio::test]
async fn items_parameters_follow_features_part_1_on_both_surfaces() {
    for surface in ["features", "shared"] {
        let (app, prefix) = app(surface);
        let api = get_json(&app, &format!("{prefix}/api")).await;
        let mount = prefix.strip_prefix("/base").unwrap();
        let operation = &api["paths"][format!("{mount}/collections/c-match/items")]["get"];
        let parameter = |name: &str| -> Value {
            operation["parameters"]
                .as_array()
                .unwrap_or_else(|| panic!("{surface}: no items operation"))
                .iter()
                .map(|p| match p["$ref"].as_str() {
                    Some(r) => api.pointer(r.strip_prefix('#').unwrap()).unwrap().clone(),
                    None => p.clone(),
                })
                .find(|p| p["name"] == name)
                .unwrap_or_else(|| panic!("{surface}: no {name}"))
        };
        for name in ["limit", "bbox", "datetime"] {
            let p = parameter(name);
            assert_eq!(p["in"], "query", "{surface} {name}");
            assert_eq!(p["required"], false, "{surface} {name}");
            assert_eq!(p["style"], "form", "{surface} {name}");
            assert_eq!(p["explode"], false, "{surface} {name}");
        }
        let limit = parameter("limit")["schema"].clone();
        assert_eq!(limit["type"], "integer");
        let (min, default, max) = (
            limit["minimum"].as_i64().unwrap(),
            limit["default"].as_i64().unwrap(),
            limit["maximum"].as_i64().unwrap(),
        );
        assert!(1 <= min && min <= default && default <= max, "{limit}");
        let bbox = parameter("bbox")["schema"].clone();
        assert_eq!(bbox["type"], "array");
        assert_eq!(
            (bbox["minItems"].clone(), bbox["maxItems"].clone()),
            (json!(4), json!(6))
        );
        assert_eq!(bbox["items"]["type"], "number");
        assert_eq!(parameter("datetime")["schema"]["type"], "string");
        // Features Part 2 declares both as a URI string, form, not exploded.
        for name in ["crs", "bbox-crs"] {
            let p = parameter(name);
            assert_eq!(p["schema"], json!({"type": "string", "format": "uri"}));
            assert_eq!(
                (p["in"].clone(), p["style"].clone(), p["explode"].clone()),
                (json!("query"), json!("form"), json!(false)),
                "{surface} {name}"
            );
        }
        let item = &api["paths"][format!("{mount}/collections/c-match/items/{{featureId}}")]["get"];
        assert!(
            item["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| p["$ref"].as_str())
                .any(|r| api.pointer(r.strip_prefix('#').unwrap()).unwrap()["name"] == "crs"),
            "{surface}: the item operation takes crs"
        );
    }
}

/// Features Part 2: a feature collection's `crs` list is exactly the set its
/// `/items` accepts in `crs` and `bbox-crs` (#685) — on `/features`, at the
/// shared root where Maps' output CRSs describe the collection, and at a shared
/// root where vector Tiles (CRS84 and Web Mercator tile matrix sets) come
/// before Features.
#[tokio::test]
async fn feature_collection_crs_lists_are_exactly_what_items_accepts() {
    let vector_shared = {
        let (configs, _, maps, features) = catalog();
        let api = api_common::shared::SharedApi::new(
            "",
            vec![
                Arc::new(api_maps::MapsBlock::new(maps_state(
                    configs.clone(),
                    HashMap::new(),
                ))),
                Arc::new(api_tiles::TilesBlock::new(tiles_state(
                    configs.clone(),
                    maps,
                    features.clone(),
                    true,
                ))),
                Arc::new(api_features::FeaturesBlock::new(features_state(
                    configs, features,
                ))),
            ],
            vec![],
        );
        (
            Router::new().nest("/base", api_common::shared::router(api)),
            "/base".to_owned(),
        )
    };
    let crs84 = "http://www.opengis.net/def/crs/OGC/1.3/CRS84";
    let mut accepted = api_features::crs::supported_uris();
    accepted.sort_unstable();
    for (surface, (app, prefix)) in [
        ("features", app("features")),
        ("shared", app("shared")),
        ("vector-shared", vector_shared),
    ] {
        let doc = get_json(&app, &format!("{prefix}/collections/c-match")).await;
        assert_eq!(doc["itemType"], "feature", "{surface}");
        let list: Vec<&str> = doc["crs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        assert_eq!(list[0], crs84, "{surface}: CRS84 is the default");
        let mut sorted = list.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, accepted, "{surface}: {list:?}");
        for crs in list {
            let encoded = crs.replace(':', "%3A").replace('/', "%2F");
            for query in [format!("crs={encoded}"), format!("bbox-crs={encoded}")] {
                let url = format!("{prefix}/collections/c-match/items?{query}");
                let (status, headers, body) = get(&app, &url, None).await;
                assert_eq!(status, StatusCode::OK, "{surface} {url}: {body}");
                let expected = if query.starts_with("crs=") {
                    crs
                } else {
                    crs84
                };
                assert_eq!(headers["content-crs"], format!("<{expected}>"), "{url}");
            }
        }
    }
}

/// Swagger UI groups operations by tag and puts untagged ones in a catch-all
/// "default" group: every operation on every surface carries a tag, and the
/// shared document declares its tags — discovery first, then each collection
/// described by its title.
#[tokio::test]
async fn every_operation_is_tagged_and_shared_tags_are_declared() {
    for surface in SURFACES {
        let (app, prefix) = app(surface);
        let doc = get_json(&app, &format!("{prefix}/api")).await;
        for (path, item) in doc["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                let tags = operation["tags"].as_array();
                assert!(
                    tags.is_some_and(|t| !t.is_empty()),
                    "{surface}: {method} {path} has no tag"
                );
            }
        }
    }
    let (app, prefix) = app("shared");
    let doc = get_json(&app, &format!("{prefix}/api")).await;
    let declared: Vec<&str> = doc["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(declared[0], api_common::openapi_tags::DISCOVERY);
    for item in doc["paths"].as_object().unwrap().values() {
        for operation in item.as_object().unwrap().values() {
            for tag in operation["tags"].as_array().unwrap() {
                assert!(
                    declared.contains(&tag.as_str().unwrap()),
                    "undeclared tag {tag}"
                );
            }
        }
    }
    let wind = doc["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "f-wind")
        .unwrap();
    assert_eq!(wind["description"], "Wind");
    // Shared tile operations join their collection's group.
    assert_eq!(
        doc["paths"]["/collections/c-match/map/tiles"]["get"]["tags"],
        json!(["c-match"])
    );
}

/// A multi-parameter raster advertises its `parameter-name` values in one
/// shape on every Maps and Tiles surface, and every render route declares the
/// selector (#279). Single-parameter collections advertise none.
#[tokio::test]
async fn render_parameters_are_advertised_and_declared_on_every_raster_surface() {
    let mut baseline: Option<Value> = None;
    for surface in ["maps", "tiles", "shared"] {
        let (app, prefix) = app(surface);
        let doc = get_json(&app, &format!("{prefix}/collections/d-match")).await;
        let parameters = &doc["parameter_names"];
        let names: Vec<_> = parameters.as_object().unwrap().keys().collect();
        assert_eq!(names, ["hail", "rain"], "{surface}");
        let rain = &parameters["rain"];
        assert_eq!(rain["type"], "Parameter");
        assert_eq!(rain["observedProperty"]["label"]["en"], "Rain rate");
        assert_eq!(rain["unit"]["symbol"]["value"], "mm/h");
        assert!(parameters["hail"].get("unit").is_none(), "{surface}");
        // A parameter on its own time axis (#819) narrows the collection's.
        assert_eq!(
            rain["extent"]["temporal"]["interval"],
            json!([["2024-01-01T00:00:00+00:00", "2024-01-01T00:20:00+00:00"]]),
            "{surface}"
        );
        assert!(parameters["hail"].get("extent").is_none(), "{surface}");
        if let Some(baseline) = &baseline {
            assert_eq!(parameters, baseline, "{surface}");
        }
        baseline = Some(parameters.clone());
        let list = get_json(&app, &format!("{prefix}/collections")).await;
        for entry in list["collections"].as_array().unwrap() {
            let expected = (entry["id"] == "d-match").then_some(parameters);
            assert_eq!(entry.get("parameter_names"), expected, "{surface}");
        }

        let api = get_json(&app, &format!("{prefix}/api")).await;
        let m = prefix.strip_prefix("/base").unwrap();
        let tile = "{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}";
        let render_paths = match surface {
            "maps" => vec![
                "/collections/d-match/map".to_owned(),
                "/collections/d-match/styles/{styleId}/map".to_owned(),
            ],
            "tiles" => vec![
                format!("/collections/d-match/tiles/{tile}"),
                format!("/collections/d-match/styles/{{styleId}}/tiles/{tile}"),
            ],
            _ => vec![
                "/collections/d-match/map".to_owned(),
                "/collections/d-match/styles/{styleId}/map".to_owned(),
                format!("/collections/d-match/map/tiles/{tile}"),
                format!("/collections/d-match/styles/{{styleId}}/map/tiles/{tile}"),
            ],
        };
        for path in render_paths {
            let operation = &api["paths"][format!("{m}{path}")]["get"];
            let declared = operation["parameters"]
                .as_array()
                .unwrap_or_else(|| panic!("{surface}: no operation at {path}"))
                .iter()
                .map(|p| match p["$ref"].as_str() {
                    Some(r) => api.pointer(r.strip_prefix('#').unwrap()).unwrap(),
                    None => p,
                })
                .any(|p| p["name"] == "parameter-name" && p["in"] == "query");
            assert!(declared, "{surface}: {path} lacks parameter-name");
        }
    }
}

const MAPS_TILESETS: &str = "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/tilesets";
const MAPS_BACKGROUND: &str = "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/background";
const TILES_DATETIME: &str = "http://www.opengis.net/spec/ogcapi-tiles-1/1.0/conf/datetime";

/// [`app`] for a raster surface ("maps", "tiles" or "shared"), every
/// collection with a `default` and a `grayscale` style.
fn styled_app(surface: &str) -> (Router, String) {
    let (configs, _, engines, features) = catalog();
    let style = |name: &str| ds_render::StyleInfo {
        name: name.into(),
        title: name.into(),
        palette: ds_render::builtin_palette_arc("viridis").unwrap(),
        colormap: Arc::new(ds_render::LutColorMap::from_builtin(
            ds_render::BuiltinColormap::Viridis,
            0.0,
            1.0,
        )),
        min: 0.0,
        max: 1.0,
        parameter: None,
        contour: None,
    };
    let styles: HashMap<String, HashMap<String, ds_render::StyleInfo>> = configs
        .keys()
        .map(|id| {
            let named = ["default", "grayscale"].map(|name| (name.to_string(), style(name)));
            (id.clone(), named.into_iter().collect())
        })
        .collect();
    let mut maps = (**maps_state(configs.clone(), engines.clone()).load()).clone();
    maps.styles = styles.clone();
    let maps = Arc::new(ArcSwap::from_pointee(maps));
    let mut tiles =
        (**tiles_state(configs.clone(), engines, features.clone(), false).load()).clone();
    tiles.styles = styles;
    let tiles = Arc::new(ArcSwap::from_pointee(tiles));
    match surface {
        "shared" => {
            let api = api_common::shared::SharedApi::new(
                "",
                vec![
                    Arc::new(api_maps::MapsBlock::new(maps)),
                    Arc::new(api_tiles::TilesBlock::new(tiles)),
                    Arc::new(api_features::FeaturesBlock::new(features_state(
                        configs, features,
                    ))),
                ],
                vec![],
            );
            let router = api_common::shared::router(api);
            (Router::new().nest("/base", router), "/base".into())
        }
        "maps" => (
            Router::new().nest("/base/maps", api_maps::router(maps)),
            "/base/maps".into(),
        ),
        "tiles" => (
            Router::new().nest("/base/tiles", api_tiles::router(tiles)),
            "/base/tiles".into(),
        ),
        _ => unreachable!(),
    }
}

/// Map Tilesets `/req/tilesets/desc-links` on one surface: beside every map
/// resource a collection links (its `map`, and each style's), a
/// `tilesets-map` link to that map's own tiles, `{map}/tiles`, which
/// resolves to a tileset list. The number of map resources checked, or the
/// first that fails.
async fn map_tiles_beside_every_map(app: &Router, prefix: &str) -> Result<usize, String> {
    let link = |links: &Value, rel: &str| {
        links.as_array().and_then(|links| {
            links
                .iter()
                .find(|l| l["rel"] == rel)
                .and_then(|l| l["href"].as_str())
                .map(str::to_owned)
        })
    };
    let list = get_json(app, &format!("{prefix}/collections?limit=1000")).await;
    let mut maps = 0;
    for entry in list["collections"].as_array().unwrap() {
        let doc = get_json(app, &link(&entry["links"], "self").unwrap()).await;
        let id = doc["id"].as_str().unwrap().to_owned();
        let mut resources = vec![(id.clone(), doc["links"].clone())];
        for style in doc["styles"].as_array().into_iter().flatten() {
            resources.push((
                format!("{id} style {}", style["id"]),
                style["links"].clone(),
            ));
        }
        for (what, links) in resources {
            let Some(map) = link(&links, api_common::rel::MAP) else {
                continue;
            };
            maps += 1;
            let expected = format!("{map}/tiles");
            match link(&links, api_common::rel::TILESETS_MAP) {
                Some(tiles) if tiles == expected => {}
                other => return Err(format!("{what}: tilesets-map {other:?}, not {expected}")),
            }
            let tilesets = get_json(app, &expected).await;
            if tilesets["tilesets"].as_array().is_none_or(Vec::is_empty) {
                return Err(format!("{what}: {expected} lists no tileset"));
            }
        }
    }
    Ok(maps)
}

/// #946: a declared class and the resources it requires cannot drift apart.
///
/// - OGC API - Maps "Map Tilesets": declared, every map resource links its
///   own map tiles beside it (the one valid direction; the converse fails on
///   purpose, since Tiles' geodata-tilesets class links `tilesets-map` on
///   `/tiles` without being a Maps class). Only the shared root has
///   `{map}/tiles`: the per-API `/maps` service links map tilesets in
///   `/tiles`, which is why it must not declare the class (#259).
/// - Both classes: the tile operations declare the parameters the class
///   requires, Tiles DateTime `datetime` and `subset` with the standard's
///   schemas on every tile, map and vector (#794), and Map Tilesets Maps'
///   Scaling parameters on map tiles (`/req/tilesets/tiles-parameters`), and
///   the per-API Tiles document stays valid OpenAPI.
/// - OGC API - Maps "Background" (#894): declared wherever Maps serves
///   maps, every map operation declares its four parameters with the
///   standard's schemas, and with Map Tilesets so does every map tile
///   (`/req/tilesets/tiles-parameters`).
#[tokio::test]
async fn declared_map_tile_classes_match_what_each_surface_serves() {
    for surface in ["shared", "maps", "tiles"] {
        let (app, prefix) = styled_app(surface);
        let conformance = get_json(&app, &format!("{prefix}/conformance")).await;
        let declares = |class: &str| {
            conformance["conformsTo"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == class)
        };
        assert_eq!(declares(MAPS_TILESETS), surface == "shared", "{surface}");
        assert_eq!(declares(TILES_DATETIME), surface != "maps", "{surface}");
        assert_eq!(declares(MAPS_BACKGROUND), surface != "tiles", "{surface}");

        let beside = map_tiles_beside_every_map(&app, &prefix).await;
        if declares(MAPS_TILESETS) {
            // Six collections, each with its map and two styled maps.
            assert_eq!(beside, Ok(18), "{surface}");
        }
        if surface == "maps" {
            let error = beside.unwrap_err();
            assert!(error.contains("/tiles/collections/"), "{error}");
        }

        let api = get_json(&app, &format!("{prefix}/api")).await;
        openapi_schema::assert_valid(&api, surface);
        // Every tile operation, map and vector: the shared root's map,
        // styled map and vector tiles, the per-API mixed and styled tiles.
        let tile = "/{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}";
        let tiles: Vec<_> = api["paths"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with(&format!("/tiles{tile}")))
            .collect();
        assert_eq!(
            tiles.len(),
            match surface {
                "maps" => 0,
                "shared" => 18,
                _ => 12,
            },
            "{surface}"
        );
        for (path, item) in tiles {
            let map_tile = surface == "tiles" || path.contains("/map/tiles/");
            let operation = &item["get"];
            let parameter = |name: &str| {
                operation["parameters"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| match p["$ref"].as_str() {
                        Some(r) => api.pointer(r.strip_prefix('#').unwrap()).unwrap(),
                        None => p,
                    })
                    .find(|p| p["name"] == name && p["in"] == "query")
                    .cloned()
            };
            if declares(TILES_DATETIME) {
                // `/req/collections/rc-datetime-definition` A and the Tiles
                // OpenAPI `subset` fragment.
                let datetime = parameter("datetime").unwrap_or_else(|| panic!("{path}"));
                assert_eq!(datetime["schema"], json!({"type": "string"}), "{path}");
                assert_eq!(datetime["style"], "form", "{path}");
                assert_eq!(datetime["explode"], false, "{path}");
                let subset = parameter("subset").unwrap_or_else(|| panic!("{path}"));
                assert_eq!(
                    subset["schema"],
                    json!({"type": "array", "items": {"type": "string"}}),
                    "{path}"
                );
                assert_eq!(subset["style"], "form", "{path}");
                assert_eq!(subset["explode"], false, "{path}");
                assert!(operation["responses"].get("204").is_some(), "{path}");
            }
            if declares(MAPS_TILESETS) && map_tile {
                for name in ["width", "height", "scale-denominator"] {
                    assert!(parameter(name).is_some(), "{path} lacks {name}");
                }
                if declares(MAPS_BACKGROUND) {
                    background_parameters_declared(&parameter, path);
                }
            }
        }
        // Background `/req/background/*-definition` A on every map
        // operation, the collection's and each style's.
        let maps: Vec<_> = api["paths"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with("/map"))
            .collect();
        assert_eq!(
            maps.len(),
            if surface == "tiles" { 0 } else { 12 },
            "{surface}"
        );
        for (path, item) in maps {
            assert!(declares(MAPS_BACKGROUND), "{surface}");
            let parameter = |name: &str| {
                item["get"]["parameters"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| match p["$ref"].as_str() {
                        Some(r) => api.pointer(r.strip_prefix('#').unwrap()).unwrap(),
                        None => p,
                    })
                    .find(|p| p["name"] == name && p["in"] == "query")
                    .cloned()
            };
            background_parameters_declared(&parameter, path);
        }
    }
}

/// The four Background parameters with the schemas OGC 20-058 Requirements
/// 6–9 A give them, found by `parameter` on the operation at `path`.
fn background_parameters_declared(parameter: &dyn Fn(&str) -> Option<Value>, path: &str) {
    for (name, schema) in [
        ("bgcolor", json!({"type": "string", "default": "0xFFFFFF"})),
        ("transparent", json!({"type": "boolean", "default": true})),
        (
            "void-color",
            json!({"type": "string", "default": "0xFFFFFF"}),
        ),
        (
            "void-transparent",
            json!({"type": "boolean", "default": true}),
        ),
    ] {
        let declared = parameter(name).unwrap_or_else(|| panic!("{path} lacks {name}"));
        assert_eq!(declared["schema"], schema, "{path}: {name}");
        assert_eq!(declared["style"], "form", "{path}: {name}");
        assert_eq!(declared["explode"], false, "{path}: {name}");
        assert_eq!(declared["required"], false, "{path}: {name}");
    }
}

// ── X-Forwarded-Prefix (#1403) ───────────────────────────────────────────

/// The public base a gateway at `gw.example.org` exposes this server under:
/// it strips `/open` and says so in `X-Forwarded-Prefix`.
const GATEWAY: &str = "https://gw.example.org/open";

/// The server's APIs as it routes them, `trust_proxy_headers` as given and the
/// static [`BASE`] as fallback: the shared root at `/`, EDR at `/edr`, and
/// the per-API Maps, Tiles and Features services at their mounts.
struct Trusted {
    shared: Router,
    edr: Router,
    per_api: Router,
}

fn trusted_apps(trusted: TrustedProxyHeaders) -> Trusted {
    fn trust<T: Clone>(state: Arc<ArcSwap<T>>, set: impl FnOnce(&mut T)) -> Arc<ArcSwap<T>> {
        let mut inner = T::clone(&state.load());
        set(&mut inner);
        state.store(Arc::new(inner));
        state
    }
    let (configs, edr, maps, features) = catalog();
    let maps_api = trust(maps_state(configs.clone(), maps.clone()), |s| {
        s.trust_proxy_headers = trusted
    });
    let tiles_api = trust(
        tiles_state(configs.clone(), maps, features.clone(), false),
        |s| s.trust_proxy_headers = trusted,
    );
    let features_api = trust(features_state(configs.clone(), features), |s| {
        s.trust_proxy_headers = trusted
    });
    let shared = api_common::shared::SharedApi::new(
        "",
        vec![
            Arc::new(api_maps::MapsBlock::new(maps_api.clone())),
            Arc::new(api_tiles::TilesBlock::new(tiles_api.clone())),
            Arc::new(api_features::FeaturesBlock::new(features_api.clone())),
        ],
        vec![],
    );
    let edr = api_edr::router(Arc::new(ArcSwap::from_pointee(
        api_edr::handlers::EdrState {
            engines: edr,
            feature_engines: HashMap::new(),
            collections: configs,
            discovery: discovery(),
            styles: HashMap::new(),
            base_url: BASE.into(),
            trust_proxy_headers: trusted,
        },
    )));
    Trusted {
        shared: api_common::shared::router(shared),
        edr: Router::new().nest("/edr", edr),
        per_api: Router::new()
            .nest(api_common::mounts::MAPS, api_maps::router(maps_api))
            .nest(api_common::mounts::TILES, api_tiles::router(tiles_api))
            .nest(
                api_common::mounts::FEATURES,
                api_features::router(features_api),
            ),
    }
}

/// GET `path` with `headers` (a repeated name is sent as several lines).
async fn via(apps: &Trusted, path: &str, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let app = if path.starts_with("/edr") {
        &apps.edr
    } else if ["/maps", "/tiles", "/features"]
        .iter()
        .any(|mount| path.starts_with(mount))
    {
        &apps.per_api
    } else {
        &apps.shared
    };
    let mut request = Request::builder().uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// GET `path` as the gateway forwards it: `X-Forwarded-Proto: https`,
/// `X-Forwarded-Host: gw.example.org` and `X-Forwarded-Prefix: prefix`, and
/// a client's own `Forwarded`, passed through, where `apps` ignores it.
async fn via_gateway(apps: &Trusted, path: &str, prefix: &str) -> (StatusCode, String) {
    let headers = [
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "gw.example.org"),
        ("x-forwarded-prefix", prefix),
        ("forwarded", "host=client.invalid;proto=https"),
    ];
    via(apps, path, &headers).await
}

/// Every absolute URL in a JSON document, in any member.
fn absolute_urls(doc: &Value, out: &mut Vec<String>) {
    match doc {
        Value::String(s) if s.starts_with("http://") || s.starts_with("https://") => {
            out.push(s.clone())
        }
        Value::Array(values) => values.iter().for_each(|v| absolute_urls(v, out)),
        Value::Object(map) => map.values().for_each(|v| absolute_urls(v, out)),
        _ => {}
    }
}

/// A server-built URL is under the gateway's prefix: neither the static
/// fallback nor the gateway's host without `/open` leaks.
fn assert_under_gateway(url: &str, context: &str) {
    assert!(
        !url.contains("example.test/base"),
        "{context}: the static base leaked: {url}"
    );
    if url.starts_with("https://gw.example.org") {
        assert!(
            url.starts_with(&format!("{GATEWAY}/")) || url == GATEWAY,
            "{context}: a self-link lost the prefix: {url}"
        );
    }
}

/// The mounts the server serves an OpenAPI document and Swagger UI below.
const API_MOUNTS: [&str; 5] = ["", "/edr", "/maps", "/tiles", "/features"];

/// Behind a gateway that strips `/open` and sends `X-Forwarded-Prefix`,
/// every link the shared root, EDR and the per-API services write — JSON
/// links, URI templates (tilesets), the OpenAPI `servers`, Swagger's spec
/// URL, HTML hrefs, forms and assets — is under
/// `https://gw.example.org/open/`, and following them through the gateway
/// reaches every Common resource.
#[tokio::test]
async fn forwarded_prefix_keeps_every_self_link_under_the_gateway_door() {
    let apps = trusted_apps(TrustedProxyHeaders::XForwarded);
    let mut queue: Vec<String> = API_MOUNTS
        .iter()
        .map(|mount| format!("{GATEWAY}{mount}/"))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut templated = 0;
    while let Some(url) = queue.pop() {
        // The fixture's EDR engines answer metadata only.
        if !seen.insert(url.clone()) || url.contains("/locations") {
            continue;
        }
        // The gateway strips its door's prefix before proxying.
        let path = routable(url.strip_prefix(GATEWAY).unwrap());
        let path = if path.is_empty() {
            "/".to_owned()
        } else {
            path
        };
        let (status, body) = via_gateway(&apps, &path, "/open").await;
        assert_eq!(status, StatusCode::OK, "{url}: {body}");
        let doc: Value = serde_json::from_str(&body).unwrap();
        let mut urls = Vec::new();
        absolute_urls(&doc, &mut urls);
        // A conformance declaration carries no links.
        assert!(
            doc.get("links").is_none() || urls.iter().any(|u| u.starts_with(GATEWAY)),
            "{url} has no self-link"
        );
        for u in &urls {
            assert_under_gateway(u, &url);
            if u.contains("{tileMatrix}") {
                templated += 1;
            }
        }
        let mut links = Vec::new();
        json_links_under(&doc, GATEWAY, &mut links);
        queue.extend(links);
    }
    for mount in API_MOUNTS {
        for resource in [
            "/",
            "/api",
            "/conformance",
            "/collections",
            "/collections/c-match",
        ] {
            assert!(
                seen.iter()
                    .any(|u| u.split('?').next() == Some(&format!("{GATEWAY}{mount}{resource}"))),
                "the crawl never reached {mount}{resource}; visited {seen:?}"
            );
        }
        // The OpenAPI document's server, and Swagger UI's spec URL.
        let (_, body) = via_gateway(&apps, &format!("{mount}/api"), "/open").await;
        let api: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(api["servers"], json!([{"url": GATEWAY}]), "{mount}/api");
        let (status, html) = via_gateway(&apps, &format!("{mount}/api/docs"), "/open").await;
        assert_eq!(status, StatusCode::OK, "{mount}/api/docs");
        let spec = html.split("data-spec-url=\"").nth(1).unwrap();
        assert_eq!(
            spec.split('"').next().unwrap(),
            format!("{GATEWAY}{mount}/api"),
            "{mount}/api/docs"
        );
    }
    assert!(templated > 0, "no tile URL template was checked");

    // The HTML pages: links, forms, scripts and stylesheets.
    for path in [
        "/?f=html",
        "/collections?f=html",
        "/collections/c-match?f=html",
        "/edr?f=html",
        "/edr/collections?f=html",
        "/edr/collections/c-match?f=html",
    ] {
        let (status, html) = via_gateway(&apps, path, "/open").await;
        assert_eq!(status, StatusCode::OK, "{path}: {html}");
        let mut absolute = 0;
        for attr in ["href=\"", "src=\"", "action=\"", "data-copy=\""] {
            for value in html.split(attr).skip(1) {
                let value = value.split('"').next().unwrap();
                assert!(
                    !value.starts_with('/') || value.starts_with("//"),
                    "{path}: root-relative {attr}{value}\" loses the prefix"
                );
                if value.starts_with("http") {
                    assert_under_gateway(value, path);
                    absolute += 1;
                }
            }
        }
        assert!(absolute > 0, "{path}: no absolute link checked");
    }
}

/// Every advertised JSON link below `base` that is not a URI template.
fn json_links_under(doc: &Value, base: &str, out: &mut Vec<String>) {
    match doc {
        Value::Array(values) => values.iter().for_each(|v| json_links_under(v, base, out)),
        Value::Object(map) => {
            if let (Some(href), Some(_)) = (map.get("href").and_then(Value::as_str), map.get("rel"))
            {
                let media = map.get("type").and_then(Value::as_str).unwrap_or("");
                if href.starts_with(base)
                    && media.contains("json")
                    && map.get("templated") != Some(&json!(true))
                {
                    out.push(href.to_owned());
                }
            }
            map.values().for_each(|v| json_links_under(v, base, out));
        }
        _ => {}
    }
}

/// Links of `path` requested with `headers`, which must not carry a prefix.
async fn assert_no_prefix(apps: &Trusted, path: &str, headers: &[(&str, &str)], case: &str) {
    let (status, body) = via(apps, path, headers).await;
    assert_eq!(status, StatusCode::OK, "{case} {path}: {body}");
    let doc: Value = serde_json::from_str(&body).unwrap();
    let own = format!("https://gw.example.org{}", path.trim_end_matches('/'));
    assert!(
        link(&doc, "self").starts_with(&own),
        "{case} {path}: {}",
        link(&doc, "self")
    );
    let mut urls = Vec::new();
    absolute_urls(&doc, &mut urls);
    for u in urls {
        assert!(
            !u.contains("evil") && !u.contains("/open") && !u.contains("/local"),
            "{case} {path}: {u}"
        );
        assert!(!u.contains("example.test/base"), "{case} {path}: {u}");
    }
}

/// An invalid `X-Forwarded-Prefix` is ignored, never echoed, and so is any
/// prefix sent as a list or on two lines: a proxy that adds its prefix to a
/// client's leaves the client's first. The links keep the forwarded origin
/// with no prefix at all.
#[tokio::test]
async fn forged_or_ambiguous_forwarded_prefix_is_ignored() {
    let apps = trusted_apps(TrustedProxyHeaders::XForwarded);
    let paths = ["/", "/collections", "/edr", "/edr/collections"];
    for forged in [
        "/../evil",
        "/a b",
        "//evil.example.com",
        "/open?x",
        "open",
        "/local, /open",
        "/open,/open",
    ] {
        for path in paths {
            let (status, body) = via_gateway(&apps, path, forged).await;
            assert_eq!(status, StatusCode::OK, "{forged} {path}: {body}");
            let headers = [
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "gw.example.org"),
                ("x-forwarded-prefix", forged),
            ];
            assert_no_prefix(&apps, path, &headers, forged).await;
        }
    }
    // A client's line, then the proxy's.
    for path in paths {
        let headers = [
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "gw.example.org"),
            ("x-forwarded-prefix", "/local"),
            ("x-forwarded-prefix", "/open"),
        ];
        assert_no_prefix(&apps, path, &headers, "two lines").await;
    }
}

/// `servers` is there exactly when the default `/` would be wrong: when the
/// base has a path. Without one, a client resolves `/` against the address
/// it used, where a static base can be an unreachable bind address.
#[tokio::test]
async fn openapi_servers_only_when_the_base_has_a_path() {
    let apps = trusted_apps(TrustedProxyHeaders::Any);
    let no_prefix = [
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "gw.example.org"),
    ];
    for mount in API_MOUNTS {
        let (status, body) = via(&apps, &format!("{mount}/api"), &no_prefix).await;
        assert_eq!(status, StatusCode::OK, "{mount}/api: {body}");
        let api: Value = serde_json::from_str(&body).unwrap();
        assert!(
            api.get("servers").is_none(),
            "{mount}/api: {}",
            api["servers"]
        );
    }
    // A static base with a path, without trusting any header: `servers` is
    // that base.
    for surface in SURFACES.iter().filter(|s| **s != "vector-tiles") {
        let (app, prefix) = app(surface);
        let api = get_json(&app, &format!("{prefix}/api")).await;
        assert_eq!(api["servers"], json!([{"url": BASE}]), "{surface}");
    }
}

/// `trust_proxy_headers` names one family (#1609): a client's headers of the
/// other, which its proxy passes through, change no link on any service.
#[tokio::test]
async fn an_untrusted_header_family_never_reaches_a_link() {
    let x_forwarded = [
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "x.example.org"),
        ("x-forwarded-prefix", "/open"),
    ];
    let forwarded = [("forwarded", "host=f.example.org;proto=https")];
    let both: Vec<_> = x_forwarded.into_iter().chain(forwarded).collect();
    for (trusted, base, untrusted) in [
        (
            TrustedProxyHeaders::XForwarded,
            "https://x.example.org/open",
            &forwarded[..],
        ),
        (
            TrustedProxyHeaders::Forwarded,
            "https://f.example.org",
            &x_forwarded[..],
        ),
    ] {
        let apps = trusted_apps(trusted);
        for mount in API_MOUNTS {
            let path = format!("{mount}/collections");
            for (headers, base) in [(&both[..], base), (untrusted, BASE)] {
                let (status, body) = via(&apps, &path, headers).await;
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
                let doc: Value = serde_json::from_str(&body).unwrap();
                let own = doc["links"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|link| link["rel"] == "self")
                    .unwrap();
                let href = own["href"].as_str().unwrap();
                assert!(
                    href.starts_with(&format!("{base}{path}")),
                    "{trusted:?} {path}: {href}"
                );
            }
        }
    }
}
