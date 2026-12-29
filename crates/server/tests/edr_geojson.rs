//! EDR GeoJSON (#929) end to end on the real station engines: CSV
//! (`testdata/weather.csv`) and BUFR (`testdata/bufr-synop`, eight SYNOP
//! reports). Every feature must be named by its station — the API layer
//! matches each series to the engine's `get_locations` by exact coordinates,
//! the `serves_station_series` contract — and every body validates against
//! the EDR 1.1 and 1.2 bundles' `application/geo+json` schema of its route.
//! The items query (#970) and `/locations` are EDR GeoJSON too: every
//! station item is its location, and a nowcast cell (over a synthetic
//! translating echo) names a radius query over the motion field; each
//! `edrqueryendpoint` answers. CSV (#1066) names its rows' stations the same
//! way and carries the CoverageJSON's cells.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use ds_core::config::{BufrConfig, CollectionConfig};
use ds_core::edr_engine::EdrEngine;
use ds_core::feature_engine::FeatureEngine;

#[path = "../../api-edr/tests/support/edr_schema.rs"]
mod edr_schema;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn collection(id: &str, engine_type: &str) -> CollectionConfig {
    CollectionConfig {
        id: id.into(),
        title: id.into(),
        description: String::new(),
        data_path: None,
        apis: vec!["edr".into()],
        engine_type: engine_type.into(),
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
    }
}

fn app() -> axum::Router {
    let csv = engine_csv::CsvEngine::new(
        engine_csv::CsvDataStore::load(repo().join("testdata/weather.csv").to_str().unwrap())
            .unwrap(),
    );
    let bufr = engine_bufr::BufrEngine::new(
        &BufrConfig {
            data_path: Some(repo().join("testdata/bufr-synop").to_string_lossy().into()),
            wis2: None,
            poll_interval_secs: 60,
            // The fixtures are from 2026-09-12; keep them in the window.
            retention: "P36500D".into(),
            max_stations: 50_000,
            stale_after: "PT2H".into(),
            position_radius_km: 25.0,
            builtin_parameters: true,
            parameters: Vec::new(),
            map: None,
        },
        "synop",
    )
    .unwrap();
    let (csv, bufr) = (Arc::new(csv), Arc::new(bufr));
    let engines: HashMap<String, Arc<dyn EdrEngine>> = HashMap::from([
        ("weather".to_string(), csv.clone() as Arc<dyn EdrEngine>),
        ("synop".to_string(), bufr.clone() as Arc<dyn EdrEngine>),
    ]);
    // Both engines serve their stations as items too, as `admin.rs` wires
    // every EDR collection whose engine implements `FeatureEngine`.
    let feature_engines: HashMap<String, Arc<dyn FeatureEngine>> = HashMap::from([
        ("weather".to_string(), csv as Arc<dyn FeatureEngine>),
        ("synop".to_string(), bufr as Arc<dyn FeatureEngine>),
    ]);
    let collections = HashMap::from([
        ("weather".to_string(), collection("weather", "csv")),
        ("synop".to_string(), collection("synop", "bufr")),
    ]);
    api_edr::router(Arc::new(ArcSwap::from_pointee(
        api_edr::handlers::EdrState {
            engines,
            collections,
            styles: HashMap::new(),
            feature_engines,
            base_url: "https://example.org".into(),
            trust_proxy_headers: Default::default(),
            discovery: Default::default(),
        },
    )))
}

async fn geojson(app: &axum::Router, uri: &str) -> Value {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let content_type = resp.headers()[header::CONTENT_TYPE].clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{uri}: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(content_type, "application/geo+json", "{uri}");
    serde_json::from_slice(&body).unwrap()
}

/// Validate a GeoJSON body against the `application/geo+json` 200 schema
/// of `path` in both the EDR 1.1 and 1.2 bundles (`edr_schema`). The
/// location data path names its parameter `{locationId}` in 1.2 and
/// `{locId}` in 1.1, so that one path is looked up per version.
fn assert_valid(path: &str, json: &Value) {
    if !path.ends_with("/{locationId}") {
        return edr_schema::assert_valid(path, edr_schema::GEOJSON, json, "GeoJSON");
    }
    for version in edr_schema::VERSIONS {
        let path = match version {
            edr_schema::Edr::V1_1 => path.replace("{locationId}", "{locId}"),
            edr_schema::Edr::V1_2 => path.to_string(),
        };
        let errors = edr_schema::errors(version, &path, edr_schema::GEOJSON, json);
        assert!(
            errors.is_empty(),
            "EDR {version:?} {path}:\n{}\n\nResponse:\n{}",
            errors.join("\n"),
            serde_json::to_string_pretty(json).unwrap()
        );
    }
}

