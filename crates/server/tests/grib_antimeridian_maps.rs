//! Maps of a regional GRIB grid stored across the antimeridian, 150°E to
//! 210°E (150°W), end to end through the WMS, Maps and Tiles routers: both
//! sides of 180° are drawn where they lie, once per world copy, on the
//! direct path (CRS:84) and through WMS's meta-tiles (EPSG:3857 and 3035),
//! and every API advertises an extent a client can use.
//!
//! The field's value is its column, so a pixel's grey names the longitude it
//! was sampled at.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use ds_core::config::CollectionConfig;
use ds_core::geo::projected_output_crs;
use ds_core::map_engine::{MapEngine, OutputCrs};
use ds_core::web_mercator::{lat_to_y, lon_to_x};
use ds_render::{ColorStop, LutColorMap, RenderedCache, StyleInfo, TilePixelCache};
use engine_grib::GribEngine;

const ID: &str = "seam";
/// The grid: 1° nodes from 150°E, 75°N to 210°E, 30°N.
const WEST: f64 = 150.0;
const NORTH: f64 = 75.0;
const SOUTH: f64 = 30.0;
const NI: u16 = 61;
const NJ: u16 = 46;

/// A GRIB2 section of `length` octets, its length and number filled in, and
/// the big-endian `fields` at their offsets.
fn section(number: u8, length: usize, fields: &[(usize, &[u8])]) -> Vec<u8> {
    let mut bytes = vec![0; length];
    bytes[..4].copy_from_slice(&(length as u32).to_be_bytes());
    bytes[4] = number;
    for (offset, value) in fields {
        bytes[*offset..offset + value.len()].copy_from_slice(value);
    }
    bytes
}

/// The field as one GRIB2 message: template 3.0, simple packing in 16 bits
/// without scaling, each node's value its column. U wind (0/2/2) at 10 m,
/// which is served in the unit it is stored in.
fn message() -> Vec<u8> {
    let nodes = u32::from(NI) * u32::from(NJ);
    let micro = |degrees: f64| ((degrees * 1e6) as u32).to_be_bytes();
    let sections = [
        // 2026-04-05T00:00Z, NCEP.
        section(
            1,
            21,
            &[(6, &[7]), (9, &[32]), (11, &[1, 7, 234, 4, 5]), (20, &[1])],
        ),
        section(
            3,
            72,
            &[
                (6, &nodes.to_be_bytes()),
                (14, &[6]),
                (15, &[255; 15]),
                (30, &u32::from(NI).to_be_bytes()),
                (34, &u32::from(NJ).to_be_bytes()),
                (42, &[255; 4]),
                (46, &micro(NORTH)),
                (50, &micro(WEST)),
                (54, &[48]),
                (55, &micro(SOUTH)),
                (59, &micro(WEST + f64::from(NI - 1))),
                (63, &micro(1.0)),
                (67, &micro(1.0)),
            ],
        ),
        section(
            4,
            34,
            &[
                (9, &[2, 2, 2]),
                (17, &[1]),
                (22, &[103, 0, 0, 0, 0, 10]),
                (28, &[255; 6]),
            ],
        ),
        section(5, 21, &[(5, &nodes.to_be_bytes()), (19, &[16])]),
        section(6, 6, &[(5, &[255])]),
        section(
            7,
            5 + 2 * nodes as usize,
            &[(
                5,
                &(0..NJ)
                    .flat_map(|_| (0..NI).flat_map(u16::to_be_bytes))
                    .collect::<Vec<u8>>(),
            )],
        ),
    ];
    let mut bytes = b"GRIB\0\0\0\x02\0\0\0\0\0\0\0\0".to_vec();
    bytes.extend(sections.concat());
    bytes.extend(b"7777");
    let length = bytes.len() as u64;
    bytes[8..16].copy_from_slice(&length.to_be_bytes());
    bytes
}

/// Grey `255 × column / 60`.
fn styles() -> HashMap<String, HashMap<String, StyleInfo>> {
    let (min, max) = (0.0, f64::from(NI - 1));
    let stop = |value, grey| ColorStop {
        value,
        color: [grey, grey, grey, 255],
    };
    let style = StyleInfo {
        name: "default".into(),
        title: "Default".into(),
        palette: ds_render::builtin_palette_arc("viridis").unwrap(),
        colormap: Arc::new(LutColorMap::from_stops(
            &[stop(min, 0), stop(max, 255)],
            min,
            max,
        )),
        min,
        max,
        parameter: None,
        contour: None,
    };
    HashMap::from([(ID.to_string(), HashMap::from([("default".into(), style)]))])
}

