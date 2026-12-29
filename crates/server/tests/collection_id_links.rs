//! Every link to a collection whose id a URL path cannot carry as it is
//! resolves (#1534): a crawl of the shared OGC API root and of the per-API
//! EDR, Maps, Tiles, Features and WMS services, in JSON and HTML, over a
//! collection of each awkward id. Every URL is an RFC 3986 URI and answers,
//! and none names another collection or a query parameter its route does not
//! take. The OpenAPI path keys are the paths the routes answer.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode, Uri};
use axum::Router;
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature_engine::FeatureEngine;
use ds_core::instances::RunInfo;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};
use ds_core::model::{CoverageResponse, LocationSnapshot};
use engine_csv::{CsvDataStore, CsvEngine};

const BASE: &str = "https://example.test/base";
/// Ids config load accepts, each with the path segment that names it.
const IDS: &[(&str, &str)] = &[
    ("plain-1.0_x~y", "plain-1.0_x~y"),
    ("radar eu", "radar%20eu"),
    ("50%25", "50%2525"),
    ("rain+snow", "rain%2Bsnow"),
    ("sää", "s%C3%A4%C3%A4"),
    ("{z}", "%7Bz%7D"),
    ("a&b\"c<d>'e", "a%26b%22c%3Cd%3E%27e"),
    ("a?b#c", "a%3Fb%23c"),
];

type Interval = Option<(DateTime<Utc>, DateTime<Utc>)>;

/// A station file whose EDR side also has a model run, and a map of one
/// value.
struct Stations(CsvEngine);

fn run() -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse().unwrap()
}

impl EdrEngine for Stations {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        self.0.get_locations()
    }
    fn get_instances(&self) -> Vec<RunInfo> {
        vec![RunInfo {
            reference_time: run(),
            valid_times: vec![run()],
        }]
    }
    fn query_location(
        &self,
        id: &str,
        datetime: Interval,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.0
            .query_location(id, datetime, parameters, z, reference_time)
    }
    fn get_parameters(&self) -> Vec<String> {
        self.0.get_parameters()
    }
    fn get_temporal_extent(&self) -> Interval {
        EdrEngine::get_temporal_extent(&self.0)
    }
    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        EdrEngine::get_spatial_extent(&self.0)
    }
    fn supported_query_types(&self) -> Vec<String> {
        self.0.supported_query_types()
    }
    fn serves_station_series(&self) -> bool {
        self.0.serves_station_series()
    }
    fn query_area(
        &self,
        coords: &str,
        datetime: Interval,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.0
            .query_area(coords, datetime, parameters, z, reference_time)
    }
}

impl MapEngine for Stations {
    fn get_raster_tile(
        &self,
        _: [f64; 4],
        width: u32,
        height: u32,
        _: Option<DateTime<Utc>>,
        _: &OutputCrs,
        _: Option<&str>,
        _: Option<f64>,
        _: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        Ok(RasterTile {
            width,
            height,
            values: RasterValues::F32 {
                data: vec![1.0; width as usize * height as usize],
                nodata: None,
            },
        })
    }
    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some([20.0, 60.0, 30.0, 70.0]),
            times: vec![run()],
            parameter: "temperature".into(),
            unit: "K".into(),
            parameters: Vec::new(),
            vertical: None,
            grid_size: Some([100, 100]),
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

fn stations() -> CsvEngine {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        "location,latitude,longitude,time,temperature\n\
         Alajärvi Möksy,63.0,24.0,2026-01-01T00:00:00Z,-17.9\n\
         Kemi,65.5,24.5,2026-01-01T00:00:00Z,-19\n",
    )
    .unwrap();
    CsvEngine::new(CsvDataStore::load(file.path().to_str().unwrap()).unwrap())
}

