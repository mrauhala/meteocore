//! End-to-end EDR tests for the Zarr engine against the committed
//! `testdata/zarr-era5-t2m` fixture (regenerate with
//! `cargo run -p engine-zarr --example gen_fixture`).
//!
//! The fixture's fields are linear in lat/lon, so bilinear interpolation is
//! exact and values are predictable. The engine serves them in display
//! units (#1213): `t2m` (stored in K) as `0.1*lat + 0.01*lon + 0.5*t` °C,
//! `msl` (Pa) as `1013.25 + (lat - 55) - 0.2*lon + 0.5*t` hPa and `mtpr`
//! (kg m-2 s-1) as `0.5 + 0.1*(60 - lat) + 0.05*lon + 0.25*t` mm/h.

use std::path::PathBuf;

use chrono::{DateTime, TimeZone, Utc};
use ds_core::config::ZarrConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::map_engine::{MapEngine, OutputCrs};
use ds_core::model::CoverageResponse;
use engine_zarr::ZarrEngine;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/zarr-era5-t2m")
}

/// A value stored in K, as the engine serves it: in °C (#1213).
fn celsius(kelvin: f64) -> f64 {
    kelvin - 273.15
}

/// The fixture's fields in their served units at `(lon, lat)` and time
/// step `t`: `t2m` (and `t2m_packed`) in °C, `msl` in hPa, `mtpr` in mm/h.
fn served(parameter: &str, lon: f64, lat: f64, t: usize) -> f64 {
    let t = t as f64;
    match parameter {
        "t2m" | "t2m_packed" => 0.1 * lat + 0.01 * lon + 0.5 * t,
        "msl" => 1013.25 + (lat - 55.0) - 0.2 * lon + 0.5 * t,
        "mtpr" => 0.5 + 0.1 * (60.0 - lat) + 0.05 * lon + 0.25 * t,
        other => panic!("no fixture field {other}"),
    }
}

/// Write a tiny **forecast** Zarr V3 store (dims `init_time, lead_time, lat,
/// lon`, CF `forecast_reference_time` + `forecast_period`) to `dir`. Two runs;
/// the data encodes the run index so a test can prove the *latest* run is used.
/// `temp[init, lead, lat, lon] = init*1000 + lead_idx + 0.1*lat + 0.01*lon`.
fn write_forecast_store(dir: &std::path::Path) {
    use zarrs::array::{codec::GzipCodec, data_type, ArrayBuilder, ArraySubset};
    use zarrs::filesystem::FilesystemStore;
    use zarrs::group::GroupBuilder;

    let obj = |v: serde_json::Value| v.as_object().unwrap().clone();
    let store = std::sync::Arc::new(FilesystemStore::new(dir).unwrap());
    GroupBuilder::new()
        .build(store.clone(), "/")
        .unwrap()
        .store_metadata()
        .unwrap();

    // Two runs: 2026-01-01 00Z and 12Z (12Z is the latest), as "seconds since".
    let run0 = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .timestamp();
    let run1 = Utc
        .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
        .unwrap()
        .timestamp();
    let coord = |path: &str, vals: Vec<i64>, dim: &str, at: serde_json::Value| {
        let a = ArrayBuilder::new(
            vec![vals.len() as u64],
            vec![vals.len() as u64],
            data_type::int64(),
            0i64,
        )
        .dimension_names(Some([dim]))
        .attributes(obj(at))
        .build(store.clone(), path)
        .unwrap();
        a.store_metadata().unwrap();
        a.store_chunk(&[0], vals).unwrap();
    };
    coord(
        "/init_time",
        vec![run0, run1],
        "init_time",
        serde_json::json!({"units":"seconds since 1970-01-01","standard_name":"forecast_reference_time"}),
    );
    coord(
        "/lead_time",
        vec![0, 3600, 7200],
        "lead_time",
        serde_json::json!({"units":"seconds","standard_name":"forecast_period"}),
    );
    let lats = [60.0_f64, 59.0];
    let lons = [10.0_f64, 11.0];
    let fcoord = |path: &str, vals: &[f64], dim: &str, at: serde_json::Value| {
        let a = ArrayBuilder::new(
            vec![vals.len() as u64],
            vec![vals.len() as u64],
            data_type::float64(),
            f64::NAN,
        )
        .dimension_names(Some([dim]))
        .attributes(obj(at))
        .build(store.clone(), path)
        .unwrap();
        a.store_metadata().unwrap();
        a.store_chunk(&[0], vals.to_vec()).unwrap();
    };
    fcoord(
        "/latitude",
        &lats,
        "latitude",
        serde_json::json!({"units":"degrees_north","standard_name":"latitude"}),
    );
    fcoord(
        "/longitude",
        &lons,
        "longitude",
        serde_json::json!({"units":"degrees_east","standard_name":"longitude"}),
    );

    let mut temp = Vec::new();
    for init in 0..2 {
        for lead in 0..3 {
            for &lat in &lats {
                for &lon in &lons {
                    temp.push((init as f64 * 1000.0 + lead as f64 + 0.1 * lat + 0.01 * lon) as f32);
                }
            }
        }
    }
    let a = ArrayBuilder::new(
        vec![2, 3, 2, 2],
        vec![2, 3, 2, 2],
        data_type::float32(),
        f32::NAN,
    )
    .dimension_names(Some(["init_time", "lead_time", "latitude", "longitude"]))
    .bytes_to_bytes_codecs(vec![std::sync::Arc::new(GzipCodec::new(5).unwrap())])
    .attributes(obj(
        serde_json::json!({"units":"K","long_name":"temperature"}),
    ))
    .build(store.clone(), "/temp")
    .unwrap();
    a.store_metadata().unwrap();
    a.store_chunks(
        &ArraySubset::new_with_shape(a.chunk_grid_shape().to_vec()),
        temp,
    )
    .unwrap();
}

/// A geographic store whose longitude axis runs every 2° from −178 to 178
/// (so an area query across the seam lands on native-resolution cells on
/// both sides), three latitudes, two timesteps, field
/// `300 + 0.1·lat + 0.01·lon + t`.
fn write_seam_store(dir: &std::path::Path) {
    use zarrs::array::{data_type, ArrayBuilder, ArraySubset};
    use zarrs::filesystem::FilesystemStore;
    use zarrs::group::GroupBuilder;

    let obj = |v: serde_json::Value| v.as_object().unwrap().clone();
    let store = std::sync::Arc::new(FilesystemStore::new(dir).unwrap());
    GroupBuilder::new()
        .build(store.clone(), "/")
        .unwrap()
        .store_metadata()
        .unwrap();
    let fcoord = |path: &str, vals: &[f64], dim: &str, at: serde_json::Value| {
        let a = ArrayBuilder::new(
            vec![vals.len() as u64],
            vec![vals.len() as u64],
            data_type::float64(),
            f64::NAN,
        )
        .dimension_names(Some([dim]))
        .attributes(obj(at))
        .build(store.clone(), path)
        .unwrap();
        a.store_metadata().unwrap();
        a.store_chunk(&[0], vals.to_vec()).unwrap();
    };
    let t0 = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .timestamp() as f64;
    fcoord(
        "/time",
        &[t0, t0 + 3600.0],
        "time",
        serde_json::json!({"units":"seconds since 1970-01-01","standard_name":"time"}),
    );
    let lats = [20.0_f64, 15.0, 10.0];
    let lons: Vec<f64> = (0..179).map(|i| -178.0 + 2.0 * i as f64).collect();
    fcoord(
        "/lat",
        &lats,
        "lat",
        serde_json::json!({"units":"degrees_north","standard_name":"latitude"}),
    );
    fcoord(
        "/lon",
        &lons,
        "lon",
        serde_json::json!({"units":"degrees_east","standard_name":"longitude"}),
    );
    let mut temp = Vec::new();
    for t in 0..2 {
        for &lat in &lats {
            for &lon in lons.iter() {
                temp.push((300.0 + 0.1 * lat + 0.01 * lon + t as f64) as f32);
            }
        }
    }
    let a = ArrayBuilder::new(
        vec![2, 3, 179],
        vec![2, 3, 179],
        data_type::float32(),
        f32::NAN,
    )
    .dimension_names(Some(["time", "lat", "lon"]))
    .attributes(obj(
        serde_json::json!({"units":"K","long_name":"temperature"}),
    ))
    .build(store.clone(), "/temp")
    .unwrap();
    a.store_metadata().unwrap();
    a.store_chunks(
        &ArraySubset::new_with_shape(a.chunk_grid_shape().to_vec()),
        temp,
    )
    .unwrap();
}

