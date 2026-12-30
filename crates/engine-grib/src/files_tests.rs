//! `[grib.files]` sources: files found by name, their level from their own
//! header.

use std::path::Path;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Timelike, Utc};
use ds_core::config::GribConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::map_engine::MapEngine;
use ds_core::model::CoverageResponse;

use crate::test_support::{mesh_message, parameter_message, TestSource};
use crate::GribEngine;

/// A run three to four hours old, at a whole hour.
fn run(now: DateTime<Utc>) -> DateTime<Utc> {
    let hour = now - chrono::Duration::hours(3);
    let hour = hour.date_naive().and_hms_opt(hour.hour(), 0, 0).unwrap();
    hour.and_utc()
}

fn write(root: &Path, key: &str, bytes: &[u8]) {
    let path = root.join(key);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(hour_ago).unwrap();
}

fn config(root: &Path, run_hours: &[u32], files: serde_json::Value) -> GribConfig {
    serde_json::from_value(serde_json::json!({
        "data_path": root.to_str().unwrap(),
        "run_hours": run_hours,
        "max_runs": 1,
        "grid_cache_mb": 16,
        "files": files,
    }))
    .unwrap()
}

fn position(engine: &GribEngine, parameter: &str, z: Option<&[f64]>) -> Vec<Option<f64>> {
    let parameters = [parameter.to_string()];
    let result = engine
        .query_position("POINT(0.0 1.0)", None, Some(&parameters), z, None)
        .unwrap();
    let CoverageResponse::Single(result) = result else {
        panic!("one position is one coverage");
    };
    result.ranges[parameter].values.clone()
}

/// The MSC layout, a directory per run and step and the parameter in the
/// filename: a run's fields are served under the configured names, on their
/// own time axes, and levels of one name are one vertical axis.
#[test]
fn parameters_and_levels_are_served_from_a_file_each() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let run = run(now);
    let key = |token: &str, lead: u32| {
        format!(
            "{}/{:02}/{lead:03}/{}Z_{token}_PT{lead:03}H.grib2",
            run.format("%Y%m%d"),
            run.hour(),
            run.format("%Y%m%dT%H")
        )
    };
    let field = |category, number, base: f32, surface, level| {
        parameter_message(category, number, 0x30, base, [0, 1, 2, 3], surface, level)
    };
    for lead in [0, 1, 3] {
        let base = 280.0 + lead as f32;
        write(
            dir,
            &key("AirTemp_AGL-2m", lead),
            &field(0, 0, base, 103, 2),
        );
        for level in [500, 850] {
            let bytes = field(0, 0, base - level as f32 / 100.0, 100, level * 100);
            write(dir, &key(&format!("AirTemp_IsbL-{level:04}"), lead), &bytes);
        }
    }
    for lead in [1, 3] {
        write(dir, &key("Precip_Sfc", lead), &field(1, 8, 5.0, 1, 0));
    }
    let mut config = config(
        dir,
        &[run.hour()],
        serde_json::json!({
            "prefix_pattern": "%Y%m%d/{run}/{lead:3}/",
            "filename_template": "%Y%m%dT{run}Z_{parameter}_PT{lead:3}H.grib2",
            "leads": "0/1/1,3",
            "parameters": [
                { "file": "AirTemp_AGL-2m", "name": "2t" },
                { "file": "AirTemp_IsbL-{level:4}", "name": "t", "levels": [850, 500] },
                { "file": "Precip_Sfc", "name": "tp", "leads": "1,3" },
            ],
        }),
    );
    let engine = GribEngine::new("files", &config).unwrap();
    let hours = |engine: &GribEngine, parameter: &str| -> Vec<i64> {
        let times = engine.get_parameter_available_times(parameter);
        let times = times.or_else(|| engine.get_available_times()).unwrap();
        times.iter().map(|&time| (time - run).num_hours()).collect()
    };
    assert_eq!(hours(&engine, "2t"), [0, 1, 3]);
    assert_eq!(hours(&engine, "tp"), [1, 3]);
    assert_eq!(engine.get_instances().len(), 1);
    assert_eq!(engine.get_instances()[0].reference_time, run);
    // The first packed value, at 0E 1N: 280 K and its steps, in °C.
    let close = |values: Vec<Option<f64>>, expected: &[f64]| {
        assert_eq!(values.len(), expected.len(), "{values:?}");
        for (value, expected) in values.iter().zip(expected) {
            assert!((value.unwrap() - expected).abs() < 1e-3, "{values:?}");
        }
    };
    close(position(&engine, "2t", None), &[6.85, 7.85, 9.85]);
    let info = engine.raster_info();
    let unit = |name: &str| {
        let found = info.parameters.iter().find(|p| p.name == name).unwrap();
        found.unit.clone()
    };
    assert_eq!((unit("2t"), unit("tp")), ("°C".into(), "mm".into()));

    // As families, the levels are the pressure collection's axis.
    config.level_types = serde_json::from_value(serde_json::json!(["single", "pressure"])).unwrap();
    let engine = GribEngine::new("files", &config).unwrap();
    let views = engine.level_collections();
    let pressure = views
        .iter()
        .find(|v| v.collection_id().ends_with("pressure"));
    let pressure = pressure.unwrap();
    let vertical = pressure.get_vertical_extent().unwrap();
    assert_eq!(vertical.levels, [850.0, 500.0]);
    close(position(pressure, "t", Some(&[500.0])), &[1.85, 2.85, 4.85]);
}