/// The three map APIs over one engine, and the meta-tiles WMS fills.
struct Apis {
    wms: axum::Router,
    maps: axum::Router,
    tiles: axum::Router,
    meta_tiles: Arc<TilePixelCache>,
    _dir: tempfile::TempDir,
}

fn apis() -> Apis {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f000.grib2"), message()).unwrap();
    std::fs::write(
        dir.path().join("f000.idx"),
        "1:0:d=2026040500:UGRD:10 m above ground:anl:\n",
    )
    .unwrap();
    let grib = json!({
        "data_path": dir.path().to_str().unwrap(),
        "index_format": "wgrib2", "index_suffix": ".idx", "grid_cache_mb": 16
    });
    let engine: Arc<dyn MapEngine> =
        Arc::new(GribEngine::new(ID, &serde_json::from_value(grib).unwrap()).unwrap());
    let engines = HashMap::from([(ID.to_string(), engine)]);
    let config: CollectionConfig = serde_json::from_value(json!({
        "id": ID, "title": ID, "description": ID, "engine_type": "grib",
        "apis": ["wms", "maps", "tiles"],
    }))
    .unwrap();
    let collections = HashMap::from([(ID.to_string(), config)]);
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    let rendered = Arc::new(RenderedCache::new(0));
    let meta_tiles = Arc::new(TilePixelCache::new(64));
    Apis {
        wms: api_wms::router(Arc::new(ArcSwap::from_pointee(api_wms::WmsState {
            engines: engines.clone(),
            point_engines: HashMap::new(),
            collections: collections.clone(),
            styles: styles(),
            render_semaphore: slots.clone(),
            rendered_cache: rendered.clone(),
            tile_cache: meta_tiles.clone(),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }))),
        maps: api_maps::router(Arc::new(ArcSwap::from_pointee(api_maps::MapsState {
            engines: engines.clone(),
            collections: collections.clone(),
            discovery: Default::default(),
            styles: styles(),
            render_semaphore: slots.clone(),
            rendered_cache: rendered.clone(),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            map_tileset_ids: Default::default(),
        }))),
        tiles: api_tiles::router(Arc::new(ArcSwap::from_pointee(api_tiles::TilesState {
            map_engines: engines,
            collections,
            discovery: Default::default(),
            styles: styles(),
            feature_engines: HashMap::new(),
            feature_collections: HashMap::new(),
            render_semaphore: slots,
            rendered_cache: rendered,
            vector_tile_cache: Arc::new(ds_mvt::VectorTileCache::new(16)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }))),
        meta_tiles,
        _dir: dir,
    }
}

async fn get(app: &axum::Router, uri: &str) -> Vec<u8> {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{uri}: {}",
        String::from_utf8_lossy(&body)
    );
    body.to_vec()
}

/// A PNG's size and RGBA pixels, indexed or not.
fn decode(bytes: &[u8]) -> (u32, u32, Vec<[u8; 4]>) {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut buf).unwrap();
    let used = &buf[..frame.buffer_size()];
    let pixels = match frame.color_type {
        png::ColorType::Rgba => used.as_chunks::<4>().0.to_vec(),
        png::ColorType::GrayscaleAlpha => used
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[g, a]| [g, g, g, a])
            .collect(),
        other => panic!("unexpected PNG colour type {other:?}"),
    };
    (frame.width, frame.height, pixels)
}