/// A plain geographic store with one timestep, the given axes and one
/// constant-valued float32 variable per name — for the request-budget tests.
fn write_grid_store(dir: &std::path::Path, lats: &[f64], lons: &[f64], names: &[&str]) {
    use zarrs::array::{data_type, ArrayBuilder, ArraySubset};
    use zarrs::filesystem::FilesystemStore;
    use zarrs::group::GroupBuilder;

    let obj = |v: serde_json::Value| v.as_object().unwrap().clone();
    let store = std::sync::Arc::new(FilesystemStore::new(dir).unwrap());
    GroupBuilder::new()
        .build(store.clone(), "/")
        .unwrap()
        .store_metadata()
        .unwrap();
    let fcoord = |path: &str, vals: &[f64], dim: &str, at: serde_json::Value| {
        let a = ArrayBuilder::new(
            vec![vals.len() as u64],
            vec![vals.len() as u64],
            data_type::float64(),
            f64::NAN,
        )
        .dimension_names(Some([dim]))
        .attributes(obj(at))
        .build(store.clone(), path)
        .unwrap();
        a.store_metadata().unwrap();
        a.store_chunk(&[0], vals.to_vec()).unwrap();
    };
    let t0 = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .timestamp() as f64;
    fcoord(
        "/time",
        &[t0],
        "time",
        serde_json::json!({"units":"seconds since 1970-01-01","standard_name":"time"}),
    );
    fcoord(
        "/lat",
        lats,
        "lat",
        serde_json::json!({"units":"degrees_north","standard_name":"latitude"}),
    );
    fcoord(
        "/lon",
        lons,
        "lon",
        serde_json::json!({"units":"degrees_east","standard_name":"longitude"}),
    );
    let n = lats.len() as u64 * lons.len() as u64;
    for (i, name) in names.iter().enumerate() {
        let a = ArrayBuilder::new(
            vec![1, lats.len() as u64, lons.len() as u64],
            vec![1, lats.len() as u64, lons.len() as u64],
            data_type::float32(),
            f32::NAN,
        )
        .dimension_names(Some(["time", "lat", "lon"]))
        .attributes(obj(serde_json::json!({"units":"K","long_name":name})))
        .build(store.clone(), &format!("/{name}"))
        .unwrap();
        a.store_metadata().unwrap();
        a.store_chunks(
            &ArraySubset::new_with_shape(a.chunk_grid_shape().to_vec()),
            vec![i as f32; n as usize],
        )
        .unwrap();
    }
}

/// Review on #674: the two hard caps on the blocking store read must reject,
/// not just exist.
#[test]
fn area_query_caps_variables_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..9).map(|i| format!("v{i}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    write_grid_store(dir.path(), &[52.0, 51.0], &[10.0, 11.0], &refs);
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let e = ZarrEngine::new("many", &cfg).unwrap();
    assert_eq!(e.get_parameters().len(), 9);
    let err = e
        .query_area("10,51,11,52", None, None, None, None)
        .unwrap_err();
    match err {
        ds_core::error::DataServerError::QueryTooLarge(m) => {
            assert!(m.contains("parameter-name"), "{m}")
        }
        other => panic!("expected QueryTooLarge, got {other}"),
    }
    // Selecting a subset is fine.
    let qr = single(
        e.query_area("10,51,11,52", None, Some(&names[..2]), None, None)
            .unwrap(),
    );
    assert_eq!(qr.ranges.len(), 2);
}

#[test]
fn area_query_budgets_the_native_read() {
    // 1100 × 1000 native cells > the 1M-value budget even though the output
    // grid is coarsened to 256 × 256.
    let dir = tempfile::tempdir().unwrap();
    let lats: Vec<f64> = (0..1000).map(|i| 80.0 - i as f64 * 0.1).collect();
    let lons: Vec<f64> = (0..1100).map(|i| -100.0 + i as f64 * 0.1).collect();
    write_grid_store(dir.path(), &lats, &lons, &["t"]);
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let e = ZarrEngine::new("fine", &cfg).unwrap();
    let err = e
        .query_area("-100,-20,10,80", None, None, None, None)
        .unwrap_err();
    match err {
        ds_core::error::DataServerError::QueryTooLarge(m) => {
            assert!(m.contains("native-resolution"), "{m}")
        }
        other => panic!("expected QueryTooLarge, got {other}"),
    }
    // A sub-budget window of the same store succeeds.
    let qr = single(
        e.query_area("-50,20,-40,30", None, None, None, None)
            .unwrap(),
    );
    assert_eq!(qr.ranges["t"].shape, vec![1, 100, 100]);
}

/// #1436: an area wider than 256 native cells is answered at the store's
/// native resolution while it fits the value budget, no longer coarsened
/// to 256 × 256, and a native answer carries no resolution member.
#[test]
fn area_query_wider_than_256_cells_answers_at_native_resolution() {
    let dir = tempfile::tempdir().unwrap();
    // 0.125° cells, exact in binary so the outer cell centres meet the
    // outer nodes exactly: 600 columns from 0° E, 320 rows down from 60° N.
    let lats: Vec<f64> = (0..320).map(|i| 59.9375 - i as f64 * 0.125).collect();
    let lons: Vec<f64> = (0..600).map(|i| 0.0625 + i as f64 * 0.125).collect();
    write_grid_store(dir.path(), &lats, &lons, &["t"]);
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let e = ZarrEngine::new("wide", &cfg).unwrap();
    let qr = single(e.query_area("0,20,75,60", None, None, None, None).unwrap());
    assert_eq!(qr.ranges["t"].shape, vec![1, 320, 600]);
    let ds_core::model::DomainDescription::Grid {
        x, y, coarsened, ..
    } = &qr.domain
    else {
        panic!("expected a Grid domain");
    };
    assert_eq!(*coarsened, None, "native: no resolution member");
    assert_eq!((x[0], x[1], x[599]), (0.0625, 0.1875, 74.9375));
    assert_eq!((y[0], y[1], y[319]), (59.9375, 59.8125, 20.0625));
    // The store's 0 K everywhere, served in °C.
    assert!(qr.ranges["t"]
        .values
        .iter()
        .all(|v| *v == Some(celsius(0.0))));
}

/// engine-zarr registers its own `zstd` codec; zarrs' `zstd` feature is off.
/// A V3 array whose codecs name `zstd`, as zarr-python writes it, with a
/// frame from the zstd library rather than the engine's encoder, opens and
/// reads through the engine. Without the plugin the name is unknown and the
/// variable cannot be opened.
#[test]
fn zstd_v3_store_opens_and_decodes_through_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    write_grid_store(dir.path(), &[52.0, 51.0], &[10.0, 11.0], &[]);
    let metadata = serde_json::json!({
        "zarr_format": 3,
        "node_type": "array",
        "shape": [1, 2, 2],
        "data_type": "float32",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [1, 2, 2]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": "NaN",
        "codecs": [
            {"name": "bytes", "configuration": {"endian": "little"}},
            {"name": "zstd", "configuration": {"level": 3, "checksum": true}}
        ],
        "attributes": {"units": "K", "long_name": "2 metre temperature"},
        "dimension_names": ["time", "lat", "lon"]
    });
    let array = dir.path().join("t2m");
    std::fs::create_dir_all(array.join("c/0/0")).unwrap();
    std::fs::write(
        array.join("zarr.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    // Rows are latitudes 52, 51; columns longitudes 10, 11.
    let kelvin = [280.0f32, 281.0, 282.0, 283.0];
    let raw: Vec<u8> = kelvin.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut compressor = zstd::bulk::Compressor::new(3).unwrap();
    compressor.include_checksum(true).unwrap();
    std::fs::write(array.join("c/0/0/0"), compressor.compress(&raw).unwrap()).unwrap();

    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let e = ZarrEngine::new("zstd", &cfg).expect("open a zstd store");
    assert_eq!(e.get_parameters(), ["t2m"]);
    for (point, expected) in [
        ("POINT(10 52)", celsius(280.0)),
        ("POINT(11 51)", celsius(283.0)),
        ("POINT(10.5 51.5)", celsius(281.5)),
    ] {
        let qr = single(e.query_position(point, None, None, None, None).unwrap());
        let v = qr.ranges["t2m"].values[0].unwrap();
        assert!(
            (v - expected).abs() < 1e-4,
            "{point} = {v}, expected {expected}"
        );
    }
    // The box covers the four cells, not just their centres.
    let qr = single(
        e.query_area("9.5,50.5,11.5,52.5", None, None, None, None)
            .unwrap(),
    );
    let nd = &qr.ranges["t2m"];
    assert_eq!(nd.shape, vec![1, 2, 2]);
    for (v, k) in nd.values.iter().zip(kelvin) {
        let v = v.expect("an area cell is null");
        assert!((v - celsius(f64::from(k))).abs() < 1e-4, "{v} vs {k} K");
    }
}

/// Review on #674: an antimeridian-crossing area bbox used to produce an
/// all-null 200 because the store window needs min ≤ max. It is now read
/// as one window per side of the seam.
#[test]
fn area_query_across_the_antimeridian_reads_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    write_seam_store(dir.path());
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let e = ZarrEngine::new("seam", &cfg).unwrap();
    let qr = single(
        e.query_area("170,8,-170,22", None, None, None, None)
            .unwrap(),
    );
    let ds_core::model::DomainDescription::Grid { x, y, t, .. } = &qr.domain else {
        panic!("expected a Grid domain");
    };
    assert_eq!(t.as_ref().map(Vec::len), Some(2));
    // One ascending axis, on past 180° (#1679).
    assert!(x.windows(2).all(|pair| pair[0] < pair[1]), "{x:?}");
    assert!(x.iter().any(|&lon| lon < 180.0) && x.iter().any(|&lon| lon > 180.0));
    let nd = &qr.ranges["temp"];
    let per_t = x.len() * y.len();
    let (mut east_side, mut west_side) = (0, 0);
    for (iy, &lat) in y.iter().enumerate() {
        for (ix, &lon) in x.iter().enumerate() {
            let lon = ds_core::geo::crs84_lon(lon);
            let v = nd.values[iy * x.len() + ix];
            let v1 = nd.values[per_t + iy * x.len() + ix];
            // Cells beyond the outermost native columns (|lon| > 178) are
            // off-grid and null; every other cell carries the field.
            if lon.abs() <= 178.0 && (10.0..=20.0).contains(&lat) {
                let v = v.unwrap_or_else(|| panic!("({lon}, {lat}) is null"));
                let exp = celsius(300.0 + 0.1 * lat + 0.01 * lon);
                assert!(
                    (v - exp).abs() < 1e-3,
                    "({lon}, {lat}) = {v}, expected {exp}"
                );
                assert!(
                    (v1.unwrap() - v - 1.0).abs() < 1e-3,
                    "second step rises by 1"
                );
                if lon > 0.0 {
                    east_side += 1
                } else {
                    west_side += 1
                }
            }
        }
    }
    assert!(
        east_side > 0 && west_side > 0,
        "both sides of the seam: {east_side}/{west_side}"
    );
}

#[test]
fn forecast_uses_latest_run_with_lead_as_time() {
    let dir = tempfile::tempdir().unwrap();
    write_forecast_store(dir.path());
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        endpoint: None,
        bucket: None,
        path: None,
        zarr_version: Some(3),
        parameters: None,
        poll_interval_secs: 300,
        cache_mb: Some(ds_core::config::CacheSize::Mib(16)),
        icechunk: None,
    };
    let e = ZarrEngine::new("fc", &cfg).expect("open forecast store");
    assert_eq!(e.get_parameters(), vec!["temp".to_string()]);
    // No `standard_name` attribute: none is invented.
    assert_eq!(e.get_parameter_descriptions()["temp"].standard_name, None);

    // Temporal extent = the LATEST run (12Z) + leads [0h,1h,2h] → 12:00..14:00.
    let (first, last) = e.get_temporal_extent().unwrap();
    assert_eq!(first, Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());
    assert_eq!(last, Utc.with_ymd_and_hms(2026, 1, 1, 14, 0, 0).unwrap());
    assert_eq!(e.get_available_times().unwrap().len(), 3);

    // A position query at (lon=10, lat=60) must read the LATEST run (init=1):
    // value = 1*1000 + lead_idx + 0.1*60 + 0.01*10 = 1006.1, 1007.1, 1008.1
    // K, served in °C.
    let qr = single(
        e.query_position("POINT(10 60)", None, None, None, None)
            .unwrap(),
    );
    let vals = &qr.ranges.get("temp").unwrap().values;
    assert_eq!(vals.len(), 3);
    assert!(
        (vals[0].unwrap() - celsius(1006.1)).abs() < 0.05,
        "lead0 {:?}",
        vals[0]
    );
    assert!(
        (vals[2].unwrap() - celsius(1008.1)).abs() < 0.05,
        "lead2 {:?}",
        vals[2]
    );

    // The MAP render path (`read_window`, used by WMS/Maps/Tiles) must pin to
    // the same latest run. Render over the grid extent at the first valid time
    // (latest run, lead 0); every pixel must come from init=1 (value ≥ 1000
    // K), never init=0 (~6 K).
    let tile = e
        .get_raster_tile(
            [9.5, 58.5, 11.5, 60.5],
            8,
            8,
            Some(first),
            &OutputCrs::Wgs84,
            Some("temp"),
            None,
            None,
        )
        .unwrap();
    let rendered: Vec<f64> = tile.values.iter_values().flatten().collect();
    assert!(!rendered.is_empty(), "render path produced no data");
    assert!(
        rendered.iter().all(|&v| v >= celsius(1000.0)),
        "raster render must read the latest run (init=1), got {rendered:?}"
    );
}

