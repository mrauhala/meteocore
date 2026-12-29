//! Integration tests for EDR `f=png` plot output.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use tower::ServiceExt;

use api_edr::handlers::EdrState;
use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::model::*;
use ds_core::vertical::VerticalKind;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Engine whose position query returns a VerticalProfile (radar-style).
struct ProfileEngine;
/// Engine whose position query returns a PointSeries (time series).
struct SeriesEngine;

fn profile_result() -> QueryResult {
    let mut parameters = HashMap::new();
    parameters.insert(
        "DBZH".into(),
        ParameterDescription {
            label: "Reflectivity".into(),
            unit: "dBZ".into(),
            observed_property: "DBZH".into(),
            standard_name: None,
        },
    );
    let mut ranges = HashMap::new();
    ranges.insert(
        "DBZH".into(),
        NdArray {
            shape: vec![3],
            axis_names: vec!["z".into()],
            values: vec![Some(10.0), Some(20.0), None],
            precision: ValuePrecision::F64,
        },
    );
    QueryResult {
        domain: DomainDescription::VerticalProfile {
            x: 25.0,
            y: 60.0,
            t: Some("2026-05-15T00:00:00Z".parse().unwrap()),
            z: VerticalCoord {
                kind: VerticalKind::ElevationAngle,
                values: vec![0.5, 2.0, 5.0],
            },
        },
        parameters,
        ranges,
    }
}

fn series_result() -> QueryResult {
    let times: Vec<DateTime<Utc>> = (0..3)
        .map(|h| format!("2024-01-01T{h:02}:00:00Z").parse().unwrap())
        .collect();
    let mut parameters = HashMap::new();
    parameters.insert(
        "temperature".into(),
        ParameterDescription {
            label: "Temperature".into(),
            unit: "degC".into(),
            observed_property: "temperature".into(),
            standard_name: None,
        },
    );
    let mut ranges = HashMap::new();
    ranges.insert(
        "temperature".into(),
        NdArray {
            shape: vec![3],
            axis_names: vec!["t".into()],
            values: vec![Some(-2.5), Some(-2.8), None],
            precision: ValuePrecision::F64,
        },
    );
    QueryResult {
        domain: DomainDescription::PointSeries {
            x: 24.9,
            y: 60.1,
            t: times,
            z: None,
        },
        parameters,
        ranges,
    }
}

macro_rules! impl_common {
    ($t:ty, $result:expr) => {
        impl EdrEngine for $t {
            fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
                Ok(LocationSnapshot::empty())
            }
            fn query_location(
                &self,
                _id: &str,
                _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _p: Option<&[String]>,
                _z: Option<&[f64]>,
                _rt: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                Ok(CoverageResponse::Single($result))
            }
            fn get_parameters(&self) -> Vec<String> {
                vec![]
            }
            fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
                None
            }
            fn get_spatial_extent(&self) -> Option<[f64; 4]> {
                None
            }
            fn supported_query_types(&self) -> Vec<String> {
                vec!["position".into(), "area".into()]
            }
            fn query_position(
                &self,
                _coords: &str,
                _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _p: Option<&[String]>,
                _z: Option<&[f64]>,
                _rt: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                Ok(CoverageResponse::Single($result))
            }
            fn query_area(
                &self,
                _coords: &str,
                _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _p: Option<&[String]>,
                _z: Option<&[f64]>,
                _rt: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                Ok(CoverageResponse::Single($result))
            }
        }
    };
}

impl_common!(ProfileEngine, profile_result());
impl_common!(SeriesEngine, series_result());

/// The style layers of the EDR state, keyed `"{collection}"` and
/// `"{collection}/{parameter}"`, as the server resolves them.
type StyleLayers = HashMap<String, HashMap<String, ds_render::StyleInfo>>;

