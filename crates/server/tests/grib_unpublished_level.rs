//! A map at a level the source did not publish for its forecast step
//! (#1776), through WMS, Maps and Tiles: a transparent image, where it was
//! the red error tile and a 500; GetFeatureInfo answers null there. The
//! cached image does not outlive the file, should it come later. A file
//! that was published and cannot be read stays an error in each of them.
//!
//! The files are an ARPEGE 10 m wind message of `testdata/grib-arpege-wind`
//! with its level rewritten to a pressure one, found by name
//! (`[grib.files]`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Duration, Timelike, Utc};
use http_body_util::BodyExt;
use tower::ServiceExt;

use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::map_engine::MapEngine;
use ds_render::{BuiltinColormap, LutColorMap, MetaTileCache, RenderedCache, StyleInfo};
use engine_grib::GribEngine;

const ID: &str = "levels-pressure";
/// Each ARPEGE message is 3257 bytes; the third is u.
const MESSAGE: usize = 3257;

/// The u message at `hpa` in place of 10 m above ground.
fn field(hpa: u32) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/grib-arpege-wind/arpege-10m-wind.grib2");
    let mut message = std::fs::read(path).unwrap()[2 * MESSAGE..3 * MESSAGE].to_vec();
    // Section 0 is 16 bytes; each other starts with its length and number.
    let mut section = 16;
    while message[section + 4] != 4 {
        let length = message[section..section + 4].try_into().unwrap();
        section += u32::from_be_bytes(length) as usize;
    }
    // Template 4.0: the first surface's type, scale factor and value.
    assert_eq!(message[section + 22], 103);
    message[section + 22] = 100;
    message[section + 23] = 0;
    message[section + 24..section + 28].copy_from_slice(&(hpa * 100).to_be_bytes());
    message
}

fn write(dir: &Path, run: DateTime<Utc>, hpa: u32, lead: u32) {
    let name = format!("{}-{hpa}-{lead}.grib2", run.format("%Y%m%d%H"));
    let path = dir.join(name);
    std::fs::write(&path, field(hpa)).unwrap();
    let uploaded = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(uploaded).unwrap();
}

/// The caches of the three APIs, which outlive an engine.
#[derive(Clone)]
struct Caches {
    rendered: Arc<RenderedCache>,
    metatiles: Arc<MetaTileCache>,
}

/// WMS, Maps and Tiles over an engine that scans `dir` now.
fn apis(dir: &Path, run: DateTime<Utc>, caches: &Caches) -> axum::Router {
    let config = serde_json::from_value(serde_json::json!({
        "data_path": dir.to_str().unwrap(),
        "run_hours": [run.hour()],
        "max_runs": 1,
        "level_types": ["pressure"],
        "files": {
            "filename_template": "%Y%m%d{run}-{parameter}-{lead:1}.grib2",
            "leads": "0,3",
            "run_window": "PT6H",
            "run_grace": "PT1M",
            "parameters": [{ "file": "{level}", "name": "u", "levels": [850, 500] }],
        },
    }))
    .unwrap();
    let owner = GribEngine::new("levels", &config).unwrap();
    let engine = owner.level_collections().into_iter().next().unwrap();
    assert_eq!(engine.collection_id(), ID);
    let engine = Arc::new(engine);

    let collection: CollectionConfig = serde_json::from_value(serde_json::json!({
        "id": ID, "title": ID, "description": ID, "engine_type": "grib",
        "apis": ["wms", "maps", "tiles"],
    }))
    .unwrap();
    let style = StyleInfo {
        name: "default".into(),
        title: "Default".into(),
        palette: ds_render::builtin_palette_arc("viridis").unwrap(),
        colormap: Arc::new(LutColorMap::from_builtin(
            BuiltinColormap::Viridis,
            -30.0,
            30.0,
        )),
        min: -30.0,
        max: 30.0,
        parameter: None,
        contour: None,
    };
    let default = HashMap::from([("default".to_string(), style)]);
    let styles = HashMap::from([(ID.to_string(), default)]);
    let engines = HashMap::from([(ID.to_string(), engine.clone() as Arc<dyn MapEngine>)]);
    let collections = HashMap::from([(ID.to_string(), collection)]);
    let render_semaphore = Arc::new(tokio::sync::Semaphore::new(4));
    let wms = api_wms::router(Arc::new(ArcSwap::from_pointee(api_wms::WmsState {
        engines: engines.clone(),
        collections: collections.clone(),
        styles: styles.clone(),
        point_engines: HashMap::from([(ID.to_string(), engine as Arc<dyn EdrEngine>)]),
        render_semaphore: render_semaphore.clone(),
        rendered_cache: caches.rendered.clone(),
        tile_cache: caches.metatiles.clone(),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
    })));
    let maps = api_maps::router(Arc::new(ArcSwap::from_pointee(api_maps::MapsState {
        engines: engines.clone(),
        collections: collections.clone(),
        discovery: Default::default(),
        styles: styles.clone(),
        render_semaphore: render_semaphore.clone(),
        rendered_cache: caches.rendered.clone(),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        map_tileset_ids: Default::default(),
    })));
    let tiles = api_tiles::router(Arc::new(ArcSwap::from_pointee(api_tiles::TilesState {
        map_engines: engines,
        collections,
        discovery: Default::default(),
        styles,
        feature_engines: HashMap::new(),
        feature_collections: HashMap::new(),
        render_semaphore,
        rendered_cache: caches.rendered.clone(),
        vector_tile_cache: Arc::new(ds_mvt::VectorTileCache::new(16)),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
    })));
    axum::Router::new()
        .nest("/wms", wms)
        .nest("/maps", maps)
        .nest("/tiles", tiles)
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, String, Bytes) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let cache = response.headers().get("x-cache");
    let cache = cache.map_or(String::new(), |v| v.to_str().unwrap().into());
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, cache, body)
}

