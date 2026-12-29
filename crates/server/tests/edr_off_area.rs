//! The one rule for an EDR query off a collection's area (#809), over every
//! engine with a committed fixture, through the EDR API: a 404 only when the
//! query's whole geometry lies outside the area, otherwise a 200 with nulls
//! outside. The area is the engine's grid (or a radar's coverage circle),
//! not the bbox around it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::map_engine::MapEngine;

type Point = (f64, f64);

/// One collection and where to ask it.
struct Case {
    id: &'static str,
    engine: Arc<dyn EdrEngine>,
    config: CollectionConfig,
    parameter: &'static str,
    /// A point on the grid, and one south of it on the same meridian.
    inside: Point,
    south: Point,
    /// The grid's southern edge at that meridian, where it is known: half a
    /// cell past the last row of a lat/lon grid.
    edge: Option<f64>,
    /// A point inside the collection's bbox that its grid leaves empty.
    corner: Option<Point>,
}

fn testdata(name: &str) -> String {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata");
    dir.join(name).to_str().unwrap().to_owned()
}

fn config(id: &str, engine_type: &str, section: &str) -> CollectionConfig {
    toml::from_str(&format!(
        "id = \"{id}\"\ntitle = \"{id}\"\ndescription = \"{id}\"\n\
         engine_type = \"{engine_type}\"\n{section}"
    ))
    .unwrap()
}

/// Copies of fixtures under the names their engines look for.
struct Files(tempfile::TempDir);

impl Files {
    fn place(&self, fixture: &str, path: &str) -> String {
        let to = self.0.path().join(path);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(testdata(fixture), &to).unwrap();
        let root = self.0.path().join(path.split('/').next().unwrap());
        root.to_str().unwrap().to_owned()
    }
}

fn geotiff(id: &str, dir: &str, template: &str) -> (Arc<dyn MapEngine>, Arc<dyn EdrEngine>) {
    let config = config(
        id,
        "geotiff",
        &format!(
            "[geotiff]\nfilename_template = \"{template}\"\nparameter = \"dbz\"\nunit = \"dBZ\"\n"
        ),
    );
    let engine = engine_geotiff::GeoTiffEngine::new(
        id,
        Some(&testdata(dir)),
        config.geotiff.as_ref().unwrap(),
    );
    let engine = Arc::new(engine.unwrap());
    (engine.clone(), engine)
}