/// Every service over one collection `id`, at its mount below [`BASE`].
fn app(id: &str) -> Router {
    let config: CollectionConfig = serde_json::from_value(json!({
        "id": id, "title": "Stations", "description": "Awkward id",
        "apis": ["edr", "features", "maps", "tiles", "wms"],
    }))
    .unwrap();
    let engine = Arc::new(Stations(stations()));
    let collections = || HashMap::from([(id.to_owned(), config.clone())]);
    let ids = || std::iter::once(id.to_owned()).collect();
    let maps = || HashMap::from([(id.to_owned(), engine.clone() as Arc<dyn MapEngine>)]);
    let features = || {
        HashMap::from([(
            id.to_owned(),
            Arc::new(stations()) as Arc<dyn FeatureEngine>,
        )])
    };
    let styles = || {
        let styles = ds_render::StyleContext::with_builtins()
            .collection_styles(&config, None)
            .unwrap();
        HashMap::from([(id.to_owned(), styles)])
    };
    let slots = || Arc::new(tokio::sync::Semaphore::new(4));
    let edr = Arc::new(ArcSwap::from_pointee(api_edr::handlers::EdrState {
        engines: HashMap::from([(id.to_owned(), engine.clone() as Arc<dyn EdrEngine>)]),
        feature_engines: features(),
        collections: collections(),
        discovery: Default::default(),
        styles: HashMap::new(),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
    }));
    let maps_state = Arc::new(ArcSwap::from_pointee(api_maps::MapsState {
        engines: maps(),
        map_tileset_ids: ids(),
        collections: collections(),
        discovery: Default::default(),
        styles: styles(),
        render_semaphore: slots(),
        rendered_cache: Arc::new(ds_render::RenderedCache::new(4)),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
    }));
    let tiles_state = Arc::new(ArcSwap::from_pointee(api_tiles::TilesState {
        map_engines: maps(),
        collections: collections(),
        discovery: Default::default(),
        styles: styles(),
        feature_engines: features(),
        feature_collections: collections(),
        render_semaphore: slots(),
        rendered_cache: Arc::new(ds_render::RenderedCache::new(4)),
        vector_tile_cache: Arc::new(ds_mvt::VectorTileCache::new(4)),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
    }));
    let features_state = Arc::new(ArcSwap::from_pointee(api_features::FeaturesState {
        engines: features(),
        vector_tileset_ids: ids(),
        collection_pages: Default::default(),
        collections: collections(),
        discovery: Default::default(),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
    }));
    let wms = Arc::new(ArcSwap::from_pointee(api_wms::WmsState {
        engines: maps(),
        point_engines: HashMap::new(),
        collections: collections(),
        styles: styles(),
        render_semaphore: slots(),
        rendered_cache: Arc::new(ds_render::RenderedCache::new(4)),
        tile_cache: Arc::new(ds_render::TilePixelCache::new(4)),
        base_url: BASE.into(),
        trust_proxy_headers: Default::default(),
    }));
    let shared = api_common::shared::SharedApi::new(
        "",
        vec![
            Arc::new(api_maps::MapsBlock::new(maps_state.clone())),
            Arc::new(api_tiles::TilesBlock::new(tiles_state.clone())),
            Arc::new(api_features::FeaturesBlock::new(features_state.clone())),
        ],
        vec![],
    );
    let services = Router::new()
        .nest(api_common::mounts::EDR, api_edr::router(edr))
        .nest(api_common::mounts::MAPS, api_maps::router(maps_state))
        .nest(api_common::mounts::TILES, api_tiles::router(tiles_state))
        .nest(
            api_common::mounts::FEATURES,
            api_features::router(features_state),
        )
        .nest(api_common::mounts::WMS, api_wms::router(wms))
        .merge(api_common::shared::router(shared));
    Router::new().nest("/base", services)
}

/// The answer to `url`, a trailing slash trimmed as the server does.
async fn get(app: &Router, url: &str) -> (StatusCode, String) {
    let target = url.strip_prefix("https://example.test").unwrap_or(url);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = path.trim_end_matches('/');
    let uri: Uri = if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
    .parse()
    .unwrap();
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Every character RFC 3986 allows in a URI, and `%` only before two hex
/// digits.
fn is_uri(url: &str) -> bool {
    let bytes = url.as_bytes();
    bytes.iter().enumerate().all(|(i, b)| match b {
        b'%' => bytes
            .get(i + 1..i + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)),
        _ => b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=".contains(b),
    })
}