/// Checks an image of `view` pixel by pixel: the grey of the column at the
/// meridian a pixel shows, in whichever turn, and transparent off the grid.
/// Returns the pixels drawn west and east of 180°.
fn assert_image(what: &str, png: &[u8], view: [f64; 4], crs: &OutputCrs) -> (usize, usize) {
    let (width, height, pixels) = decode(png);
    let (mut west, mut east) = (0, 0);
    for (i, pixel) in pixels.iter().enumerate() {
        let (ox, oy) = (i as u32 % width, i as u32 / width);
        let fx = (f64::from(ox) + 0.5) / f64::from(width);
        let fy = (f64::from(oy) + 0.5) / f64::from(height);
        let (lon, lat) = crs.project_node(view, fx, fy);
        let col = (lon - WEST).rem_euclid(360.0);
        let last = f64::from(NI - 1);
        // Clear of the edges, where a texel's worth decides.
        let inside = col > 1.0 && col < last - 1.0 && lat > SOUTH + 1.0 && lat < NORTH - 1.0;
        let outside = (col > last + 2.0 && col < 359.0) || lat < SOUTH - 2.0 || lat > NORTH + 1.0;
        if inside {
            let drawn = f64::from(pixel[0]) / 255.0 * last;
            assert!(
                pixel[3] == 255 && (drawn - col).abs() < 1.0,
                "{what} ({ox}, {oy}) at ({lon}, {lat}): {pixel:?} is column {drawn}, not {col}"
            );
            if col < 180.0 - WEST {
                west += 1;
            } else {
                east += 1;
            }
        } else if outside || lon.is_nan() {
            assert_eq!(pixel[3], 0, "{what} ({ox}, {oy}) at ({lon}, {lat})");
        }
    }
    (west, east)
}

/// The three kinds of view: which sides of 180° each draws.
fn assert_sides(what: &str, drawn: (usize, usize), sides: (bool, bool)) {
    assert_eq!(
        (drawn.0 > 2_000, drawn.1 > 2_000),
        sides,
        "{what}: {drawn:?}"
    );
}

async fn wms(apis: &Apis, crs: &str, bbox: [f64; 4], (width, height): (u32, u32)) -> Vec<u8> {
    let [a, b, c, d] = bbox;
    get(
        &apis.wms,
        &format!(
            "/?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS={ID}&STYLES=&CRS={crs}\
             &BBOX={a},{b},{c},{d}&WIDTH={width}&HEIGHT={height}\
             &FORMAT=image/png&TRANSPARENT=TRUE"
        ),
    )
    .await
}

fn mercator([w, s, e, n]: [f64; 4]) -> [f64; 4] {
    [lon_to_x(w), lat_to_y(s), lon_to_x(e), lat_to_y(n)]
}