fn cases(files: &Files) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut add = |id: &'static str,
                   engine: Arc<dyn EdrEngine>,
                   parameter,
                   inside: Point,
                   south: Point,
                   edge,
                   corner| {
        cases.push(Case {
            id,
            engine,
            config: config(id, "csv", ""),
            parameter,
            inside,
            south,
            edge,
            corner,
        });
    };

    let netcdf = |id: &str, dir: &str| -> Arc<dyn EdrEngine> {
        let config = config(
            id,
            "netcdf",
            &format!("[netcdf]\ndata_path = \"{}\"\n", testdata(dir)),
        );
        let template = config.netcdf.as_ref().unwrap();
        Arc::new(engine_netcdf::NetcdfEngine::new(id, template).unwrap())
    };
    let zarr = config(
        "zarr",
        "zarr",
        &format!("[zarr]\ndata_path = \"{}\"\n", testdata("zarr-era5-t2m")),
    );
    add(
        "curvilinear",
        netcdf("curvilinear", "netcdf-curvilinear"),
        "column",
        (15.0, 78.0),
        (15.0, 60.0),
        None,
        Some((-100.0, 73.0)),
    );
    let zarr = engine_zarr::ZarrEngine::new("zarr", zarr.zarr.as_ref().unwrap()).unwrap();
    add(
        "zarr",
        Arc::new(zarr),
        "t2m",
        (7.0, 55.0),
        (7.0, 40.0),
        Some(48.5),
        None,
    );
    let querydata = engine_querydata::QueryDataEngine::new(
        testdata("ecmwf-kenya").as_ref(),
        "querydata",
        None,
        600,
        1,
    );
    let querydata = querydata.unwrap();
    // The extent is the outer nodes', on a 1° grid.
    let edge = querydata.get_spatial_extent().unwrap()[1] - 0.5;
    add(
        "querydata",
        Arc::new(querydata),
        "2t",
        (37.0, -1.0),
        (37.0, -20.0),
        Some(edge),
        None,
    );
    let (map, geographic) = geotiff("geotiff", "radar", "radar_%Y%m%dT%H%MZ.tif");
    let extent = geographic.get_spatial_extent().unwrap();
    add(
        "geotiff",
        geographic,
        "dbz",
        (10.0, 62.0),
        (10.0, 40.0),
        Some(extent[1]),
        None,
    );
    let (_, lambert) = geotiff("lambert", "radar-native", "norway_%Y%m%dT%H%MZ.tiff");
    add(
        "lambert",
        lambert,
        "dbz",
        (10.0, 62.0),
        (10.0, 40.0),
        None,
        Some((0.5, 74.7)),
    );

    // Derived from the GeoTIFF: a rolling window and the motion field.
    let section = "[period]\nsource = \"geotiff\"\nwindows = [\"PT20M\"]\nstatistic = \"mean\"\n";
    let period = config("period", "period", section);
    let period = engine_period::PeriodEngine::new(
        "period",
        "geotiff",
        map.clone(),
        period.period.as_ref().unwrap(),
    )
    .unwrap();
    period.poll_once();
    add(
        "period",
        Arc::new(period),
        "coverage_PT20M",
        (10.0, 62.0),
        (10.0, 40.0),
        Some(extent[1]),
        None,
    );
    let nowcast = config("nowcast", "nowcast", "[nowcast]\nsource = \"geotiff\"\n");
    let nowcast = engine_nowcast::NowcastEngine::new(
        "nowcast",
        "geotiff",
        map,
        nowcast.nowcast.as_ref().unwrap(),
    )
    .unwrap();
    nowcast.poll_once();
    add(
        "nowcast",
        Arc::new(nowcast),
        "motion_u",
        (10.0, 62.0),
        (10.0, 40.0),
        None,
        None,
    );

    let dir = files.place("odim-dmi-fixture.h5", "dmi/dmi_202604061200.h5");
    let section = "[odim]\nfilename_template = \"dmi_%Y%m%d%H%M.h5\"\n\
                   parameter = \"dbz\"\nunit = \"dBZ\"\n";
    let odim = config("odim", "odim", section);
    let odim = engine_odim::OdimEngine::new("odim", Some(&dir), odim.odim.as_ref().unwrap());
    add(
        "odim",
        Arc::new(odim.unwrap()),
        "dbz",
        (11.0, 56.0),
        (11.0, 40.0),
        None,
        Some((3.05, 60.15)),
    );
    let dir = files.place("pvol-cold-batch.h5", "pvol/202604061200_PVOL.h5");
    let pvol = config("pvol", "odim-volume", "[odim]\npoll_interval_secs = 300\n");
    let pvol = engine_odim::PolarVolumeEngine::new("pvol", Some(&dir), pvol.odim.as_ref().unwrap());
    let pvol = pvol.unwrap();
    let (nod, _) = pvol.sites().remove(0);
    let view = pvol.site_view(&nod, "pvol");
    let [west, _, _, north] = view.get_spatial_extent().unwrap();
    add(
        "pvol",
        Arc::new(view),
        "DBZH",
        (24.5, 60.3),
        (24.5, 50.0),
        None,
        Some((west + 0.002, north - 0.001)),
    );

    let name = "OR_ABI-L2-CMIPF-M6C13_G18_s20262701850224_e20262701859544_c20262701900014.nc";
    let dir = files.place(
        &format!("goes18-abi/{name}"),
        &format!("goes/ABI-L2-CMIPF/2026/270/18/{name}"),
    );
    let section = format!(
        "[satellite]\nprovider = \"goes-r\"\ndata_path = \"{dir}\"\n\
         [[satellite.products]]\nparameter = \"ir\"\ntitle = \"IR\"\nunit = \"K\"\n\
         product = \"ABI-L2-CMIPF\"\nband = 13\nvariable = \"CMI\"\n"
    );
    let satellite = config("satellite", "satellite", &section);
    let satellite =
        engine_satellite::SatelliteEngine::new("satellite", satellite.satellite.as_ref().unwrap());
    let satellite = satellite.unwrap();
    satellite.poll_once();
    add(
        "satellite",
        Arc::new(satellite),
        "ir",
        (179.0, 14.0),
        (179.0, -40.0),
        None,
        // The scan's edges are not meridians: its bbox's south-west corner.
        Some((174.0, 11.3)),
    );
    cases
}