/// Whether a PNG has a pixel that is not transparent.
fn is_drawn(png: &[u8]) -> bool {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::EXPAND);
    let mut reader = decoder.read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    let samples = info.color_type.samples();
    pixels.chunks(samples).any(|pixel| pixel[samples - 1] != 0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_level_its_step_was_published_without_is_transparent() {
    let dir = tempfile::tempdir().unwrap();
    let run = Utc::now() - Duration::hours(2);
    let run = run.date_naive().and_hms_opt(run.hour(), 0, 0).unwrap();
    let run = run.and_utc();
    for (hpa, lead) in [(850, 0), (850, 3), (500, 0)] {
        write(dir.path(), run, hpa, lead);
    }
    let caches = Caches {
        rendered: Arc::new(RenderedCache::new(16)),
        metatiles: Arc::new(MetaTileCache::new(16)),
    };
    let time = (run + Duration::hours(3)).format("%Y-%m-%dT%H:%M:%SZ");
    let wms = |request: &str, z: u32| {
        format!(
            "/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST={request}&LAYERS={ID}/u&STYLES=\
             &WIDTH=64&HEIGHT=64&FORMAT=image/png&TRANSPARENT=TRUE&TIME={time}&ELEVATION={z}"
        )
    };
    let maps_at = |z: u32| {
        [
            // Rendered directly, and from meta-tiles.
            wms("GetMap", z) + "&CRS=CRS:84&BBOX=-30,22,40,70",
            wms("GetMap", z) + "&CRS=EPSG:3857&BBOX=0,5000000,2000000,7000000",
            format!(
                "/maps/collections/{ID}/map?parameter-name=u&datetime={time}&elevation={z}\
                 &bbox=-30,22,40,70&width=64&height=64&transparent=true"
            ),
            format!(
                "/tiles/collections/{ID}/tiles/WebMercatorQuad/4/5/8?parameter-name=u\
                 &datetime={time}&elevation={z}"
            ),
        ]
    };
    let info = |z: u32| {
        wms("GetFeatureInfo", z)
            + "&CRS=CRS:84&BBOX=-30,22,40,70&I=30&J=30&INFO_FORMAT=application/json"
            + &format!("&QUERY_LAYERS={ID}/u")
    };
    let value = |body: &Bytes| {
        let body: serde_json::Value = serde_json::from_slice(body).unwrap();
        body["features"][0]["properties"]["value"].clone()
    };

    let app = apis(dir.path(), run, &caches);
    for uri in maps_at(850) {
        let (status, _, body) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body:?}");
        assert!(is_drawn(&body), "{uri}");
    }
    for uri in maps_at(500) {
        let (status, cache, body) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body:?}");
        assert_ne!(cache, "ERROR", "{uri}");
        assert!(!is_drawn(&body), "{uri}");
    }
    let (status, _, body) = get(&app, &info(850)).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(value(&body).is_number(), "{body:?}");
    let (status, _, body) = get(&app, &info(500)).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(value(&body).is_null(), "{body:?}");

    // The file comes: the same caches hold the transparent images, which
    // are not drawn from.
    write(dir.path(), run, 500, 3);
    let app = apis(dir.path(), run, &caches);
    for uri in maps_at(500) {
        let (_, _, body) = get(&app, &uri).await;
        assert!(is_drawn(&body), "{uri}");
    }

    // It is catalogued and gone when read: an error, not a transparent image.
    let caches = Caches {
        rendered: Arc::new(RenderedCache::new(16)),
        metatiles: Arc::new(MetaTileCache::new(16)),
    };
    let app = apis(dir.path(), run, &caches);
    std::fs::remove_file(
        dir.path()
            .join(format!("{}-500-3.grib2", run.format("%Y%m%d%H"))),
    )
    .unwrap();
    for uri in maps_at(500) {
        let (status, cache, _) = get(&app, &uri).await;
        assert!(
            cache == "ERROR" || status.is_server_error(),
            "{uri}: {status}"
        );
    }
}