/// Model runs as EDR instances (#337): every run on the reference axis is an
/// instance with its own valid times, selectable on EDR queries, the render
/// path and the two cache-key resolvers.
#[test]
fn forecast_runs_are_instances_and_selectable() {
    let dir = tempfile::tempdir().unwrap();
    write_forecast_store(dir.path());
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let e = ZarrEngine::new("fc", &cfg).unwrap();
    let run0 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let run1 = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();

    assert!(e.has_instances());
    // The run axis without any run's valid times (#1006).
    assert_eq!(e.instance_reference_times(), vec![run0, run1]);
    // The newest run, O(1) from the same catalog (#1500).
    assert_eq!(e.latest_reference_time(), Some(run1));
    let inst = e.get_instances();
    assert_eq!(
        inst.iter().map(|r| r.reference_time).collect::<Vec<_>>(),
        vec![run0, run1],
        "ascending by reference time"
    );
    assert_eq!(inst[0].instance_id(), "2026-01-01T00:00:00Z");
    assert_eq!(
        inst[0].valid_times,
        vec![
            run0,
            run0 + chrono::Duration::hours(1),
            run0 + chrono::Duration::hours(2)
        ]
    );
    assert_eq!(e.find_instance(run0).unwrap().valid_times.len(), 3);
    assert!(e.find_instance(run0 + chrono::Duration::hours(6)).is_none());
    assert_eq!(e.raster_info().reference_times, vec![run0, run1]);

    // EDR position against run 0: value = 0*1000 + lead + 0.1*60 + 0.01*10
    // K, served in °C.
    let qr = single(
        e.query_position("POINT(10 60)", None, None, None, Some(run0))
            .unwrap(),
    );
    let ds_core::model::DomainDescription::PointSeries { t, .. } = &qr.domain else {
        panic!("expected PointSeries");
    };
    assert_eq!(t[0], run0, "valid times belong to the selected run");
    let vals = &qr.ranges["temp"].values;
    assert!((vals[0].unwrap() - celsius(6.1)).abs() < 0.05, "{vals:?}");
    assert!((vals[2].unwrap() - celsius(8.1)).abs() < 0.05, "{vals:?}");
    // A datetime window inside run 0's valid times but outside run 1's.
    let qr = single(
        e.query_position(
            "POINT(10 60)",
            Some((run0, run0 + chrono::Duration::hours(1))),
            None,
            None,
            Some(run0),
        )
        .unwrap(),
    );
    assert_eq!(qr.ranges["temp"].values.len(), 2);
    // Area against run 0 reads run 0 too.
    let qr = single(
        e.query_area("9.5,58.5,11.5,60.5", None, None, None, Some(run0))
            .unwrap(),
    );
    assert!(qr.ranges["temp"]
        .values
        .iter()
        .flatten()
        .all(|&v| v < celsius(1000.0)));
    // Unknown run → ReferenceTimeNotFound; None → latest.
    let err = e
        .query_position(
            "POINT(10 60)",
            None,
            None,
            None,
            Some(run0 + chrono::Duration::hours(3)),
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            ds_core::error::DataServerError::ReferenceTimeNotFound(_)
        ),
        "{err}"
    );

    // A trajectory against a run (an EDR instance trajectory, #924) reads
    // that run's steps and values (run 1's are 1000 K higher), the latest
    // without one; an unknown run is ReferenceTimeNotFound, never a fallback.
    let path = "LINESTRING(10.2 59.2, 10.8 59.8)";
    let trajectory = |run: Option<DateTime<Utc>>| -> Vec<(DateTime<Utc>, Vec<f64>)> {
        let coverages = match e.query_trajectory(path, None, None, None, run).unwrap() {
            CoverageResponse::Collection(coverages) => coverages,
            CoverageResponse::Single(coverage) => vec![coverage],
        };
        coverages
            .into_iter()
            .map(|c| {
                let ds_core::model::DomainDescription::Trajectory { nodes, .. } = &c.domain else {
                    panic!("expected a Trajectory domain");
                };
                let values = c.ranges["temp"].values.iter().flatten().copied().collect();
                (nodes[0].0, values)
            })
            .collect()
    };
    for (run, values) in [
        (run0, celsius(0.0)..celsius(1000.0)),
        (run1, celsius(1000.0)..celsius(2000.0)),
    ] {
        let steps = trajectory(Some(run));
        let times: Vec<DateTime<Utc>> = steps.iter().map(|(t, _)| *t).collect();
        let expected: Vec<DateTime<Utc>> =
            (0..3).map(|h| run + chrono::Duration::hours(h)).collect();
        assert_eq!(times, expected, "{run}: the run's own steps");
        for (t, sampled) in &steps {
            assert!(
                !sampled.is_empty() && sampled.iter().all(|v| values.contains(v)),
                "{run} {t}: {sampled:?}"
            );
        }
    }
    assert_eq!(trajectory(None), trajectory(Some(run1)), "the latest run");
    let err = e
        .query_trajectory(
            path,
            None,
            None,
            None,
            Some(run0 + chrono::Duration::hours(3)),
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            ds_core::error::DataServerError::ReferenceTimeNotFound(_)
        ),
        "{err}"
    );

    // Render path honours the run, and the cache-key resolvers agree with it.
    let tile = e
        .get_raster_tile(
            [9.5, 58.5, 11.5, 60.5],
            4,
            4,
            Some(run0),
            &OutputCrs::Wgs84,
            Some("temp"),
            None,
            Some(run0),
        )
        .unwrap();
    let rendered: Vec<f64> = tile.values.iter_values().flatten().collect();
    assert!(
        !rendered.is_empty() && rendered.iter().all(|&v| v < celsius(1000.0)),
        "{rendered:?}"
    );
    assert_eq!(e.resolve_reference_time(None, None), Some(run1));
    assert_eq!(e.resolve_reference_time(None, Some(run0)), Some(run0));
    assert_eq!(
        e.resolve_time(Some(run0 + chrono::Duration::minutes(40)), Some(run0)),
        Some(run0 + chrono::Duration::hours(1))
    );
    assert_eq!(
        e.resolve_time(None, None),
        Some(run1 + chrono::Duration::hours(2))
    );
    // A map naming run 0 selects on its own valid times (#337), which the
    // advertised axis, run 1's, lacks.
    assert_eq!(
        e.run_times(Some("temp"), run0).as_deref(),
        Some(inst[0].valid_times.as_slice())
    );
    assert!(!e.raster_info().times.contains(&run0));
    assert_eq!(e.run_times(None, run0 + chrono::Duration::hours(3)), None);

    // A non-forecast store has no instances and ignores reference_time.
    let plain = engine();
    assert!(!plain.has_instances() && plain.get_instances().is_empty());
    assert!(plain.raster_info().reference_times.is_empty());
    assert_eq!(plain.resolve_reference_time(None, None), None);
    assert!(plain
        .query_position("POINT(5.5 54.5)", None, None, None, Some(run0))
        .is_ok());
}