fn router_with_styles(engine: Arc<dyn EdrEngine>, styles: StyleLayers) -> axum::Router {
    let mut engines = HashMap::new();
    let mut collections = HashMap::new();
    engines.insert("c".to_string(), engine);
    collections.insert(
        "c".to_string(),
        CollectionConfig {
            id: "c".to_string(),
            title: "Test".to_string(),
            description: "Test".to_string(),
            data_path: None,
            apis: vec!["edr".to_string()],
            engine_type: "csv".to_string(),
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
    api_edr::router(Arc::new(ArcSwap::from_pointee(EdrState {
        engines,
        feature_engines: HashMap::new(),
        collections,
        styles,
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
        discovery: Default::default(),
    })))
}

async fn request(engine: Arc<dyn EdrEngine>, uri: &str) -> (StatusCode, String, Vec<u8>) {
    request_styled(engine, HashMap::new(), uri).await
}

async fn request_styled(
    engine: Arc<dyn EdrEngine>,
    styles: StyleLayers,
    uri: &str,
) -> (StatusCode, String, Vec<u8>) {
    let app = router_with_styles(engine, styles);
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, ct, body)
}

#[tokio::test]
async fn position_profile_png_returns_valid_image() {
    let (status, ct, body) = request(
        Arc::new(ProfileEngine),
        "/collections/c/position?coords=POINT(25%2060)&f=png",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.contains("image/png"), "content-type was {ct}");
    assert_eq!(&body[0..8], &PNG_SIGNATURE, "PNG signature");
    assert!(
        body.len() > 200,
        "non-trivial PNG, got {} bytes",
        body.len()
    );
}

#[tokio::test]
async fn position_series_png_returns_valid_image() {
    let (status, ct, body) = request(
        Arc::new(SeriesEngine),
        "/collections/c/position?coords=POINT(25%2060)&f=png",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.contains("image/png"), "content-type was {ct}");
    assert_eq!(&body[0..8], &PNG_SIGNATURE);
}

#[tokio::test]
async fn format_token_is_case_insensitive() {
    let (status, ct, _) = request(
        Arc::new(ProfileEngine),
        "/collections/c/position?coords=POINT(25%2060)&f=PNG",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.contains("image/png"));
}

#[tokio::test]
async fn default_format_is_still_coveragejson() {
    let (status, ct, _) = request(
        Arc::new(ProfileEngine),
        "/collections/c/position?coords=POINT(25%2060)",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct, "application/vnd.cov+json");
}

#[tokio::test]
async fn unknown_format_is_400() {
    let (status, _, _) = request(
        Arc::new(ProfileEngine),
        "/collections/c/position?coords=POINT(25%2060)&f=bogus",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn png_on_area_is_400() {
    let (status, _, _) = request(
        Arc::new(SeriesEngine),
        "/collections/c/area?coords=POLYGON((0%200,1%200,1%201,0%201,0%200))&f=png",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn custom_dimensions_are_honored() {
    let (status, _, body) = request(
        Arc::new(ProfileEngine),
        "/collections/c/position?coords=POINT(25%2060)&f=png&width=400&height=300",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // IHDR width/height live at bytes 16..24, big-endian.
    let w = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
    let h = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
    assert_eq!((w, h), (400, 300));
}

/// A radar cross-section engine whose `Section` carries `params` parameters,
/// as a PVOL volume with every moment does: one stacked heatmap panel each.
struct SectionEngine {
    params: usize,
}

impl EdrEngine for SectionEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }
    fn query_location(
        &self,
        _id: &str,
        _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _p: Option<&[String]>,
        _z: Option<&[f64]>,
        _rt: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        Err(DataServerError::LocationNotFound("n/a".into()))
    }
    fn get_parameters(&self) -> Vec<String> {
        (0..self.params).map(|i| format!("Q{i}")).collect()
    }
    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        None
    }
    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        Some([24.0, 60.0, 25.0, 61.0])
    }
    fn supported_query_types(&self) -> Vec<String> {
        vec!["trajectory".into()]
    }
    fn trajectory_shape(&self) -> ds_core::edr_engine::TrajectoryShape {
        ds_core::edr_engine::TrajectoryShape::CrossSection
    }
    fn query_trajectory(
        &self,
        _coords: &str,
        _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _p: Option<&[String]>,
        _z: Option<&[f64]>,
        _rt: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let t = "2024-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let nodes = vec![(t, 24.0, 60.0), (t, 24.5, 60.5), (t, 25.0, 61.0)];
        let mut parameters = HashMap::new();
        let mut ranges = HashMap::new();
        for name in self.get_parameters() {
            parameters.insert(
                name.clone(),
                ParameterDescription {
                    label: name.clone(),
                    unit: "dBZ".into(),
                    observed_property: name.clone(),
                    standard_name: None,
                },
            );
            ranges.insert(
                name,
                NdArray {
                    shape: vec![3, 2],
                    axis_names: vec!["composite".into(), "z".into()],
                    values: vec![
                        Some(10.0),
                        Some(20.0),
                        None,
                        Some(15.0),
                        Some(5.0),
                        Some(25.0),
                    ],
                    precision: ValuePrecision::F64,
                },
            );
        }
        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::Section {
                nodes,
                z: VerticalCoord {
                    kind: VerticalKind::HeightAboveAntenna,
                    values: vec![0.0, 1000.0],
                },
                coverage_floor: None,
            },
            parameters,
            ranges,
        }))
    }
}