/// Longitude/latitude views and the sides of 180° they show.
const VIEWS: [([f64; 4], (bool, bool)); 7] = [
    ([152.0, 35.0, 178.0, 70.0], (true, false)),
    ([-178.0, 35.0, -152.0, 70.0], (false, true)),
    ([165.0, 35.0, 200.0, 70.0], (true, true)),
    ([-195.0, 35.0, -160.0, 70.0], (true, true)),
    ([-180.0, 20.0, 180.0, 80.0], (true, true)),
    // World copies.
    ([180.0, 20.0, 540.0, 80.0], (true, true)),
    ([182.0, 35.0, 208.0, 70.0], (false, true)),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wms_draws_both_sides_directly_and_through_meta_tiles() {
    let apis = apis();
    for (view, sides) in VIEWS {
        let png = wms(&apis, "CRS:84", view, (512, 512)).await;
        let what = format!("CRS:84 {view:?}");
        assert_sides(
            &what,
            assert_image(&what, &png, view, &OutputCrs::Wgs84),
            sides,
        );
    }
    let direct = apis.meta_tiles.stats();
    for (view, sides) in VIEWS {
        let png = wms(&apis, "EPSG:3857", mercator(view), (512, 512)).await;
        let what = format!("EPSG:3857 {view:?}");
        let drawn = assert_image(&what, &png, view, &OutputCrs::WebMercator);
        assert_sides(&what, drawn, sides);
    }
    let mercator = apis.meta_tiles.stats();
    assert!(mercator.1 > direct.1, "EPSG:3857 is meta-tiled");

    // EPSG:3035, whose longitudes jump a turn along 170°W, inside the grid.
    let crs = projected_output_crs("EPSG:3035").unwrap();
    for (bbox, sides) in [
        // The Arctic beyond the pole, 180° running up its middle.
        ([1.0e6, 8.5e6, 7.0e6, 11.5e6], (true, true)),
        ([5.5e6, 8.5e6, 7.5e6, 10.5e6], (true, false)),
        ([2.0e6, 9.0e6, 4.2e6, 11.2e6], (false, true)),
    ] {
        let png = wms(&apis, "EPSG:3035", bbox, (512, 512)).await;
        let what = format!("EPSG:3035 {bbox:?}");
        let out = OutputCrs::Projected {
            crs: crs.clone(),
            bbox,
        };
        assert_sides(&what, assert_image(&what, &png, [0.0; 4], &out), sides);
    }
    assert!(apis.meta_tiles.stats().1 > mercator.1, "3035 is meta-tiled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maps_and_map_tiles_draw_both_sides() {
    let apis = apis();
    let map = format!("/collections/{ID}/map");
    // A crossing bbox, and the default area: the extent, unwrapped.
    let crossing = get(&apis.maps, &format!("{map}?bbox=165,35,-160,70&width=512")).await;
    let what = "crossing map";
    let drawn = assert_image(
        what,
        &crossing,
        [165.0, 35.0, 200.0, 70.0],
        &OutputCrs::Wgs84,
    );
    assert_sides(what, drawn, (true, true));
    let extent = [150.0, 30.0, 210.0, 75.0];
    let default = get(&apis.maps, &format!("{map}?width=512")).await;
    let drawn = assert_image("default map", &default, extent, &OutputCrs::Wgs84);
    assert_sides("default map", drawn, (true, true));
    let png = get(&apis.maps, &format!("{map}?width=512&crs=EPSG:3857")).await;
    let what = "default EPSG:3857 map";
    let drawn = assert_image(what, &png, extent, &OutputCrs::WebMercator);
    assert_sides(what, drawn, (true, true));

    // The tiles meeting at 180°, the last column and the first.
    for (col, view, sides) in [
        (7, [135.0, 180.0], (true, false)),
        (0, [-180.0, -135.0], (false, true)),
    ] {
        let uri = format!("/collections/{ID}/tiles/WebMercatorQuad/3/2/{col}");
        let png = get(&apis.tiles, &uri).await;
        let lat = |row: f64| ds_core::web_mercator::y_to_lat(lon_to_x(180.0) * (1.0 - row / 4.0));
        let view = [view[0], lat(3.0), view[1], lat(2.0)];
        let drawn = assert_image(&uri, &png, view, &OutputCrs::WebMercator);
        assert_sides(&uri, drawn, sides);
    }
}

/// What a client reads: an ISO 19115 or OGC API box crossing the
/// antimeridian, `west > east`; a WMS `BoundingBox`, a min/max envelope
/// that cannot, spanning every longitude; and tile limits taking every
/// column.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_api_advertises_a_crossing_extent() {
    let apis = apis();
    let capabilities = String::from_utf8(
        get(
            &apis.wms,
            "/?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetCapabilities",
        )
        .await,
    )
    .unwrap();
    for element in [
        "<westBoundLongitude>150.000000</westBoundLongitude>",
        "<eastBoundLongitude>-150.000000</eastBoundLongitude>",
        "<southBoundLatitude>30.000000</southBoundLatitude>",
        "<northBoundLatitude>75.000000</northBoundLatitude>",
        "<BoundingBox CRS=\"CRS:84\" minx=\"-180.000000\" miny=\"30.000000\" \
         maxx=\"180.000000\" maxy=\"75.000000\"/>",
    ] {
        assert!(capabilities.contains(element), "{element}\n{capabilities}");
    }
    let json = |bytes: Vec<u8>| serde_json::from_slice::<Value>(&bytes).unwrap();
    let uri = format!("/collections/{ID}?f=json");
    for app in [&apis.maps, &apis.tiles] {
        let collection = json(get(app, &uri).await);
        assert_eq!(
            collection["extent"]["spatial"]["bbox"],
            json!([[150.0, 30.0, -150.0, 75.0]]),
            "{collection}"
        );
    }
    let uri = format!("/collections/{ID}/tiles/WebMercatorQuad?f=json");
    let tileset = json(get(&apis.tiles, &uri).await);
    let limits = &tileset["tileMatrixSetLimits"][3];
    assert_eq!(
        (&limits["minTileCol"], &limits["maxTileCol"]),
        (&json!(0), &json!(7)),
        "{tileset}"
    );
}