fn config(parameters: Option<Vec<String>>) -> ZarrConfig {
    ZarrConfig {
        data_path: Some(fixture_dir().to_string_lossy().into_owned().into()),
        endpoint: None,
        bucket: None,
        path: None,
        zarr_version: Some(3),
        parameters,
        poll_interval_secs: 300,
        cache_mb: Some(ds_core::config::CacheSize::Mib(256)),
        icechunk: None,
    }
}

fn engine() -> ZarrEngine {
    assert!(fixture_dir().exists(), "zarr-era5-t2m fixture missing");
    ZarrEngine::new("zarr-test", &config(None)).expect("open fixture")
}

fn single(resp: CoverageResponse) -> ds_core::model::QueryResult {
    match resp {
        CoverageResponse::Single(qr) => qr,
        CoverageResponse::Collection(_) => panic!("expected a Single coverage"),
    }
}

/// #1309: a plain store's decoded-chunk cache is built empty, so it
/// demands nothing; its object cache holds the stored chunks.
#[test]
fn a_plain_store_demands_no_decoded_chunks() {
    let demand = engine().decoded_cache_demand().expect("published at load");
    assert_eq!(demand.bytes, 0);
    assert!(demand.inputs.is_empty());
    assert!(demand.rule.contains("plain store"), "{}", demand.rule);
    assert_eq!(demand.setting, "[zarr.icechunk] decoded_cache_mb");
}

/// A range's precision is its array's data type (#1341): the float32
/// arrays' values are `f32`, unit conversion and interpolation adding no
/// digits; the packed int16 `t2m_packed` keeps `f64`, as its unpacked type
/// is not stated. Position, area and trajectory alike.
#[test]
fn ranges_carry_their_array_precision() {
    use ds_core::model::{QueryResult, ValuePrecision};

    let e = engine();
    let t = e.get_available_times().unwrap()[0];
    let coverages = |response: CoverageResponse| -> Vec<QueryResult> {
        match response {
            CoverageResponse::Single(qr) => vec![qr],
            CoverageResponse::Collection(qrs) => qrs,
        }
    };
    let position = e
        .query_position("POINT(5.5 54.5)", None, None, None, None)
        .unwrap();
    let area = e
        .query_area(
            "POLYGON((3 52, 8 52, 3 57, 3 52))",
            Some((t, t)),
            None,
            None,
            None,
        )
        .unwrap();
    let trajectory = e
        .query_trajectory("LINESTRING(1 50, 5 54, 9 54)", None, None, None, None)
        .unwrap();
    for (query, response) in [
        ("position", position),
        ("area", area),
        ("trajectory", trajectory),
    ] {
        for qr in coverages(response) {
            assert_eq!(qr.ranges.len(), 4, "{query}");
            for (name, range) in &qr.ranges {
                let want = if name == "t2m_packed" {
                    ValuePrecision::F64
                } else {
                    ValuePrecision::F32
                };
                assert_eq!(range.precision, want, "{query} {name}");
            }
        }
    }
}

#[test]
fn lists_data_variables_sorted() {
    let params = engine().get_parameters();
    assert_eq!(params, ["msl", "mtpr", "t2m", "t2m_packed"]);
}

#[test]
fn parameter_descriptions_carry_units_and_label() {
    let descs = engine().get_parameter_descriptions();
    let t2m = descs.get("t2m").unwrap();
    assert_eq!(t2m.unit, "°C");
    assert_eq!(t2m.label, "2 metre temperature");
    // The CF `standard_name` attribute is passed through for EDR's
    // `observedProperty.id` (#273), in collection metadata and query results.
    assert_eq!(t2m.standard_name.as_deref(), Some("air_temperature"));
    let qr = single(
        engine()
            .query_position("POINT(5.5 54.5)", None, None, None, None)
            .unwrap(),
    );
    assert_eq!(
        qr.parameters["t2m"].standard_name.as_deref(),
        Some("air_temperature")
    );
}