const SECTION: &str = "/collections/c/trajectory?coords=LINESTRING(24%2060,25%2061)&f=png";

/// IHDR `(width, height)`, big-endian at bytes 16..24.
fn png_size(body: &[u8]) -> (u32, u32) {
    assert_eq!(&body[..8], &PNG_SIGNATURE);
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    (be(&body[16..20]), be(&body[20..24]))
}

/// A 16-parameter cross-section without `parameter-name` used to be a 500:
/// 16 panels need 1024 px and the default image is 600 px. The default
/// height now grows with the panel count; one panel keeps 600 px.
#[tokio::test]
async fn section_png_default_height_grows_with_parameters() {
    let (status, ct, body) = request(Arc::new(SectionEngine { params: 16 }), SECTION).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(ct, "image/png");
    assert_eq!(png_size(&body), (800, 2000));

    let (status, _, body) = request(Arc::new(SectionEngine { params: 1 }), SECTION).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(png_size(&body), (800, 600));

    // `limit` cannot page a PNG: ignored (EDR 1.2 rc-core-query-parameters L).
    let (status, _, body) = request(
        Arc::new(SectionEngine { params: 1 }),
        &format!("{SECTION}&limit=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(png_size(&body), (800, 600));
}

/// A height the panels cannot fit, or more panels than the tallest image
/// holds, is a 400 naming `height` and `parameter-name`, not a 500.
#[tokio::test]
async fn section_png_that_cannot_fit_is_400() {
    for (params, uri) in [
        (16, format!("{SECTION}&height=600")),
        (40, SECTION.to_string()),
    ] {
        let (status, _, body) = request(Arc::new(SectionEngine { params }), &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{params}: {uri}");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let description = json["description"].as_str().unwrap();
        assert!(description.contains("parameter-name"), "{description}");
    }
}

const RED: [u8; 3] = [0xff, 0x00, 0x00];
const GREEN: [u8; 3] = [0x00, 0xff, 0x00];
const BLUE: [u8; 3] = [0x00, 0x00, 0xff];

/// A `default` style painting every value of 0..100 one opaque colour,
/// resolved as the server resolves configured `color_stops`.
fn solid_style(rgb: [u8; 3]) -> ds_render::StyleInfo {
    let color = format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]);
    let stops = [0.0, 100.0].map(|value| ds_core::config::ColorStop {
        value,
        color: color.clone(),
    });
    let resolved = ds_render::StyleContext::with_builtins()
        .build_colormap(&ds_render::StyleSpec {
            colormap: None,
            color_stops: &stops,
            min: None,
            max: None,
        })
        .unwrap();
    ds_render::StyleInfo {
        name: "default".into(),
        title: "Default".into(),
        colormap: resolved.colormap,
        palette: resolved.palette,
        min: resolved.min,
        max: resolved.max,
        parameter: None,
        contour: None,
    }
}

/// Style layers with `layers` as `(layer, colour)` default styles.
fn solid_layers(layers: &[(&str, [u8; 3])]) -> StyleLayers {
    layers
        .iter()
        .map(|&(layer, rgb)| {
            (
                layer.to_string(),
                HashMap::from([("default".to_string(), solid_style(rgb))]),
            )
        })
        .collect()
}

/// How many pixels of each of `colours` the PNG `body` has in each of
/// `panels` equal horizontal bands, top first.
fn colours_per_panel(body: &[u8], panels: u32, colours: &[[u8; 3]]) -> Vec<Vec<usize>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(body));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut buf).unwrap();
    let (w, h) = (frame.width as usize, frame.height as usize);
    let channels = frame.color_type.samples();
    let band = h / panels as usize;
    (0..panels as usize)
        .map(|panel| {
            colours
                .iter()
                .map(|rgb| {
                    (panel * band..(panel + 1) * band)
                        .flat_map(|y| (0..w).map(move |x| (y * w + x) * channels))
                        .filter(|&i| buf[i..i + 3] == rgb[..])
                        .count()
                })
                .collect()
        })
        .collect()
}