/// The DWD layout, a directory per parameter and run: a run is served once
/// it is whole, and a file of several messages, or a second parameter of
/// the same name and level, is left out rather than drawn as another field.
#[test]
fn a_run_joins_whole_and_ambiguous_files_are_left_out() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let run = run(now);
    let next = run + chrono::Duration::hours(1);
    let key = |token: &str, run: DateTime<Utc>, lead: u32| {
        format!(
            "p/{token}/r/{}/s/PT{lead:03}H00M.grib2",
            run.format("%Y-%m-%dT%H:00")
        )
    };
    let field = |base| parameter_message(0, 0, 0x30, base, [0; 4], 103, 2);
    let two = [field(280.0), field(281.0)].concat();
    for lead in 0..2 {
        write(dir, &key("T_2M", run, lead), &field(280.0));
        write(dir, &key("COPY", run, lead), &field(290.0));
        write(dir, &key("TWO", run, lead), &two);
    }
    write(dir, &key("T_2M", next, 0), &field(285.0));
    let config = config(
        dir,
        &[run.hour(), next.hour()],
        serde_json::json!({
            "prefix_pattern": "p/{parameter}/r/%Y-%m-%dT{run}:00/s/",
            "filename_template": "PT{lead:3}H00M.grib2",
            "leads": "0/1/1",
            "run_grace": "PT2H",
            "parameters": [
                { "file": "T_2M", "name": "2t" },
                { "file": "COPY", "name": "2t" },
                { "file": "TWO" },
            ],
        }),
    );
    let engine = GribEngine::new("files", &config).unwrap();
    assert_eq!(engine.get_parameters(), ["2t"]);
    assert_eq!(engine.latest_reference_time(), Some(run));
    let version = engine.content_version();
    engine.scan_at(now).unwrap();
    assert_eq!(engine.content_version(), version);

    for token in ["T_2M", "COPY", "TWO"] {
        for lead in 0..2 {
            write(dir, &key(token, next, lead), &field(285.0));
        }
    }
    engine.scan_at(now).unwrap();
    assert_eq!(engine.latest_reference_time(), Some(next));
    assert_eq!(engine.get_instances().len(), 1, "max_runs = 1");
    let values = position(&engine, "2t", None);
    assert!((values[0].unwrap() - 11.85).abs() < 1e-3, "{values:?}");
}

/// A run some of whose configured files the producer never publishes. One
/// uploaded longer ago than `run_grace` is served by the first scan; a newer
/// one waits, and the log says for what.
#[test]
fn a_run_that_lacks_files_is_served_or_says_what_it_waits_for() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let run = run(Utc::now());
    let field = parameter_message(0, 0, 0x30, 280.0, [0; 4], 103, 2);
    for lead in [0, 1] {
        // Uploaded an hour ago.
        let key = format!("{}/T_{lead:03}.grib2", run.format("%Y%m%d%H"));
        write(dir, &key, &field);
    }
    let build = |template: &str, grace: &str| {
        let files = serde_json::json!({
            "prefix_pattern": "%Y%m%d{run}/",
            "filename_template": template,
            "leads": "0/5/1",
            "run_grace": grace,
            "parameters": [{ "file": "T", "name": "2t" }],
        });
        let config = config(dir, &[run.hour()], files);
        let build = || GribEngine::new("files", &config).unwrap();
        let (engine, log) = crate::test_support::log::capture(tracing::Level::WARN, build);
        let lines = log.iter().map(|line| line["message"].as_str().unwrap());
        (engine, lines.map(str::to_owned).collect::<Vec<_>>())
    };

    let (engine, _) = build("{parameter}_{lead:3}.grib2", "PT30M");
    assert_eq!(engine.latest_reference_time(), Some(run));
    assert_eq!(engine.get_available_times().unwrap().len(), 2);

    let (engine, log) = build("{parameter}_{lead:3}.grib2", "PT2H");
    assert!(engine.get_available_times().unwrap_or_default().is_empty());
    let why = "has 2 of 6 files, 4 not on the server (first T lead 2)";
    assert!(log.iter().any(|line| line.contains(why)), "{log:?}");

    let (_, log) = build("{parameter}-{lead:3}.grib2", "PT30M");
    let why = "none of the runs in run_window has its first file";
    assert!(log.iter().any(|line| line.contains(why)), "{log:?}");
}