/// #1213: each array is served in the display unit of its CF `units`, on
/// every path: K as °C, Pa as hPa and ERA5's `kg m**-2 s**-1` as mm/h. At a
/// cell centre and between cells, the map pixel, the EDR position value
/// (what GetFeatureInfo answers) and an area cell agree and equal the
/// stored field converted; every report names the served unit.
#[test]
fn values_are_served_in_display_units() {
    use ds_core::wind::WindSource;

    let e = engine();
    let step = 2;
    let t = e.get_available_times().unwrap()[step];
    let units = [
        ("msl", "hPa"),
        ("mtpr", "mm/h"),
        ("t2m", "°C"),
        ("t2m_packed", "°C"),
    ];
    let descriptions = e.get_parameter_descriptions();
    let info = e.raster_info();
    let wind = e.wind_facts();
    for (name, unit) in units {
        assert_eq!(descriptions[name].unit, unit, "{name}");
        assert_eq!(info.parameter_unit(Some(name)), Some(unit), "{name}");
        let facts = wind.parameters.iter().find(|p| p.name == name).unwrap();
        assert_eq!(facts.unit, unit, "{name}");
    }

    // A cell centre, and a point between four cells.
    for (lon, lat) in [(8.0, 54.0), (5.5, 54.5)] {
        let names: Vec<String> = units.iter().map(|(n, _)| n.to_string()).collect();
        let position = single(
            e.query_position(
                &format!("POINT({lon} {lat})"),
                Some((t, t)),
                Some(&names),
                None,
                None,
            )
            .unwrap(),
        );
        let d = 0.25;
        let area = single(
            e.query_area(
                &format!(
                    "POLYGON(({w} {s}, {e} {s}, {e} {n}, {w} {n}, {w} {s}))",
                    w = lon - d,
                    s = lat - d,
                    e = lon + d,
                    n = lat + d
                ),
                Some((t, t)),
                Some(&names),
                None,
                None,
            )
            .unwrap(),
        );
        for (name, unit) in units {
            // The packed copy holds the field to 0.01 K.
            let tolerance = if name == "t2m_packed" { 6e-3 } else { 1e-3 };
            let expected = served(name, lon, lat, step);
            assert_eq!(position.parameters[name].unit, unit, "{name}");
            let value = position.ranges[name].values[0].unwrap();
            assert!(
                (value - expected).abs() < tolerance,
                "{name} at ({lon}, {lat}): {value}, expected {expected} {unit}"
            );
            let tile = e
                .get_raster_tile(
                    [lon - d, lat - d, lon + d, lat + d],
                    1,
                    1,
                    Some(t),
                    &OutputCrs::Wgs84,
                    Some(name),
                    None,
                    None,
                )
                .unwrap();
            let pixel = tile.values.value_at(0).unwrap();
            assert!(
                (pixel - value).abs() < 1e-9,
                "{name} at ({lon}, {lat}): pixel {pixel}, position {value}"
            );
            assert_eq!(area.parameters[name].unit, unit, "{name}");
            let cells: Vec<f64> = area.ranges[name].values.iter().flatten().copied().collect();
            assert!(!cells.is_empty(), "{name}: no area cell");
            // Each area cell lies within the fields' change across the
            // half-degree square around the point.
            for cell in cells {
                assert!(
                    (cell - expected).abs() < 0.5,
                    "{name} area cell {cell}, expected about {expected} {unit}"
                );
            }
        }
    }
}

/// A variable of [`write_cf_store`]: its name, CF `units`, `standard_name`
/// when given, `scale_factor`, and nine values, row 59°N first, west first.
type CfVariable<'a> = (&'a str, &'a str, Option<&'a str>, f64, [f32; 9]);