/// #1159: each panel of a cross-section draws with its own parameter's
/// style layer, the `{collection}/{parameter}` default WMS, Maps and Tiles
/// draw that parameter with, never the collection's default for all.
#[tokio::test]
async fn section_png_draws_each_parameter_with_its_own_style() {
    let styles = solid_layers(&[("c", GREEN), ("c/Q0", RED), ("c/Q1", BLUE)]);
    let (status, _, body) =
        request_styled(Arc::new(SectionEngine { params: 2 }), styles, SECTION).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let counts = colours_per_panel(&body, 2, &[RED, BLUE, GREEN]);
    let [q0, q1] = [&counts[0], &counts[1]];
    assert!(q0[0] > 1000, "Q0 draws red: {q0:?}");
    assert_eq!((q0[1], q0[2]), (0, 0), "Q0 has no blue or green: {q0:?}");
    assert!(q1[1] > 1000, "Q1 draws blue: {q1:?}");
    assert_eq!((q1[0], q1[2]), (0, 0), "Q1 has no red or green: {q1:?}");
}

/// A parameter without a style layer of its own falls back to the
/// collection's default, while its neighbour keeps its own.
#[tokio::test]
async fn section_png_parameter_without_a_layer_uses_the_collection_style() {
    let styles = solid_layers(&[("c", GREEN), ("c/Q0", RED)]);
    let (status, _, body) =
        request_styled(Arc::new(SectionEngine { params: 2 }), styles, SECTION).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let counts = colours_per_panel(&body, 2, &[RED, GREEN]);
    let [q0, q1] = [&counts[0], &counts[1]];
    assert!(q0[0] > 1000 && q0[1] == 0, "Q0 draws its own red: {q0:?}");
    assert!(
        q1[1] > 1000 && q1[0] == 0,
        "Q1 draws the collection's green: {q1:?}"
    );
}

/// Where a colormap was asked for a colour: the thread, its name, and
/// whether a query deadline was installed there.
#[derive(Debug)]
struct Drawn {
    thread: std::thread::ThreadId,
    name: Option<String>,
    in_query: bool,
}

/// A colormap painting every value red that records each distinct place
/// it is drawn from.
#[derive(Default)]
struct ProbeColorMap(std::sync::Mutex<Vec<Drawn>>);

impl ds_render::ColorMap for ProbeColorMap {
    fn color(&self, _value: Option<f64>) -> [u8; 4] {
        let thread = std::thread::current();
        let in_query = ds_core::deadline::current().is_some();
        let mut seen = self.0.lock().unwrap();
        if !seen
            .iter()
            .any(|d| d.thread == thread.id() && d.in_query == in_query)
        {
            seen.push(Drawn {
                thread: thread.id(),
                name: thread.name().map(str::to_owned),
                in_query,
            });
        }
        [0xff, 0x00, 0x00, 0xff]
    }
}