/// What the table cannot mean is a config error naming it.
#[test]
fn a_table_that_names_no_file_is_refused() {
    let table = |files: serde_json::Value| -> ds_core::config::GribFilesConfig {
        serde_json::from_value(files).unwrap()
    };
    let refused = |parameter: serde_json::Value, reason: &str| {
        let files = table(serde_json::json!({
            "filename_template": "{parameter}_{lead}.grib2", "parameters": [parameter],
        }));
        let why = files.expanded().unwrap_err();
        assert!(why.contains(reason), "{why}");
    };
    refused(serde_json::json!({ "file": "T" }), "no 'leads'");
    refused(
        serde_json::json!({ "file": "T", "leads": "0/5/2" }),
        "last step",
    );
    refused(
        serde_json::json!({ "file": "T{level}", "name": "t", "leads": "0" }),
        "'levels'",
    );
    let levels = serde_json::json!({ "file": "T", "leads": "0", "levels": [500] });
    refused(levels, "{level}");
    let files = table(serde_json::json!({ "filename_template": "x", "parameters": [] }));
    assert!(files.expanded().unwrap_err().contains("lists no"));
}

/// Cell centres of a small triangular mesh over 10..13E, 50..52N, scattered
/// off any lattice line, in no order: 0.1 degrees apart.
fn mesh_cells() -> Vec<(f32, f32)> {
    let mut cells: Vec<(f32, f32)> = (0..31 * 21)
        .map(|k| {
            let (row, column) = (k / 31, k % 31);
            let shift = if row % 2 == 0 { 0.0 } else { 0.05 };
            let lon = 10.0 + 0.1 * column as f32 + shift;
            (lon, 50.0 + 0.1 * row as f32)
        })
        .collect();
    // A step coprime to the length visits each cell once.
    let n = cells.len();
    cells = (0..n).map(|k| cells[k * 100 % n]).collect();
    cells
}