/// Write a one-step store on a 3 × 3 lat/lon grid (59–61°N, 24–26°E)
/// holding `variables`.
fn write_cf_store(dir: &std::path::Path, variables: &[CfVariable<'_>]) {
    use zarrs::array::{data_type, ArrayBuilder};
    use zarrs::filesystem::FilesystemStore;
    use zarrs::group::GroupBuilder;

    let store = std::sync::Arc::new(FilesystemStore::new(dir).unwrap());
    GroupBuilder::new()
        .build(store.clone(), "/")
        .unwrap()
        .store_metadata()
        .unwrap();
    for (name, values, units) in [
        ("time", vec![0.0], "hours since 2026-01-01"),
        ("lat", vec![59.0, 60.0, 61.0], "degrees_north"),
        ("lon", vec![24.0, 25.0, 26.0], "degrees_east"),
    ] {
        let array = ArrayBuilder::new(
            vec![values.len() as u64],
            vec![values.len() as u64],
            data_type::float64(),
            f64::NAN,
        )
        .dimension_names(Some([name]))
        .attributes(
            serde_json::json!({ "units": units })
                .as_object()
                .unwrap()
                .clone(),
        )
        .build(store.clone(), &format!("/{name}"))
        .unwrap();
        array.store_metadata().unwrap();
        array.store_chunk(&[0], values).unwrap();
    }
    for (name, units, standard_name, scale, values) in variables {
        let mut attributes = serde_json::json!({ "units": units, "scale_factor": scale });
        if let Some(standard_name) = standard_name {
            attributes["standard_name"] = (*standard_name).into();
        }
        let array = ArrayBuilder::new(vec![1, 3, 3], vec![1, 3, 3], data_type::float32(), f32::NAN)
            .dimension_names(Some(["time", "lat", "lon"]))
            .attributes(attributes.as_object().unwrap().clone())
            .build(store.clone(), &format!("/{name}"))
            .unwrap();
        array.store_metadata().unwrap();
        array.store_chunk(&[0, 0, 0], values.to_vec()).unwrap();
    }
}

/// CF's unit `1` is served in % where the array's `standard_name` names a
/// fraction (relative humidity, an area fraction), after CF unpacking, on
/// the map, EDR position, area and trajectory alike, and every report of
/// the unit says `%`. A mass fraction, a flag and an array without a
/// standard name keep `1` and their stored values: the array's own name
/// decides nothing.
#[test]
fn cf_fractions_in_unit_1_are_served_in_percent() {
    use ds_core::wind::WindSource;

    const RH: [f32; 9] = [0.51, 0.55, 0.6, 0.65, 0.7, 0.75, 0.8, 0.85, 0.88];
    let dir = tempfile::tempdir().unwrap();
    write_cf_store(
        dir.path(),
        &[
            ("rh", "1", Some("relative_humidity"), 1.0, RH),
            // Packed at 0.01 per count: the centre's 40 is 0.4, served as 40 %.
            (
                "tcc",
                "1",
                Some("cloud_area_fraction"),
                0.01,
                [0., 10., 20., 30., 40., 50., 60., 70., 95.],
            ),
            ("q", "1", Some("specific_humidity"), 1.0, [0.005; 9]),
            (
                "lsm",
                "1",
                Some("land_binary_mask"),
                1.0,
                [0., 1., 1., 0., 1., 1., 0., 0., 1.],
            ),
            ("relative_humidity", "1", None, 1.0, RH),
        ],
    );
    let config = ZarrConfig::auto_local(dir.path().to_string_lossy().into_owned());
    let e = ZarrEngine::new("cf-fractions", &config).unwrap();
    let t = e.get_available_times().unwrap()[0];
    let cases = [
        ("lsm", "1", 1.0),
        ("q", "1", 0.005),
        ("relative_humidity", "1", 0.7),
        ("rh", "%", 70.0),
        ("tcc", "%", 40.0),
    ];
    let names: Vec<String> = cases.iter().map(|(n, ..)| n.to_string()).collect();
    assert_eq!(e.get_parameters(), names);
    let descriptions = e.get_parameter_descriptions();
    let info = e.raster_info();
    let wind = e.wind_facts();
    let position = single(
        e.query_position("POINT(25 60)", Some((t, t)), Some(&names), None, None)
            .unwrap(),
    );
    let area = single(
        e.query_area(
            "POLYGON((24.5 59.5, 25.5 59.5, 25.5 60.5, 24.5 60.5, 24.5 59.5))",
            Some((t, t)),
            Some(&names),
            None,
            None,
        )
        .unwrap(),
    );
    let trajectory = single(
        e.query_trajectory(
            "LINESTRING(25 59.5, 25 60.5)",
            Some((t, t)),
            Some(&names),
            None,
            None,
        )
        .unwrap(),
    );
    for (name, unit, expected) in cases {
        assert_eq!(descriptions[name].unit, unit, "{name}: EDR metadata");
        assert_eq!(
            info.parameter_unit(Some(name)),
            Some(unit),
            "{name}: RasterInfo"
        );
        let facts = wind.parameters.iter().find(|p| p.name == name).unwrap();
        assert_eq!(facts.unit, unit, "{name}: wind facts");

        assert_eq!(position.parameters[name].unit, unit, "{name}: position");
        let value = position.ranges[name].values[0].unwrap();
        assert!(
            (value - expected).abs() < 1e-4,
            "{name}: {value}, expected {expected}"
        );
        let d = 0.01;
        let pixel = e
            .get_raster_tile(
                [25.0 - d, 60.0 - d, 25.0 + d, 60.0 + d],
                1,
                1,
                Some(t),
                &OutputCrs::Wgs84,
                Some(name),
                None,
                None,
            )
            .unwrap()
            .values
            .value_at(0)
            .unwrap();
        assert!(
            (pixel - value).abs() < 1e-6,
            "{name}: pixel {pixel}, position {value}"
        );

        // Away from the node too: a fraction in % lies above 1, the others
        // within their stored 0..1.
        for (coverage, what) in [(&area, "area"), (&trajectory, "trajectory")] {
            assert_eq!(coverage.parameters[name].unit, unit, "{name}: {what}");
            let values: Vec<f64> = coverage.ranges[name]
                .values
                .iter()
                .flatten()
                .copied()
                .collect();
            assert!(!values.is_empty(), "{name}: no {what} value");
            assert!(
                values
                    .iter()
                    .all(|&v| (v > 1.0) == (unit == "%") && (0.0..=100.0).contains(&v)),
                "{name} {what}: {values:?}"
            );
        }
    }
}

#[test]
fn temporal_extent_and_available_times() {
    let e = engine();
    let (first, last) = e.get_temporal_extent().unwrap();
    assert_eq!(first, Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap());
    assert_eq!(last, Utc.with_ymd_and_hms(2026, 1, 1, 18, 0, 0).unwrap());
    assert_eq!(e.get_available_times().unwrap().len(), 4);
}

#[test]
fn spatial_extent_is_half_cell_expanded() {
    let bbox = engine().get_spatial_extent().unwrap();
    assert!((bbox[0] - (-0.5)).abs() < 1e-6, "west {}", bbox[0]);
    assert!((bbox[1] - 48.5).abs() < 1e-6, "south {}", bbox[1]);
    assert!((bbox[2] - 15.5).abs() < 1e-6, "east {}", bbox[2]);
    assert!((bbox[3] - 60.5).abs() < 1e-6, "north {}", bbox[3]);
}

#[test]
fn supported_query_types_are_position_area_radius_trajectory() {
    assert_eq!(
        engine().supported_query_types(),
        vec![
            "position".to_string(),
            "area".to_string(),
            "radius".to_string(),
            "trajectory".to_string()
        ]
    );
}

/// A `Trajectory` node `(t, lon, lat)` and one parameter's value there.
type TrajectorySample = ((chrono::DateTime<Utc>, f64, f64), Option<f64>);

/// The `Trajectory` nodes and one parameter's values of a coverage.
fn trajectory_nodes(qr: &ds_core::model::QueryResult, param: &str) -> Vec<TrajectorySample> {
    let ds_core::model::DomainDescription::Trajectory { nodes, .. } = &qr.domain else {
        panic!("expected a Trajectory domain, got {:?}", qr.domain)
    };
    let range = &qr.ranges[param];
    assert_eq!(range.axis_names, ["composite"]);
    assert_eq!(range.shape, [nodes.len()]);
    nodes
        .iter()
        .copied()
        .zip(range.values.iter().copied())
        .collect()
}

/// #926: a 2-D path is sampled at about the 1° grid spacing, one coverage
/// per timestep, each sample equal to a position query at that node — the
/// same bilinear interpolation, exact on the fixture's linear field.
#[test]
fn trajectory_samples_along_the_path_like_position() {
    let e = engine();
    let CoverageResponse::Collection(coverages) = e
        .query_trajectory("LINESTRING(1 50, 5 54, 9 54)", None, None, None, None)
        .unwrap()
    else {
        panic!("four timesteps → a collection")
    };
    assert_eq!(coverages.len(), 4);
    let times = e.get_available_times().unwrap();
    for (step, coverage) in coverages.iter().enumerate() {
        let samples = trajectory_nodes(coverage, "t2m");
        // 4 cells up the first segment, 4 along the second, plus the start.
        assert_eq!(samples.len(), 9);
        assert_eq!((samples[0].0 .1, samples[0].0 .2), (1.0, 50.0));
        assert_eq!((samples[8].0 .1, samples[8].0 .2), (9.0, 54.0));
        for ((t, lon, lat), value) in samples {
            assert_eq!(t, times[step]);
            let expected = served("t2m", lon, lat, step);
            let v = value.unwrap();
            assert!((v - expected).abs() < 0.02, "{v} vs {expected}");
            let position = single(
                e.query_position(
                    &format!("POINT({lon} {lat})"),
                    Some((t, t)),
                    None,
                    None,
                    None,
                )
                .unwrap(),
            );
            for param in ["msl", "mtpr", "t2m", "t2m_packed"] {
                let own = trajectory_nodes(coverage, param)
                    .into_iter()
                    .find(|n| n.0 == (t, lon, lat))
                    .unwrap()
                    .1;
                let want = position.ranges[param].values[0];
                assert!(
                    own.zip(want).is_some_and(|(a, b)| (a - b).abs() < 1e-9),
                    "{param} at {lon},{lat}: {own:?} vs position {want:?}"
                );
            }
        }
    }
}

/// An M path snaps each sample to the nearest timestep of the store; its
/// times must lie within the time axis. A Z coordinate is ignored: the
/// store has no vertical axis (EDR `/req/edr/z-response` A).
#[test]
fn trajectory_time_and_level_rules() {
    let e = engine();
    let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let t18 = Utc.with_ymd_and_hms(2026, 1, 1, 18, 0, 0).unwrap();
    let coords = format!(
        "LINESTRING M(1 50 {}, 7 50 {})",
        t0.timestamp(),
        t18.timestamp()
    );
    let qr = single(e.query_trajectory(&coords, None, None, None, None).unwrap());
    let samples = trajectory_nodes(&qr, "t2m");
    assert_eq!(samples.len(), 7);
    let hours: Vec<i64> = samples.iter().map(|s| (s.0 .0 - t0).num_hours()).collect();
    // Samples every 3 h snap to the 6-hourly steps, ties to the earlier.
    assert_eq!(hours, [0, 0, 6, 6, 12, 12, 18]);
    for ((t, lon, lat), value) in samples {
        let step = (t - t0).num_hours() as usize / 6;
        let expected = served("t2m", lon, lat, step);
        assert!((value.unwrap() - expected).abs() < 0.02);
    }

    let late = format!(
        "LINESTRING M(1 50 {}, 7 50 {})",
        t0.timestamp(),
        t18.timestamp() + 3600
    );
    assert!(matches!(
        e.query_trajectory(&late, None, None, None, None),
        Err(ds_core::error::DataServerError::InvalidParameter(_))
    ));

    let t = Utc.with_ymd_and_hms(2026, 1, 1, 6, 0, 0).unwrap();
    let qr = single(
        e.query_trajectory(
            "LINESTRING Z(1 50 100, 3 50 5000)",
            Some((t, t)),
            None,
            None,
            None,
        )
        .unwrap(),
    );
    assert!(matches!(
        qr.domain,
        ds_core::model::DomainDescription::Trajectory {
            node_z: None,
            z: None,
            ..
        }
    ));

    // A path entirely outside the store is a 404, like an area query.
    assert!(matches!(
        e.query_trajectory("LINESTRING(100 10, 101 11)", None, None, None, None),
        Err(ds_core::error::DataServerError::LocationNotFound(_))
    ));
}

#[test]
fn area_query_grid_matches_linear_field_and_masks_the_polygon() {
    let e = engine();
    // A right triangle with its right angle at the south-west corner: the
    // bbox's north-east cells lie outside the shape.
    let resp = e
        .query_area(
            "POLYGON((3 52, 8 52, 3 57, 3 52))",
            Some((
                Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            )),
            Some(&["t2m".to_string()]),
            None,
            None,
        )
        .unwrap();
    let qr = single(resp);
    let ds_core::model::DomainDescription::Grid { x, y, t, .. } = &qr.domain else {
        panic!("expected a Grid domain");
    };
    assert_eq!(
        t.as_deref(),
        Some(&[Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()][..]),
        "single timestep, on a t axis"
    );
    // Native 1° cells over a 5°×5° bbox.
    assert_eq!(x.len(), 5);
    assert_eq!(y.len(), 5);
    assert!(x.windows(2).all(|p| p[0] < p[1]));
    assert!(y.windows(2).all(|p| p[0] > p[1]));
    let nd = &qr.ranges["t2m"];
    assert_eq!(nd.shape, vec![1, 5, 5]);
    assert_eq!(nd.axis_names, vec!["t", "y", "x"]);
    let mut inside = 0;
    for (r, &lat) in y.iter().enumerate() {
        for (c, &lon) in x.iter().enumerate() {
            let v = nd.values[r * 5 + c];
            // Inside the triangle ⇔ lon - 3 + lat - 52 ≤ 5 at the cell centre
            // (the boundary is inclusive, so centres on the hypotenuse count).
            let expect_inside = (lon - 3.0) + (lat - 52.0) <= 5.0;
            match v {
                Some(v) => {
                    assert!(
                        expect_inside,
                        "cell ({lon}, {lat}) outside the triangle has a value"
                    );
                    let exp = served("t2m", lon, lat, 0); // f32 store: 1e-4 tolerance
                    assert!(
                        (v - exp).abs() < 1e-4,
                        "({lon}, {lat}) = {v}, expected {exp}"
                    );
                    inside += 1;
                }
                None => assert!(
                    !expect_inside,
                    "cell ({lon}, {lat}) inside the triangle is null"
                ),
            }
        }
    }
    // Centres on the hypotenuse (offset sum == 5) are boundary points and the
    // boundary is inclusive: 10 strictly inside + 5 on the edge.
    assert_eq!(inside, 15, "10 interior + 5 hypotenuse cell centres");
}

#[test]
fn area_query_all_timesteps_has_t_axis() {
    let e = engine();
    let qr = single(e.query_area("4,53,6,55", None, None, None, None).unwrap());
    let ds_core::model::DomainDescription::Grid { x, y, t, .. } = &qr.domain else {
        panic!("expected a Grid domain");
    };
    let t = t.as_ref().expect("all timesteps → t axis");
    assert_eq!(t.len(), 4);
    for key in ["t2m", "t2m_packed"] {
        let nd = &qr.ranges[key];
        assert_eq!(nd.shape, vec![4, y.len(), x.len()]);
        assert_eq!(nd.axis_names, vec!["t", "y", "x"]);
        // The field rises 0.5 °C per timestep at every cell.
        let per_t = y.len() * x.len();
        for cell in 0..per_t {
            let a = nd.values[cell].unwrap();
            let b = nd.values[3 * per_t + cell].unwrap();
            assert!((b - a - 1.5).abs() < 0.03, "{key} cell {cell}: {a} → {b}");
        }
    }
}

/// #1412: an area or radius says which step it served, on a `t` axis even
/// for one: an instant, an interval around one of the 6-hourly steps, and
/// no datetime on a store of one step answer `[t]` and `[1, ny, nx]`.
#[test]
fn area_reports_a_single_step_on_a_t_axis() {
    let one_step = |response: CoverageResponse, step: chrono::DateTime<Utc>, what: &str| {
        let qr = single(response);
        let ds_core::model::DomainDescription::Grid { x, y, t, .. } = &qr.domain else {
            panic!("{what}: expected a Grid domain");
        };
        assert_eq!(t.as_deref(), Some(&[step][..]), "{what}");
        assert!(!qr.ranges.is_empty(), "{what}");
        for (name, nd) in &qr.ranges {
            assert_eq!(nd.shape, vec![1, y.len(), x.len()], "{what} {name}");
            assert_eq!(nd.axis_names, vec!["t", "y", "x"], "{what} {name}");
        }
    };
    let e = engine();
    let step = Utc.with_ymd_and_hms(2026, 1, 1, 6, 0, 0).unwrap();
    let three = chrono::Duration::hours(3);
    let t2m = ["t2m".to_string()];
    for (what, window) in [
        ("instant", (step, step)),
        (
            "interval",
            (step - three, step + three - chrono::Duration::minutes(1)),
        ),
    ] {
        one_step(
            e.query_area("4,53,6,55", Some(window), Some(&t2m), None, None)
                .unwrap(),
            step,
            what,
        );
        one_step(
            e.query_radius(
                "POINT(5.5 54.5)",
                250_000.0,
                Some(window),
                Some(&t2m),
                None,
                None,
            )
            .unwrap(),
            step,
            &format!("{what} radius"),
        );
    }

    let dir = tempfile::tempdir().unwrap();
    write_grid_store(dir.path(), &[52.0, 51.0], &[10.0, 11.0], &["t"]);
    let cfg = ZarrConfig {
        data_path: Some(dir.path().to_string_lossy().into_owned().into()),
        ..config(None)
    };
    let one = ZarrEngine::new("one-step", &cfg).unwrap();
    one_step(
        one.query_area("9.5,50.5,11.5,52.5", None, None, None, None)
            .unwrap(),
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        "no datetime",
    );
}

/// An instant between the 6-hourly steps has no data: a 404 on every
/// query, never a 400, so a datetime list skips it (EDR 1.2
/// `/req/core/datetime-response` A).
#[test]
fn an_instant_without_a_step_is_not_found() {
    let e = engine();
    let t = Utc.with_ymd_and_hms(2026, 1, 1, 3, 0, 0).unwrap();
    for (query, r) in [
        (
            "position",
            e.query_position("POINT(5.5 54.5)", Some((t, t)), None, None, None),
        ),
        (
            "area",
            e.query_area("5,50,7,52", Some((t, t)), None, None, None),
        ),
        (
            "trajectory",
            e.query_trajectory("LINESTRING(1 50, 7 50)", Some((t, t)), None, None, None),
        ),
    ] {
        assert!(
            matches!(r, Err(ds_core::error::DataServerError::LocationNotFound(_))),
            "{query}: {r:?}"
        );
    }
}

#[test]
fn area_query_outside_extent_is_not_found() {
    let err = engine()
        .query_area("100,10,101,11", None, None, None, None)
        .unwrap_err();
    assert!(
        matches!(err, ds_core::error::DataServerError::LocationNotFound(_)),
        "{err}"
    );
}

#[test]
fn window_dims_budget_the_native_read() {
    // Reach the catalog through the engine's public surface: an area over the
    // whole fixture reads at most the native 16 × 12 grid per step, and the
    // response is well under the budget — while an off-grid bbox is None.
    let e = engine();
    let qr = single(
        e.query_area(
            "-0.5,48.5,15.5,60.5",
            None,
            Some(&["t2m".to_string()]),
            None,
            None,
        )
        .unwrap(),
    );
    let nd = &qr.ranges["t2m"];
    assert_eq!(nd.shape[0], 4);
    assert!(nd.shape[1] <= 12 && nd.shape[2] <= 16, "{:?}", nd.shape);
}

#[test]
fn radius_query_delegates_to_area() {
    let e = engine();
    let qr = single(
        e.query_radius(
            "POINT(5.5 54.5)",
            250_000.0,
            None,
            Some(&["t2m".to_string()]),
            None,
            None,
        )
        .unwrap(),
    );
    let ds_core::model::DomainDescription::Grid { x, y, .. } = &qr.domain else {
        panic!("expected a Grid domain");
    };
    let nd = &qr.ranges["t2m"];
    // A 250 km disc spans ~4.5° of latitude → ≥ 4 native 1° cells per axis, so
    // the bounding square's corner cell centres (~1.1 r out) are masked.
    assert!(x.len() >= 4 && y.len() >= 4, "grid {}×{}", x.len(), y.len());
    assert!(nd.values[0].is_none(), "NW corner must be masked");
    let centre = ((y.len() / 2) * x.len()) + x.len() / 2;
    assert!(nd.values[centre].is_some(), "centre must have data");
}

/// A position response past the value budget is refused before anything
/// is read (#1500): no chunk is fetched, where the first point was read
/// whole before the API refused the response. One point within the budget
/// reads its chunks, so the counters do see reads.
#[test]
fn a_position_query_past_the_budget_reads_nothing() {
    let e = engine();
    let reads = |e: &ZarrEngine| {
        let objects = e.object_cache_metrics().expect("a plain store");
        let decoded = e.decoded_cache_metrics();
        (objects.hits + objects.misses, decoded.hits + decoded.misses)
    };
    let steps = e.get_available_times().unwrap().len();
    let per_point = e.get_parameters().len() * steps;
    let points =
        vec!["POINT(5.5 54.5)".to_string(); ds_core::feature::MAX_POSITION_VALUES / per_point + 1];
    let before = reads(&e);
    let mut emitted = 0;
    let result = e.query_positions(&points, None, None, None, None, &mut |_| {
        emitted += 1;
        Ok(())
    });
    match result {
        Err(DataServerError::QueryTooLarge(message)) => {
            assert_eq!(message, "Position response exceeds 1000000 values")
        }
        other => panic!("expected QueryTooLarge, got {other:?}"),
    }
    assert_eq!(emitted, 0);
    assert_eq!(reads(&e), before, "nothing read");
    let one: Vec<String> = e.get_parameters()[..1].to_vec();
    assert!(e
        .query_positions(&points[..1], None, Some(&one), None, None, &mut |_| Ok(()))
        .is_ok());
    assert_ne!(reads(&e), before, "a query within the budget reads");
}

#[test]
fn position_query_bilinear_matches_linear_field() {
    let e = engine();
    let qr = single(
        e.query_position("POINT(5.5 54.5)", None, None, None, None)
            .unwrap(),
    );
    assert_eq!(qr.parameters.len(), 4);

    // Expected field at (lon=5.5, lat=54.5): 0.1*54.5 + 0.01*5.5 = 5.505 °C
    // (278.655 K), rising 0.5 per timestep.
    let expected = [5.505, 6.005, 6.505, 7.005];
    for (key, tol) in [("t2m", 0.02_f64), ("t2m_packed", 0.02)] {
        let nd = qr.ranges.get(key).unwrap();
        assert_eq!(nd.shape, vec![4]);
        assert_eq!(nd.axis_names, vec!["t".to_string()]);
        for (i, exp) in expected.iter().enumerate() {
            let v = nd.values[i].unwrap_or_else(|| panic!("{key}[{i}] is nodata"));
            assert!((v - exp).abs() < tol, "{key}[{i}] = {v}, expected {exp}");
        }
    }
}

#[test]
fn fill_value_maps_to_nodata() {
    // The NW 2x2 block of the t=0 plane of t2m_packed is `_FillValue`. A query
    // centred in it returns None at t=0 and real values for the later steps
    // (which are not filled).
    let e = engine();
    let qr = single(
        e.query_position(
            "POINT(0.5 59.5)",
            None,
            Some(&["t2m_packed".to_string()]),
            None,
            None,
        )
        .unwrap(),
    );
    let nd = qr.ranges.get("t2m_packed").unwrap();
    assert!(nd.values[0].is_none(), "t=0 should be nodata (fill block)");
    assert!(nd.values[1].is_some(), "t=1 should have data");
    assert!(nd.values[3].is_some(), "t=3 should have data");
}

#[test]
fn parameter_filter_restricts_variables() {
    let e = ZarrEngine::new("zarr-test", &config(Some(vec!["t2m".to_string()]))).unwrap();
    assert_eq!(e.get_parameters(), vec!["t2m".to_string()]);
    let qr = single(
        e.query_position("POINT(5.5 54.5)", None, None, None, None)
            .unwrap(),
    );
    assert_eq!(qr.parameters.len(), 1);
    assert!(qr.parameters.contains_key("t2m"));
}

#[test]
fn datetime_filter_selects_single_step() {
    let e = engine();
    let t = Utc.with_ymd_and_hms(2026, 1, 1, 6, 0, 0).unwrap();
    let qr = single(
        e.query_position(
            "POINT(5.5 54.5)",
            Some((t, t)),
            Some(&["t2m".to_string()]),
            None,
            None,
        )
        .unwrap(),
    );
    let nd = qr.ranges.get("t2m").unwrap();
    assert_eq!(nd.shape, vec![1]);
    let v = nd.values[0].unwrap();
    assert!((v - 6.005).abs() < 0.02, "value {v}");
}

#[test]
fn raster_info_describes_the_grid() {
    let info = engine().raster_info();
    assert_eq!(info.native_crs, "CRS:84");
    assert_eq!(info.times.len(), 4);
    assert!(info.spatial_extent.is_some());
    assert_eq!(info.grid_size, Some([16, 12])); // [nx lon, ny lat]
    let names: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["msl", "mtpr", "t2m", "t2m_packed"]);
    for (name, unit) in [
        ("msl", "hPa"),
        ("mtpr", "mm/h"),
        ("t2m", "°C"),
        ("t2m_packed", "°C"),
    ] {
        assert_eq!(info.parameter_unit(Some(name)), Some(unit), "{name}");
    }
    // The collection's own layer draws the first variable.
    assert_eq!(
        (info.parameter.as_str(), info.unit.as_str()),
        ("msl", "hPa")
    );
}