/// #1498: the cross-section PNG is drawn on the query executor, on the
/// query runtime's blocking pool and under the query's deadline, which the
/// executor installs only while the query holds its slot, as every other
/// body is. It was drawn on the request runtime after the query returned,
/// blocking it for the whole render (about 30 ms for 16 panels at
/// 2000 × 2000 in a release build). The request runtime here is a
/// current-thread one, so it is blocked exactly when the render runs on the
/// test's own thread.
#[tokio::test(flavor = "current_thread")]
async fn section_png_is_drawn_on_the_query_executor() {
    let request_thread = std::thread::current().id();
    let probe = Arc::new(ProbeColorMap::default());
    let mut style = solid_style(RED);
    style.colormap = probe.clone();
    let styles = HashMap::from([(
        "c".to_string(),
        HashMap::from([("default".to_string(), style)]),
    )]);
    let (status, ct, body) = request_styled(
        Arc::new(SectionEngine { params: 1 }),
        styles,
        &format!("{SECTION}&width=400&height=300"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(ct, "image/png");
    assert_eq!(png_size(&body), (400, 300));
    let drawn = probe.0.lock().unwrap();
    assert!(!drawn.is_empty(), "the panel is drawn with its style");
    for place in drawn.iter() {
        assert_ne!(
            place.thread, request_thread,
            "drawn on the request runtime: {place:?}"
        );
        assert_eq!(
            place.name.as_deref(),
            Some(ds_executor::QUERY_THREAD_NAME),
            "{place:?}"
        );
        assert!(place.in_query, "drawn outside the query: {place:?}");
    }
}

/// A forecast's pressure-level profiles at one point: hourly times, with Q0
/// and Q1 on two levels each.
struct ProfileSeriesEngine {
    times: u32,
}

impl EdrEngine for ProfileSeriesEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }
    fn query_location(
        &self,
        _id: &str,
        _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _p: Option<&[String]>,
        _z: Option<&[f64]>,
        _rt: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.query_position("", None, None, None, None)
    }
    fn get_parameters(&self) -> Vec<String> {
        vec!["Q0".into(), "Q1".into()]
    }
    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        None
    }
    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        None
    }
    fn supported_query_types(&self) -> Vec<String> {
        vec!["position".into(), "locations".into()]
    }
    fn query_position(
        &self,
        _coords: &str,
        _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _p: Option<&[String]>,
        _z: Option<&[f64]>,
        _rt: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let start: DateTime<Utc> = "2026-05-15T00:00:00Z".parse().unwrap();
        let profile = |hour: u32| {
            let named = ["Q0", "Q1"].map(|name| {
                let description = ParameterDescription {
                    label: name.into(),
                    unit: "K".into(),
                    observed_property: name.into(),
                    standard_name: None,
                };
                let range = NdArray {
                    shape: vec![2],
                    axis_names: vec!["z".into()],
                    values: vec![Some(10.0), Some(20.0)],
                    precision: ValuePrecision::F64,
                };
                (name.to_string(), (description, range))
            });
            QueryResult {
                domain: DomainDescription::VerticalProfile {
                    x: 25.0,
                    y: 60.0,
                    t: Some(start + chrono::Duration::hours(hour.into())),
                    z: VerticalCoord {
                        kind: VerticalKind::Pressure,
                        values: vec![1000.0, 500.0],
                    },
                },
                parameters: named
                    .iter()
                    .map(|(n, (d, _))| (n.clone(), d.clone()))
                    .collect(),
                ranges: named.into_iter().map(|(n, (_, r))| (n, r)).collect(),
            }
        };
        Ok(CoverageResponse::Collection(
            (0..self.times).map(profile).collect(),
        ))
    }
}

/// #1568: more than six profile times are a time-height section on
/// `position` and `locations`, a panel per parameter in its own style; up to
/// six stay lines, which draw in none of the styles' colours.
#[tokio::test]
async fn a_long_series_of_profiles_is_a_time_height_section() {
    let styles = solid_layers(&[("c", GREEN), ("c/Q0", RED)]);
    for uri in [
        "/collections/c/position?coords=POINT(25%2060)&f=png",
        "/collections/c/locations/here?f=png",
    ] {
        let (status, ct, body) = request_styled(
            Arc::new(ProfileSeriesEngine { times: 7 }),
            styles.clone(),
            uri,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(ct, "image/png");
        assert_eq!(png_size(&body), (800, 600));
        let counts = colours_per_panel(&body, 2, &[RED, GREEN]);
        // Every pixel of the 678 × 244 plot area inside its frame.
        assert!(counts[0][0] > 677 * 242, "Q0 fills red: {counts:?}");
        assert!(counts[1][1] > 677 * 242, "Q1 fills green: {counts:?}");
        assert_eq!((counts[0][1], counts[1][0]), (0, 0), "{counts:?}");

        let (status, _, body) = request_styled(
            Arc::new(ProfileSeriesEngine { times: 6 }),
            styles.clone(),
            uri,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let lines = colours_per_panel(&body, 1, &[RED, GREEN]);
        assert_eq!(lines, [[0, 0]], "six times are lines: {uri}");
    }
}

/// A height a little too low for the section's two panels (128 px) is
/// answered with lines, as before there were sections; one too low for the
/// lines too (122 px) was a blank image and is a 400.
#[tokio::test]
async fn a_time_height_section_that_cannot_fit_falls_back_to_lines() {
    let plot = |height: u32| {
        let uri = format!("/collections/c/position?coords=POINT(25%2060)&f=png&height={height}");
        async move {
            let engine = Arc::new(ProfileSeriesEngine { times: 7 });
            request_styled(engine, solid_layers(&[("c", RED)]), &uri).await
        }
    };
    let (status, _, body) = plot(122).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(png_size(&body), (800, 122));
    let counts = colours_per_panel(&body, 2, &[RED, LINE]);
    assert!(counts.iter().all(|c| c[0] == 0 && c[1] > 0), "{counts:?}");

    let (status, _, body) = plot(120).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("parameter-name"));
}

/// Engine whose position query returns a time series of `params` parameters,
/// each with values, so each has a line to draw.
struct ManySeriesEngine {
    params: usize,
}

impl EdrEngine for ManySeriesEngine {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }
    fn query_location(
        &self,
        _id: &str,
        _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _p: Option<&[String]>,
        _z: Option<&[f64]>,
        _rt: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        Err(DataServerError::LocationNotFound("n/a".into()))
    }
    fn get_parameters(&self) -> Vec<String> {
        (0..self.params).map(|i| format!("Q{i:02}")).collect()
    }
    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        None
    }
    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        None
    }
    fn supported_query_types(&self) -> Vec<String> {
        vec!["position".into()]
    }
    fn query_position(
        &self,
        _coords: &str,
        _dt: Option<(DateTime<Utc>, DateTime<Utc>)>,
        _p: Option<&[String]>,
        _z: Option<&[f64]>,
        _rt: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let mut result = series_result();
        let description = result.parameters["temperature"].clone();
        let range = result.ranges["temperature"].clone();
        result.parameters.clear();
        result.ranges.clear();
        for name in self.get_parameters() {
            result.parameters.insert(name.clone(), description.clone());
            result.ranges.insert(name, range.clone());
        }
        Ok(CoverageResponse::Single(result))
    }
}