fn router(cases: Vec<Case>) -> axum::Router {
    let state = api_edr::handlers::EdrState {
        engines: cases
            .iter()
            .map(|c| (c.id.to_string(), c.engine.clone()))
            .collect(),
        feature_engines: HashMap::new(),
        collections: cases
            .into_iter()
            .map(|c| (c.id.to_string(), c.config))
            .collect(),
        discovery: Default::default(),
        styles: HashMap::new(),
        base_url: String::new(),
        trust_proxy_headers: Default::default(),
    };
    api_edr::router(Arc::new(ArcSwap::from_pointee(state)))
}

async fn send(app: &axum::Router, uri: &str, accept: &str) -> (StatusCode, String) {
    let request = Request::builder().uri(uri).header("accept", accept);
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// The answer's coverages; `None` for the 404 "no data".
async fn ask(app: &axum::Router, uri: &str) -> Option<Vec<Value>> {
    let uri = uri.replace(' ', "%20");
    let (status, body) = send(app, &uri, "application/json").await;
    let json: Value = serde_json::from_str(&body).unwrap();
    if status == StatusCode::NOT_FOUND {
        assert_eq!(json["code"], "NotFound", "{uri}: {json}");
        return None;
    }
    assert_eq!(status, StatusCode::OK, "{uri}: {json}");
    Some(match json["coverages"].as_array() {
        Some(coverages) => coverages.clone(),
        None => vec![json],
    })
}

/// The coverages' `(x, whether every value is null)`.
fn points(coverages: &[Value]) -> Vec<(f64, bool)> {
    coverages
        .iter()
        .map(|c| {
            let mut values = c["ranges"].as_object().unwrap().values();
            let null = |r: &Value| r["values"].as_array().unwrap().iter().all(Value::is_null);
            let x = &c["domain"]["axes"]["x"]["values"][0];
            (x.as_f64().unwrap(), values.all(null))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_is_a_404_only_wholly_off_the_area() {
    let files = Files(tempfile::tempdir().unwrap());
    let (app, places) = tokio::task::spawn_blocking(move || {
        let cases = cases(&files);
        let places: Vec<_> = cases
            .iter()
            .map(|c| {
                let types = c.engine.supported_query_types();
                (
                    c.id,
                    c.parameter,
                    c.inside,
                    c.south,
                    c.edge,
                    c.corner,
                    types,
                )
            })
            .collect();
        (router(cases), places)
    })
    .await
    .unwrap();

    for (id, parameter, inside, south, edge, corner, types) in places {
        let has = |kind: &str| types.iter().any(|t| t == kind);
        let query = |kind: &str, rest: String| {
            format!("/collections/{id}/{kind}?parameter-name={parameter}&{rest}")
        };
        let at = |(lon, lat): Point| format!("({lon} {lat})");
        if has("position") {
            let point = |p: Point| query("position", format!("coords=POINT{}", at(p)));
            assert!(ask(&app, &point(inside)).await.is_some(), "{id}: inside");
            assert!(ask(&app, &point(south)).await.is_none(), "{id}: outside");
            if let Some(corner) = corner {
                assert!(ask(&app, &point(corner)).await.is_none(), "{id}: corner");
            }
            // The edge between the two, bisected: one crossing, and where
            // the grid ends.
            let (mut on, mut off) = (inside.1, south.1);
            while on - off > 1e-4 {
                let middle = (on + off) / 2.0;
                match ask(&app, &point((inside.0, middle))).await {
                    Some(_) => on = middle,
                    None => off = middle,
                }
            }
            if let Some(edge) = edge {
                assert!((on - edge).abs() < 1e-3, "{id}: ends at {on}, not {edge}");
            }

            // MULTIPOINT: nulls for the points outside, in input order.
            let off = (south.0 + 0.25, south.1);
            let multi = |points: &[Point], limit: &str| {
                let points: Vec<String> = points.iter().map(|&p| at(p)).collect();
                query(
                    "position",
                    format!("coords=MULTIPOINT({}){limit}", points.join(",")),
                )
            };
            let mixed = ask(&app, &multi(&[off, inside, south], "")).await;
            let mixed = points(&mixed.unwrap_or_else(|| panic!("{id}: a mixed MULTIPOINT")));
            assert_eq!(mixed.first(), Some(&(off.0, true)), "{id}: {mixed:?}");
            assert_eq!(mixed.last(), Some(&(south.0, true)), "{id}: {mixed:?}");
            assert_eq!(mixed.len() % 3, 0, "{id}: {mixed:?}");
            assert!(ask(&app, &multi(&[off, south], "")).await.is_none(), "{id}");
            // `limit` never makes the outside points the whole question.
            let limited = ask(&app, &multi(&[off, inside], "&limit=1")).await;
            let limited = points(&limited.unwrap_or_else(|| panic!("{id}: limit=1")));
            assert_eq!(limited, [(off.0, true)], "{id}: limit=1");
        }

        // An area over the southern edge, one off the grid, and one in an
        // empty corner of the bbox. A radar site answers an area only at its
        // antenna (the exception README.md lists).
        let area = |[w, s, e, n]: [f64; 4]| query("area", format!("coords={w},{s},{e},{n}"));
        let box_at = |(lon, lat): Point, r: f64| [lon - r, lat - r, lon + r, lat + r];
        let across = [inside.0 - 0.2, south.1, inside.0 + 0.2, inside.1 + 0.05];
        assert!(
            ask(&app, &area(across)).await.is_some(),
            "{id}: area across"
        );
        assert!(ask(&app, &area(box_at(south, 0.2))).await.is_none(), "{id}");
        if let Some(corner) = corner {
            let corner = area(box_at(corner, 0.0005));
            assert!(ask(&app, &corner).await.is_none(), "{id}: area corner");
        }
        let radius = |p: Point, km: f64| {
            let coords = format!("coords=POINT{}&within={km}&within-units=km", at(p));
            query("radius", coords)
        };
        assert!(ask(&app, &radius(south, 20.0)).await.is_none(), "{id}");
        assert!(ask(&app, &radius(inside, 20.0)).await.is_some(), "{id}");

        if has("trajectory") {
            let line = |a: Point, b: Point| {
                let coords = format!("coords=LINESTRING({} {}, {} {})", a.0, a.1, b.0, b.1);
                query("trajectory", coords)
            };
            let east = |p: Point, by: f64| (p.0 + by, p.1);
            assert!(ask(&app, &line(south, inside)).await.is_some(), "{id}");
            assert!(
                ask(&app, &line(south, east(south, 1.0))).await.is_none(),
                "{id}"
            );
            if let Some(corner) = corner {
                let line = line(corner, east(corner, 0.0005));
                assert!(ask(&app, &line).await.is_none(), "{id}: path in the corner");
            }
        }
        if has("cube") {
            let cube = |[w, s, e, n]: [f64; 4]| query("cube", format!("bbox={w},{s},{e},{n}"));
            assert!(
                ask(&app, &cube(across)).await.is_some(),
                "{id}: cube across"
            );
            assert!(ask(&app, &cube(box_at(south, 0.2))).await.is_none(), "{id}");
        }
    }

    // A browser gets the "no data" page, naming the place.
    let uri = "/collections/zarr/position?coords=POINT(7%2040)&f=html";
    let (status, page) = send(&app, uri, "text/html").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("No data at this position"), "{page}");
}