/// The URLs below [`BASE`] a document names: each quoted string of its JSON,
/// or of its HTML or XML with the entities read, attributes, embedded JSON
/// and cURL examples included. Their variables are filled in.
fn urls(body: &str) -> BTreeSet<String> {
    let text = if serde_json::from_str::<Value>(body).is_ok() {
        body.to_owned()
    } else {
        body.replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&#x27;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    };
    let mut found = BTreeSet::new();
    for quote in ['"', '\''] {
        for part in text.split(&format!("{quote}{BASE}")).skip(1) {
            let end = part.find([quote, '\n']).unwrap_or(part.len());
            let url = format!("{BASE}{}", &part[..end]);
            let url = url
                .replace("{tileMatrixSetId}", "WebMercatorQuad")
                .replace("{tileMatrix}", "3")
                .replace("{tileRow}", "2")
                .replace("{tileCol}", "4");
            // The pages' own scripts and styles are the server's to serve.
            if url.starts_with(&format!("{BASE}/workbench/"))
                || url.starts_with(&format!("{BASE}/preview/"))
            {
                continue;
            }
            // A fragment names a place in the page, not another resource.
            found.insert(url.split('#').next().unwrap().to_owned());
        }
    }
    found
}

/// Whether a 400's body is about a query parameter the route does not take,
/// in the wording of any of the routes.
fn refuses_a_parameter(body: &str) -> bool {
    [
        "Unknown query parameter",
        "Unknown collection query parameter",
        "Unknown cube query parameter",
        "unsupported parameter",
    ]
    .iter()
    .any(|wording| body.contains(wording))
}

/// Crawl every link from every service's landing page and the EDR queries
/// `segment` names; the broken ones with the first page naming them.
async fn broken_links(app: &Router, segment: &str) -> (usize, BTreeMap<String, String>) {
    let edr = format!("{BASE}/edr/collections/{segment}");
    let area =
        "area?coords=POLYGON((20%2060,30%2060,30%2070,20%2070,20%2060))&parameter-name=temperature";
    let mut queue: Vec<(String, String)> = [
        format!("{BASE}/"),
        format!("{BASE}/?f=html"),
        format!("{BASE}/wms?SERVICE=WMS&REQUEST=GetCapabilities"),
        format!("{edr}/{area}&f=html"),
        format!("{edr}/radius?coords=POINT(25%2065)&within=500&within-units=km&f=html"),
        format!("{edr}/radius?f=html"),
        format!("{edr}/locations/Kemi?width=400&height=300&limit=1&f=html"),
        format!("{edr}/locations/Kemi?f=GeoJSON"),
        format!("{edr}/locations/Kemi?f=html"),
        format!("{edr}/instances/2026-01-01T00:00:00Z/{area}&f=html"),
        format!("{edr}/locations?limit=1"),
        format!("{BASE}/features/collections/{segment}/items?limit=1"),
        format!("{BASE}/features/collections/{segment}/items?limit=nope&f=html"),
        format!("{BASE}/collections/{segment}/items?limit=1&f=html"),
        format!("{BASE}/collections/{segment}/map?width=nope&f=html"),
    ]
    .into_iter()
    .chain(
        ["edr", "maps", "tiles", "features"]
            .iter()
            .flat_map(|api| ["", "?f=html"].map(|f| format!("{BASE}/{api}/{f}"))),
    )
    .map(|url| (url, "the start".to_owned()))
    .collect();
    let (mut seen, mut broken) = (BTreeSet::new(), BTreeMap::new());
    while let Some((url, from)) = queue.pop() {
        if !seen.insert(url.clone()) {
            continue;
        }
        if !is_uri(&url) {
            broken.insert(url, format!("not a URI, on {from}"));
            continue;
        }
        let names_the_id = url
            .split_once("/collections/")
            .and_then(|(_, rest)| rest.split(['/', '?']).next())
            .is_none_or(|named| named == segment);
        let (status, body) = get(app, &url).await;
        // A link's 400 is a resource that wants parameters (`/area`): it is
        // there, unless it carries a parameter the route does not take. Of
        // the start, only the two bad requests are one.
        let expected = status.is_success()
            || status == StatusCode::BAD_REQUEST
                && (from != "the start" || url.contains("nope"))
                && !refuses_a_parameter(&body);
        if !expected || !names_the_id {
            broken.insert(url, format!("{status}, on {from}"));
            continue;
        }
        queue.extend(urls(&body).into_iter().map(|link| (link, url.clone())));
    }
    (seen.len(), broken)
}

#[tokio::test(flavor = "multi_thread")]
async fn every_link_of_a_collection_with_an_awkward_id_resolves() {
    let mut failures = String::new();
    let mut counts = Vec::new();
    for (id, segment) in IDS {
        let (seen, broken) = broken_links(&app(id), segment).await;
        counts.push(seen);
        if !broken.is_empty() {
            failures.push_str(&format!("\n{id:?}: {} of {seen} broken\n", broken.len()));
            for (url, why) in &broken {
                failures.push_str(&format!("  {url}: {why}\n"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures}");
    // The crawl reached as much of every collection as of the plain one.
    assert!(counts[0] > 60, "{counts:?}");
    assert!(counts.iter().all(|n| *n == counts[0]), "{counts:?}");
}

/// An OpenAPI path key is a path template: a client fills in its variables
/// and nothing else, so the id in it is the segment that names it.
#[tokio::test(flavor = "multi_thread")]
async fn openapi_paths_name_the_collection_as_its_routes_do() {
    let mut failures = Vec::new();
    for (id, segment) in IDS {
        let app = app(id);
        for (api, prefix) in [
            ("", "/collections/"),
            ("/edr", "/edr/collections/"),
            ("/maps", "/maps/collections/"),
            ("/tiles", "/tiles/collections/"),
            ("/features", "/features/collections/"),
        ] {
            let (status, body) = get(&app, &format!("{BASE}{api}/api")).await;
            assert_eq!(status, StatusCode::OK, "{api}");
            let doc: Value = serde_json::from_str(&body).unwrap();
            let own: Vec<&String> = doc["paths"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, item)| item["get"]["tags"] == json!([id]))
                .map(|(path, _)| path)
                .collect();
            assert!(own.len() > 2, "{api} {id:?}: {own:?}");
            for path in own {
                let named = path
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.split('/').next());
                if named != Some(*segment) {
                    failures.push(format!("{api} {id:?}: {path}"));
                } else if !path.contains("}") {
                    // The parameters it lacks are a 400, never a 404.
                    let (status, _) = get(&app, &format!("{BASE}{path}")).await;
                    assert_ne!(status, StatusCode::NOT_FOUND, "{path}");
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