#[test]
fn raster_tile_wgs84_matches_linear_field() {
    let e = engine();
    // Full extent, 16x12 — pixel (col=8,row=6) centres on (lon=8.0, lat=54.0).
    let t0 = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let tile = e
        .get_raster_tile(
            [-0.5, 48.5, 15.5, 60.5],
            16,
            12,
            Some(t0),
            &OutputCrs::Wgs84,
            Some("t2m"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(tile.values.len(), 16 * 12);
    assert!(tile.values.iter_values().flatten().all(|v| v.is_finite()));
    let v = tile
        .values
        .value_at(6 * 16 + 8)
        .expect("pixel (8,6) has data");
    // 0.1*54 + 0.01*8 = 5.48 °C (278.63 K) at t=0.
    assert!((v - 5.48).abs() < 0.05, "pixel value {v}");
}

#[test]
fn raster_tile_projected_via_build_2d_no_nan_leak() {
    // Exercises the OutputCrs::Projected coarse-grid path. TM math is globally
    // valid, so projecting the fixture's region into EPSG:3067 metres and back
    // must place data and never leak NaN.
    let e = engine();
    let crs = ds_core::geo::projected_output_crs("EPSG:3067").unwrap();
    let proj = ds_core::geo::projected_envelope(&crs, [1.0, 50.0, 14.0, 59.0]);
    let read = ds_core::geo::wgs84_envelope(&crs, proj).expect("in-domain envelope");
    let tile = e
        .get_raster_tile(
            read,
            16,
            16,
            None,
            &OutputCrs::Projected { crs, bbox: proj },
            Some("t2m"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(tile.values.len(), 16 * 16);
    assert!(
        tile.values.iter_values().flatten().all(|v| v.is_finite()),
        "no NaN may leak through the projected path"
    );
    assert!(
        tile.values.iter_values().filter(|v| v.is_some()).count() > 0,
        "projected tile should have data"
    );
}

#[test]
fn raster_tile_off_grid_is_transparent() {
    let tile = engine()
        .get_raster_tile(
            [100.0, 0.0, 110.0, 5.0],
            8,
            8,
            None,
            &OutputCrs::Wgs84,
            Some("t2m"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(tile.values.len(), 64);
    assert!(
        tile.values.iter_values().all(|v| v.is_none()),
        "off-grid → transparent"
    );
}

#[test]
fn raster_tile_between_cell_centres_still_renders() {
    // A tile whose bbox falls entirely *between* grid cell centres (no centre
    // inside it) must still interpolate from the bracketing cells, not render
    // transparent. lon centres 0,1,2…; lat centres …55,54…; bbox in the gaps.
    let tile = engine()
        .get_raster_tile(
            [4.3, 54.2, 4.7, 54.8],
            4,
            4,
            None,
            &OutputCrs::Wgs84,
            Some("t2m"),
            None,
            None,
        )
        .unwrap();
    assert!(
        tile.values.iter_values().any(|v| v.is_some()),
        "between-centres tile must interpolate, not be transparent"
    );
}

#[test]
fn off_grid_position_is_not_found() {
    let e = engine();
    let only_t2m = ["t2m".to_string()];
    let positions = |points: &[&str]| {
        let points: Vec<String> = points.iter().map(|p| p.to_string()).collect();
        let mut values = Vec::new();
        e.query_positions(&points, None, Some(&only_t2m), None, None, &mut |r| {
            values.push(single(r).ranges["t2m"].values.clone());
            Ok(())
        })
        .map(|()| values)
    };
    // Both axes out of range, only longitude out (lat in 48.5..60.5), and only
    // latitude out — each is the 404 of a point off the grid (#809).
    let off = ["POINT(100.0 0.0)", "POINT(100.0 54.5)", "POINT(5.5 0.0)"];
    for coords in off {
        assert!(
            matches!(
                e.query_position(coords, None, Some(&only_t2m), None, None),
                Err(ds_core::error::DataServerError::LocationNotFound(_))
            ),
            "{coords}"
        );
    }
    assert!(positions(&off).is_err(), "every point off the grid");
    // One on the grid: the others are null.
    let mixed = positions(&[off[0], "POINT(5.5 54.5)", off[2]]).unwrap();
    assert_eq!(mixed.len(), 3);
    assert!(mixed[0].iter().chain(&mixed[2]).all(Option::is_none));
    assert!(mixed[1].iter().all(Option::is_some));
    // The outer half of the edge cell is on the grid and has no value
    // between cell centres (lon starts at 0, its edge at -0.5).
    let rim = positions(&["POINT(-0.4 54.5)"]).unwrap();
    assert!(rim[0].iter().all(Option::is_none));
}