const SERIES: &str = "/collections/c/position?coords=POINT(25%2060)";

/// The colour a chart's first series draws in.
const LINE: [u8; 3] = [0x1f, 0x77, 0xb4];

/// A chart of ten or more parameters was an all-white 800 × 600 image: its
/// panels were too low to draw. Without `height` the image has 160 px per
/// parameter from four, where 600 px left each plot a few pixels.
#[tokio::test]
async fn a_default_chart_draws_every_parameter() {
    for (params, height) in [
        (1, 600),
        (3, 600),
        (4, 640),
        (9, 1440),
        (12, 1920),
        (32, 2000),
    ] {
        let (status, ct, body) = request(
            Arc::new(ManySeriesEngine { params }),
            &format!("{SERIES}&f=png"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(ct, "image/png");
        let counts = colours_per_panel(&body, params as u32, &[LINE]);
        assert!(counts.iter().all(|c| c[0] > 0), "{params}: {counts:?}");
        assert_eq!(png_size(&body), (800, height), "{params} parameters");
    }
}

/// A `height` that leaves each panel room draws at that height; one that
/// does not, or more parameters than the tallest image holds, is a 400
/// naming `height` and `parameter-name`, never a blank image.
#[tokio::test]
async fn a_chart_that_cannot_fit_is_400() {
    let (status, _, body) = request(
        Arc::new(ManySeriesEngine { params: 12 }),
        &format!("{SERIES}&f=png&height=732"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(png_size(&body), (800, 732));
    let counts = colours_per_panel(&body, 12, &[LINE]);
    assert!(counts.iter().all(|c| c[0] > 0), "{counts:?}");

    for (params, height) in [(12, "&height=600"), (12, "&height=731"), (33, "")] {
        let (status, _, body) = request(
            Arc::new(ManySeriesEngine { params }),
            &format!("{SERIES}&f=png{height}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{params}{height}");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let description = json["description"].as_str().unwrap();
        assert!(description.contains("parameter-name"), "{description}");
        assert!(description.contains("height"), "{description}");
    }
}

/// The HTML data page embeds the query's chart exactly when its PNG is an
/// image: the page's `img` never points at the 400.
#[tokio::test]
async fn the_html_page_embeds_only_a_chart_that_draws() {
    let position = |params| -> Arc<dyn EdrEngine> { Arc::new(ManySeriesEngine { params }) };
    let section = |params| -> Arc<dyn EdrEngine> { Arc::new(SectionEngine { params }) };
    let path = SECTION.trim_end_matches("&f=png");
    for (engine, query, embeds) in [
        (position(12), SERIES.to_string(), true),
        (position(12), format!("{SERIES}&height=600"), false),
        (position(33), SERIES.to_string(), false),
        (section(16), path.to_string(), true),
        (section(16), format!("{path}&height=600"), false),
        (section(32), path.to_string(), false),
    ] {
        let (status, _, body) = request(engine.clone(), &format!("{query}&f=html")).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        let page = String::from_utf8(body).unwrap();
        assert_eq!(page.contains("<h2>Chart</h2>"), embeds, "{query}");
        let (status, _, _) = request(engine, &format!("{query}&f=png")).await;
        assert_eq!(status == StatusCode::OK, embeds, "{query}");
    }
}