/// Every feature is named by a station of the collection's `/locations`
/// list, and its `edrqueryendpoint` is that station's location resource.
fn assert_named_by_locations(json: &Value, locations: &Value, collection: &str) {
    let listed: HashMap<&str, &Value> = locations["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["id"].as_str().unwrap(), f))
        .collect();
    let features = json["features"].as_array().unwrap();
    assert!(!features.is_empty());
    for f in features {
        let id = f["id"]
            .as_str()
            .unwrap_or_else(|| panic!("an unnamed feature: {f}"));
        let station = listed[id];
        assert_eq!(f["properties"]["label"], station["properties"]["label"]);
        assert_eq!(f["geometry"], station["geometry"]);
        let endpoint = f["properties"]["edrqueryendpoint"].as_str().unwrap();
        assert!(
            endpoint.starts_with(&format!(
                "https://example.org/edr/collections/{collection}/locations/"
            )),
            "{endpoint}"
        );
        // Aligned arrays: one value per instant for every parameter.
        let times = f["properties"]["time"].as_array().unwrap().len();
        for name in f["properties"]["parameter-name"].as_array().unwrap() {
            let values = &f["properties"][name.as_str().unwrap()];
            assert_eq!(values.as_array().unwrap().len(), times, "{id} {name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn csv_station_series_as_geojson() {
    let app = app();
    let locations = geojson(&app, "/collections/weather/locations").await;

    let radius = geojson(
        &app,
        "/collections/weather/radius?coords=POINT(24.94%2060.17)&within=50&within-units=km&f=GeoJSON",
    )
    .await;
    assert_valid("/collections/{collectionId}/radius", &radius);
    assert_named_by_locations(&radius, &locations, "weather");

    // A station id with a space and non-ASCII letters.
    let one = geojson(
        &app,
        "/collections/weather/locations/Alaj%C3%A4rvi%20M%C3%B6ksy?f=GeoJSON",
    )
    .await;
    assert_valid("/collections/{collectionId}/locations/{locationId}", &one);
    assert_named_by_locations(&one, &locations, "weather");
    assert_eq!(one["features"][0]["id"], "Alajärvi Möksy");
    assert_eq!(
        one["features"][0]["properties"]["edrqueryendpoint"],
        "https://example.org/edr/collections/weather/locations/Alaj%C3%A4rvi%20M%C3%B6ksy"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bufr_station_series_as_geojson() {
    let app = app();
    let locations = geojson(&app, "/collections/synop/locations").await;

    // Position: the nearest station, SMHI Östergarnsholm.
    let position = geojson(
        &app,
        "/collections/synop/position?coords=POINT(18.98%2057.44)&f=GeoJSON",
    )
    .await;
    assert_valid("/collections/{collectionId}/position", &position);
    assert_named_by_locations(&position, &locations, "synop");
    let f = &position["features"][0];
    assert_eq!(f["id"], "0-20000-0-02598");
    assert_eq!(f["properties"]["label"], "OSTERGARNSHOLM");
    assert_eq!(f["properties"]["air_temperature"][0], 16.97);

    // Radius: the stations within 1000 km, each one named.
    let radius = geojson(
        &app,
        "/collections/synop/radius?coords=POINT(18.98%2057.44)&within=1000&within-units=km&f=GeoJSON",
    )
    .await;
    assert_valid("/collections/{collectionId}/radius", &radius);
    assert_named_by_locations(&radius, &locations, "synop");
}

/// The body of a 200 CSV response (#1066), its `Content-Type` checked.
async fn csv(app: &axum::Router, uri: &str) -> String {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let content_type = resp.headers()[header::CONTENT_TYPE].clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    assert_eq!(
        content_type, "text/csv; charset=utf-8; header=present",
        "{uri}"
    );
    body
}

/// The CoverageJSON of `uri` as one map from (longitude, latitude, RFC 3339
/// time, parameter) to (value text, unit): the cells a CSV row carries.
async fn coverage_cells(
    app: &axum::Router,
    uri: &str,
) -> HashMap<(String, String, String, String), (String, String)> {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let coverages = match json["type"].as_str() {
        Some("CoverageCollection") => json["coverages"].as_array().unwrap().clone(),
        _ => vec![json.clone()],
    };
    let mut cells = HashMap::new();
    for c in &coverages {
        let axes = &c["domain"]["axes"];
        let (x, y) = (
            axes["x"]["values"][0].to_string(),
            axes["y"]["values"][0].to_string(),
        );
        for (step, t) in axes["t"]["values"].as_array().unwrap().iter().enumerate() {
            let t: chrono::DateTime<chrono::Utc> = t.as_str().unwrap().parse().unwrap();
            for (name, range) in c["ranges"].as_object().unwrap() {
                let value = match &range["values"][step] {
                    Value::Null => String::new(),
                    v => v.to_string(),
                };
                let parameters = if c["parameters"].is_object() {
                    &c["parameters"]
                } else {
                    &json["parameters"]
                };
                let unit = parameters[name]["unit"]["label"]["en"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                cells.insert(
                    (x.clone(), y.clone(), t.to_rfc3339(), name.clone()),
                    (value, unit),
                );
            }
        }
    }
    cells
}

/// CSV (#1066) end to end on the real station engines: every row names a
/// station exactly as `/locations` does, and the rows are the CoverageJSON
/// twin's cells, one each, with its values and units.
#[tokio::test(flavor = "multi_thread")]
async fn station_series_as_csv() {
    let app = app();
    let window = "datetime=2026-01-01T00:00:00Z/2026-01-01T01:00:00Z";
    for (collection, query, expected_ids) in [
        (
            "weather",
            format!("/collections/weather/locations/Alaj%C3%A4rvi%20M%C3%B6ksy?{window}"),
            vec!["Alajärvi Möksy"],
        ),
        (
            "weather",
            format!(
                "/collections/weather/area?coords=POLYGON((24.9%2060.1,25.0%2060.1,25.0%2060.2,\
                 24.9%2060.2,24.9%2060.1))&{window}"
            ),
            vec!["Helsinki Harmaja", "Helsinki Kaisaniemi"],
        ),
        (
            "synop",
            "/collections/synop/position?coords=POINT(18.98%2057.44)".to_string(),
            vec!["0-20000-0-02598"],
        ),
    ] {
        let locations = geojson(&app, &format!("/collections/{collection}/locations")).await;
        let listed: HashMap<&str, &Value> = locations["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["id"].as_str().unwrap(), f))
            .collect();
        let body = csv(&app, &format!("{query}&f=CSV")).await;
        // No station of these fixtures needs quoting or the formula guard,
        // so every field splits at its commas.
        assert!(!body.contains('"'), "{body}");
        let mut lines = body.split_terminator("\r\n");
        assert_eq!(
            lines.next(),
            Some("location_id,label,longitude,latitude,datetime,parameter,value,unit")
        );
        let mut cells = coverage_cells(&app, &format!("{query}&f=CoverageJSON")).await;
        assert!(!cells.is_empty(), "{query}");
        let mut ids = Vec::new();
        for line in lines {
            let row: Vec<&str> = line.split(',').collect();
            let [id, label, lon, lat, datetime, parameter, value, unit] = row[..] else {
                panic!("{query}: not eight fields: {line}");
            };
            let station = listed[id];
            assert_eq!(station["properties"]["label"], label, "{line}");
            assert_eq!(station["geometry"]["coordinates"][0].to_string(), lon);
            assert_eq!(station["geometry"]["coordinates"][1].to_string(), lat);
            let t: chrono::DateTime<chrono::Utc> = datetime.parse().unwrap();
            assert!(datetime.ends_with('Z'), "{line}");
            let key = (
                lon.to_string(),
                lat.to_string(),
                t.to_rfc3339(),
                parameter.to_string(),
            );
            let cell = cells
                .remove(&key)
                .unwrap_or_else(|| panic!("{query}: no CoverageJSON cell or a repeat: {line}"));
            assert_eq!((value, unit), (cell.0.as_str(), cell.1.as_str()), "{line}");
            if ids.last() != Some(&id) {
                ids.push(id);
            }
        }
        assert!(cells.is_empty(), "{query}: cells without a row: {cells:?}");
        assert_eq!(ids, expected_ids, "{query}");
    }
}

/// BUFR's report store holds `f32` (#1497): CoverageJSON, GeoJSON and CSV
/// write each value as its shortest `f32` text, `1013.4`, never the `f64`
/// noise `1013.40002` its station and sea-level pressures, which `f32` does
/// not hold exactly, were written as. Pressures are encoded to 10 Pa, so
/// each is at most one decimal in hPa. The GeoJSON values are every
/// station's location series; the others one area answer.
#[tokio::test(flavor = "multi_thread")]
async fn bufr_values_are_written_as_their_shortest_f32_text() {
    let app = app();
    let query = "/collections/synop/area?coords=POLYGON((-180%20-90,180%20-90,180%2090,\
                 -180%2090,-180%20-90))&parameter-name=pressure,pressure_msl";
    let coverage: std::collections::BTreeSet<String> =
        coverage_cells(&app, &format!("{query}&f=CoverageJSON"))
            .await
            .into_values()
            .map(|(value, _)| value)
            .filter(|value| !value.is_empty())
            .collect();
    // EDR GeoJSON has no area form: each station's location query.
    let mut geojson_values = std::collections::BTreeSet::new();
    let locations = geojson(&app, "/collections/synop/locations").await;
    for station in locations["features"].as_array().unwrap() {
        let endpoint = station["properties"]["edrqueryendpoint"].as_str().unwrap();
        let path = endpoint.strip_prefix("https://example.org/edr").unwrap();
        let series = geojson(
            &app,
            &format!("{path}?parameter-name=pressure,pressure_msl&f=GeoJSON"),
        )
        .await;
        for f in series["features"].as_array().unwrap() {
            for name in ["pressure", "pressure_msl"] {
                let values = f["properties"][name].as_array().unwrap();
                geojson_values.extend(values.iter().filter(|v| !v.is_null()).map(Value::to_string));
            }
        }
    }
    let csv: std::collections::BTreeSet<String> = csv(&app, &format!("{query}&f=CSV"))
        .await
        .split_terminator("\r\n")
        .skip(1)
        .map(|line| line.split(',').nth(6).unwrap().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    for expected in ["1006.4", "1011.6", "1011.8", "1012.6", "1013.4", "1024.4"] {
        assert!(coverage.contains(expected), "{expected}: {coverage:?}");
    }
    for value in &coverage {
        let decimals = value.split_once('.').map_or(0, |(_, d)| d.len());
        assert!(decimals <= 1, "{value}: {coverage:?}");
    }
    assert_eq!(geojson_values, coverage);
    assert_eq!(csv, coverage);
}

/// `/req/edr-geojson/content` A on `/items`, `/items/{itemId}` and
/// `/locations`: EDR GeoJSON whose every feature is a station of the
/// collection's locations, carrying the same members as its `/locations`
/// feature, with an `edrqueryendpoint` that is a valid URI and answers.
#[tokio::test(flavor = "multi_thread")]
async fn items_and_locations_are_edr_geojson_of_the_stations() {
    let app = app();
    for collection in ["weather", "synop"] {
        let locations = geojson(&app, &format!("/collections/{collection}/locations")).await;
        assert_valid("/collections/{collectionId}/locations", &locations);
        let listed: HashMap<&str, &Value> = locations["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["id"].as_str().unwrap(), f))
            .collect();

        let items = geojson(
            &app,
            &format!("/collections/{collection}/items?limit=10000"),
        )
        .await;
        assert_valid("/collections/{collectionId}/items", &items);
        let features = items["features"].as_array().unwrap();
        assert_eq!(features.len(), listed.len(), "{collection}");
        for item in features {
            let id = item["id"].as_str().unwrap();
            let location = listed[id];
            assert_eq!(item["geometry"], location["geometry"], "{id}");
            for member in ["datetime", "parameter-name", "label", "edrqueryendpoint"] {
                assert_eq!(
                    item["properties"][member], location["properties"][member],
                    "{collection} {id} {member}"
                );
            }
            let endpoint = item["properties"]["edrqueryendpoint"].as_str().unwrap();
            assert!(
                endpoint.bytes().all(|b| b.is_ascii_graphic()),
                "not a URI: {endpoint}"
            );
            assert_eq!(location["links"][0]["href"], endpoint, "{id}");
        }

        // One item, the first station: a Feature with the same members, and
        // its endpoint is the station's working location query.
        let first = &features[0];
        let id = first["id"].as_str().unwrap();
        let encoded = first["links"][0]["href"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned();
        let item = geojson(&app, &format!("/collections/{collection}/items/{encoded}")).await;
        assert_valid(edr_schema::ITEM, &item);
        assert_eq!(item["id"], id);
        assert_eq!(item["properties"], first["properties"]);
        let endpoint = first["properties"]["edrqueryendpoint"].as_str().unwrap();
        let query = endpoint.strip_prefix("https://example.org/edr").unwrap();
        let series = geojson(&app, &format!("{query}?f=GeoJSON")).await;
        assert_eq!(series["features"][0]["id"], id, "{endpoint}");
    }

    // A CSV station id with a space and non-ASCII letters: percent-encoded
    // in its links, the text in its id and label.
    let item = geojson(
        &app,
        "/collections/weather/items/Alaj%C3%A4rvi%20M%C3%B6ksy",
    )
    .await;
    assert_eq!(item["properties"]["label"], "Alajärvi Möksy");
    assert_eq!(
        item["properties"]["edrqueryendpoint"],
        "https://example.org/edr/collections/weather/locations/Alaj%C3%A4rvi%20M%C3%B6ksy"
    );
}

/// Synthetic radar source for the nowcast: a 15 px disc of ~40 dBZ on a
/// 200 × 200 grid over 0–10°E, 50–60°N, moving 2 px east per 5 minutes.
struct DiscSource {
    times: Vec<chrono::DateTime<chrono::Utc>>,
}

impl ds_core::map_engine::MapEngine for DiscSource {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<chrono::DateTime<chrono::Utc>>,
        _output_crs: &ds_core::map_engine::OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<ds_core::map_engine::RasterTile, ds_core::error::DataServerError> {
        let minutes = (time.unwrap() - self.times[0]).num_minutes() as f64;
        let (cx, cy) = (60.0 + 2.0 * minutes / 5.0, 100.0);
        let data = (0..width * height)
            .map(|i| {
                let x = f64::from(i % width) + 0.5;
                let y = f64::from(i / width) + 0.5;
                if (x - cx).powi(2) + (y - cy).powi(2) <= 225.0 {
                    175
                } else {
                    0
                }
            })
            .collect();
        Ok(ds_core::map_engine::RasterTile {
            width,
            height,
            values: ds_core::map_engine::RasterValues::U8 {
                data,
                nodata: Some(255),
                gain: 0.4,
                offset: -30.0,
            },
        })
    }

    fn raster_info(&self) -> ds_core::map_engine::RasterInfo {
        ds_core::map_engine::RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some([0.0, 50.0, 10.0, 60.0]),
            times: self.times.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
            vertical: None,
            grid_size: Some([200, 200]),
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

/// A tracked nowcast cell as an EDR item (#970): no location, so its
/// `edrqueryendpoint` is the radius query over the motion field centred on
/// the cell, as wide as the cell, and its `datetime` the frame it was
/// observed in. Following the endpoint answers the motion vectors.
#[tokio::test(flavor = "multi_thread")]
async fn a_nowcast_cell_item_names_a_radius_query_that_answers() {
    let t0: chrono::DateTime<chrono::Utc> = "2026-07-20T12:00:00Z".parse().unwrap();
    let source = Arc::new(DiscSource {
        times: vec![t0, t0 + chrono::Duration::minutes(5)],
    });
    let config = ds_core::config::NowcastConfig {
        source: "radar".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 2,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let nowcast =
        Arc::new(engine_nowcast::NowcastEngine::new("cells", "radar", source, &config).unwrap());
    nowcast.poll_once();
    let app = api_edr::router(Arc::new(ArcSwap::from_pointee(
        api_edr::handlers::EdrState {
            engines: HashMap::from([("cells".to_string(), nowcast.clone() as Arc<dyn EdrEngine>)]),
            feature_engines: HashMap::from([(
                "cells".to_string(),
                nowcast as Arc<dyn FeatureEngine>,
            )]),
            collections: HashMap::from([("cells".to_string(), collection("cells", "nowcast"))]),
            discovery: Default::default(),
            styles: HashMap::new(),
            base_url: "https://example.org".into(),
            trust_proxy_headers: Default::default(),
        },
    )));

    let items = geojson(&app, "/collections/cells/items").await;
    assert_valid("/collections/{collectionId}/items", &items);
    let cell = &items["features"][0];
    let id = cell["id"].as_str().unwrap();
    let properties = &cell["properties"];
    assert_eq!(properties["label"], id);
    assert_eq!(properties["datetime"], properties["observed"]);
    assert_eq!(
        properties["parameter-name"],
        serde_json::json!(["motion_u", "motion_v", "motion_quality"])
    );
    let endpoint = properties["edrqueryendpoint"].as_str().unwrap();
    let [x, y] = [0, 1].map(|i| cell["geometry"]["coordinates"][i].as_f64().unwrap());
    let within = ((properties["area_km2"].as_f64().unwrap() / std::f64::consts::PI).sqrt() * 10.0)
        .ceil()
        / 10.0;
    assert_eq!(
        endpoint,
        format!(
            "https://example.org/edr/collections/cells/radius?coords=POINT({x}%20{y})&within={within}&within-units=km"
        )
    );
    let item = geojson(&app, &format!("/collections/cells/items/{id}")).await;
    assert_valid(edr_schema::ITEM, &item);
    assert_eq!(item["properties"], *properties);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(endpoint.strip_prefix("https://example.org/edr").unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{endpoint}");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let coverage: Value = serde_json::from_slice(&body).unwrap();
    let u = coverage["ranges"]["motion_u"]["values"].as_array().unwrap();
    assert!(u.iter().any(|v| v.is_number()), "{coverage}");
}

/// Stations sharing coordinates under a `datetime` list, on the real CSV
/// engine: `a` and `b` report at 00 and 01, `b` alone at 02, `c` alone at 03
/// and never with them, `lone` at its own place at 00 and 01. Each value is
/// its station's: `a` 1x, `b` 2x, `c` 3x, `lone` 4x, x the hour.
#[tokio::test(flavor = "multi_thread")]
async fn a_datetime_list_keeps_stations_at_one_place_apart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twins.csv");
    let mut rows = String::from("location,latitude,longitude,time,temperature\n");
    for (station, lat, hour, value) in [
        ("a", 60, 0, 10),
        ("a", 60, 1, 11),
        ("b", 60, 0, 20),
        ("b", 60, 1, 21),
        ("b", 60, 2, 22),
        ("c", 60, 3, 33),
        ("lone", 61, 0, 40),
        ("lone", 61, 1, 41),
    ] {
        rows += &format!("{station},{lat},25,2026-01-01T{hour:02}:00:00Z,{value}\n");
    }
    std::fs::write(&path, rows).unwrap();
    let engine =
        engine_csv::CsvEngine::new(engine_csv::CsvDataStore::load(path.to_str().unwrap()).unwrap());
    let app = api_edr::router(Arc::new(ArcSwap::from_pointee(
        api_edr::handlers::EdrState {
            engines: HashMap::from([("twins".to_string(), Arc::new(engine) as Arc<dyn EdrEngine>)]),
            collections: HashMap::from([("twins".to_string(), collection("twins", "csv"))]),
            styles: HashMap::new(),
            feature_engines: HashMap::new(),
            base_url: "https://example.org".into(),
            trust_proxy_headers: Default::default(),
            discovery: Default::default(),
        },
    )));
    let list = |hours: &[u32]| {
        hours
            .iter()
            .map(|h| format!("2026-01-01T{h:02}:00:00Z"))
            .collect::<Vec<_>>()
            .join(",")
    };
    // The values of each series, the series sorted: a series mixing two
    // stations would hold two different tens.
    let sorted = |mut series: Vec<Vec<i64>>| {
        series.sort();
        series
    };
    let numbers = |values: &Value| -> Vec<i64> {
        let values = values.as_array().unwrap().iter();
        values.map(|v| v.as_f64().unwrap() as i64).collect()
    };

    for (hours, expected) in [
        // Both report at both instants; the lone station's series joins.
        (
            &[0, 1][..],
            vec![vec![10], vec![11], vec![20], vec![21], vec![40, 41]],
        ),
        // `a` has nothing at 02.
        (&[1, 2], vec![vec![11], vec![21], vec![22], vec![41]]),
        // `b` and `c` never report together.
        (&[2, 3], vec![vec![22], vec![33]]),
    ] {
        let datetime = list(hours);
        let uri = format!(
            "/collections/twins/area?coords=POLYGON((24%2059,26%2059,26%2062,24%2062,24%2059))\
             &parameter-name=temperature&datetime={datetime}"
        );
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        let coverages = json["coverages"].as_array().unwrap();
        let series = coverages
            .iter()
            .map(|c| numbers(&c["ranges"]["temperature"]["values"]))
            .collect();
        assert_eq!(sorted(series), expected, "area {datetime}");

        let radius = geojson(
            &app,
            &format!(
                "/collections/twins/radius?coords=POINT(25%2060.5)&within=100&within-units=km\
                 &datetime={datetime}&f=GeoJSON"
            ),
        )
        .await;
        assert_eq!(radius["numberMatched"], expected.len(), "{datetime}");
        let features = radius["features"].as_array().unwrap();
        let series = features
            .iter()
            .map(|f| numbers(&f["properties"]["temperature"]))
            .collect();
        assert_eq!(sorted(series), expected, "radius {datetime}");
    }
}