/// Fields on an unstructured grid are served from the cell centres the
/// producer publishes: maps and point queries read one interpolated field,
/// the wind has its direction, and a field of another grid is not drawn.
#[test]
fn an_unstructured_grid_is_served_where_its_cells_are() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let run = run(now);
    let cells = mesh_cells();
    let of = |value: fn(f32, f32) -> f32| -> Vec<f32> {
        cells.iter().map(|&(lon, lat)| value(lon, lat)).collect()
    };
    let key = |token: &str| format!("{}/{token}_000.grib2", run.format("%Y%m%d%H"));
    let hag2 = (103, 2);
    // Linear in both, so its interpolation is itself but for the packing.
    let temperature = of(|lon, lat| 280.0 + 2.0 * (lon - 10.0) - 3.0 * (lat - 50.0));
    let put = |token: &str, bytes: Vec<u8>| write(dir, &key(token), &bytes);
    put(
        "CLON",
        mesh_message(7, (191, 2), (1, 0), -13, &of(|lon, _| lon)),
    );
    put(
        "CLAT",
        mesh_message(7, (191, 1), (1, 0), -13, &of(|_, lat| lat)),
    );
    put("T_2M", mesh_message(7, (0, 0), hag2, -10, &temperature));
    put(
        "U_10M",
        mesh_message(7, (2, 2), (103, 10), -10, &of(|_, _| 3.0)),
    );
    put(
        "V_10M",
        mesh_message(7, (2, 3), (103, 10), -10, &of(|_, _| 4.0)),
    );
    put("OTHER", mesh_message(8, (0, 0), hag2, -10, &temperature));
    let config = config(
        dir,
        &[run.hour()],
        serde_json::json!({
            "prefix_pattern": "%Y%m%d{run}/",
            "filename_template": "{parameter}_{lead:3}.grib2",
            "leads": "0",
            "parameters": [
                { "file": "T_2M", "name": "2t" },
                { "file": "U_10M", "name": "10u" },
                { "file": "V_10M", "name": "10v" },
                { "file": "OTHER" },
            ],
            "mesh": { "longitude": "CLON", "latitude": "CLAT", "step": 0.05 },
        }),
    );
    let engine = GribEngine::new("mesh", &config).unwrap();
    assert_eq!(engine.get_parameters(), ["2t", "10u", "10v"]);
    let extent = engine.get_spatial_extent().unwrap();
    for (side, expected) in extent.iter().zip([10.0, 50.0, 13.05, 52.0]) {
        assert!((side - expected).abs() < 1e-3, "{extent:?}");
    }
    // 61 or 62 columns and 41 rows of 20 bytes.
    assert!((61 * 41 * 20..=62 * 41 * 20).contains(&engine.mesh_bytes()));

    let expected = |lon: f64, lat: f64| 6.85 + 2.0 * (lon - 10.0) - 3.0 * (lat - 50.0);
    let bbox = [10.5, 50.5, 12.5, 51.5];
    let crs = ds_core::map_engine::OutputCrs::Wgs84;
    let tile = engine
        .get_raster_tile(bbox, 40, 20, None, &crs, Some("2t"), None, None)
        .unwrap();
    for (lon, lat, pixel) in [(10.525, 51.475, 0), (11.525, 50.975, 10 * 40 + 20)] {
        let parameters = ["2t".to_string()];
        let coords = format!("POINT({lon} {lat})");
        let answer = engine.query_position(&coords, None, Some(&parameters), None, None);
        let CoverageResponse::Single(answer) = answer.unwrap() else {
            panic!("one position is one coverage");
        };
        let value = answer.ranges["2t"].values[0].unwrap();
        assert!((value - expected(lon, lat)).abs() < 5e-3, "{value}");
        let drawn = tile.values.value_at(pixel).unwrap();
        assert!(
            (drawn - value).abs() < 1e-4,
            "drawn {drawn}, queried {value}"
        );
    }

    use ds_core::wind::{GridAxes, VectorFrame, WindSource};
    let facts = engine.wind_facts();
    assert!(matches!(facts.grid, GridAxes::NorthAligned));
    let u = facts.parameters.iter().find(|p| p.name == "10u").unwrap();
    assert_eq!(u.frame, VectorFrame::Earth);
}

/// A run is not served before its grid's cell centres can be read, and one
/// on a grid already loaded reads no centres again.
#[test]
fn a_run_waits_for_its_unstructured_grid() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let run = run(now);
    let next = run + chrono::Duration::hours(1);
    let cells = mesh_cells();
    let lon: Vec<f32> = cells.iter().map(|cell| cell.0).collect();
    let lat: Vec<f32> = cells.iter().map(|cell| cell.1).collect();
    let key = |token: &str, run: DateTime<Utc>| format!("{}/00/{token}", run.format("%Y%m%d%H"));
    let field = mesh_message(7, (0, 0), (103, 2), -10, &vec![280.0; cells.len()]);
    let lons = mesh_message(7, (191, 2), (1, 0), -13, &lon);
    write(dir, &key("T_2M", run), &field);
    write(dir, &key("CLON", run), &lons);
    // Latitudes of another grid.
    let other = mesh_message(9, (191, 1), (1, 0), -13, &lat);
    write(dir, &key("CLAT", run), &other);
    let config = config(
        dir,
        &[run.hour(), next.hour()],
        serde_json::json!({
            "prefix_pattern": "%Y%m%d{run}/{lead}/",
            "filename_template": "{parameter}",
            "parameters": [{ "file": "T_2M", "name": "2t", "leads": "0" }],
            "mesh": { "longitude": "CLON", "latitude": "CLAT", "step": 0.05 },
        }),
    );
    let engine = GribEngine::new("mesh", &config).unwrap();
    assert_eq!(engine.latest_reference_time(), None);
    assert_eq!(engine.mesh_bytes(), 0);

    write(
        dir,
        &key("CLAT", run),
        &mesh_message(7, (191, 1), (1, 0), -13, &lat),
    );
    engine.scan_at(now).unwrap();
    assert_eq!(engine.latest_reference_time(), Some(run));

    // The next run's latitudes cannot be read, nor need they be.
    write(dir, &key("T_2M", next), &field);
    write(dir, &key("CLON", next), &lons);
    write(dir, &key("CLAT", next), b"not GRIB");
    // Its sentinel, then its files.
    engine.scan_at(now).unwrap();
    engine.scan_at(now).unwrap();
    assert_eq!(engine.latest_reference_time(), Some(next));
}
