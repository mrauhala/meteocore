//! `[grib.wis2]` sources: files announced rather than found. Notifications
//! go through the engine as its poll loop hands them over, without a broker.

use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, Timelike, Utc};
use ds_core::config::GribConfig;
use ds_core::discovery::LearnedRecords;
use ds_core::edr_engine::EdrEngine;
use ds_core::health::LiveStatus;
use ds_core::map_engine::MapEngine;
use ds_core::model::CoverageResponse;
use ds_wis2::{parse_notification, Notification, Status};

use crate::files::FileSource;
use crate::test_support::{parameter_message, TestSource};
use crate::wis2::Session;
use crate::{GribEngine, ScanMode};

const RECORDED: &str = include_str!("../../ds-wis2/tests/fixtures/wnm-msc-model-file-cache.json");

/// The recorded notification of an MSC file, its link and length replaced.
fn notification(href: &str, length: Option<usize>) -> Notification {
    let mut fixture: serde_json::Value = serde_json::from_str(RECORDED).unwrap();
    let link = &mut fixture["message"]["links"][0];
    link["href"] = href.into();
    link["length"] = length.into();
    let message = serde_json::to_vec(&fixture["message"]).unwrap();
    parse_notification(fixture["topic"].as_str().unwrap(), &message).unwrap()
}

fn config(root: &Path, run_hours: &[u32], parameters: serde_json::Value) -> GribConfig {
    serde_json::from_value(serde_json::json!({
        "data_path": root.to_str().unwrap(),
        "run_hours": run_hours,
        "max_runs": 1,
        "grid_cache_mb": 16,
        "files": {
            "prefix_pattern": "%Y%m%d/WXO-DD/model_caps/3km/{run}/{lead:3}/",
            "filename_template": "%Y%m%dT{run}Z_MSC_CAPS_{parameter}_RLatLon0.03_PT{lead:3}H.grib2",
            "leads": "0/3/3,17",
            "parameters": parameters,
        },
        "wis2": {
            "broker": "mqtt://127.0.0.1:1",
            "topics": ["cache/a/wis2/ca-eccc-msc/#"],
            "download_allowlist": ["https://dd1.weather.gc.ca/", "https://dd2.weather.gc.ca/"],
        },
    }))
    .unwrap()
}

fn files(engine: &GribEngine) -> &FileSource {
    match &engine.source.scan_mode {
        ScanMode::Files(files) => files,
        _ => panic!("a [grib.files] source"),
    }
}

fn apply(engine: &GribEngine, n: &Notification, now: DateTime<Utc>) -> bool {
    files(engine).wis2().unwrap().apply(files(engine), n, now)
}

fn file(run: DateTime<Utc>, token: &str, lead: u32) -> String {
    format!(
        "{}/WXO-DD/model_caps/3km/{:02}/{lead:03}/{}Z_MSC_CAPS_{token}_RLatLon0.03_PT{lead:03}H.grib2",
        run.format("%Y%m%d"),
        run.hour(),
        run.format("%Y%m%dT%H"),
    )
}

/// The values at a point over the steps of the latest run.
fn series(engine: &GribEngine, parameter: &str) -> Vec<Option<f64>> {
    let parameters = [parameter.to_string()];
    let result = engine.query_position("POINT(0.0 1.0)", None, Some(&parameters), None, None);
    let CoverageResponse::Single(result) = result.unwrap() else {
        panic!("one position is one coverage");
    };
    result.ranges[parameter].values.clone()
}

/// A notification as the Global Broker sent it names one of the configured
/// files; the same file below another host, or another file, none.
#[test]
fn a_recorded_notification_names_a_configured_file() {
    let source = TestSource::new();
    let tokens =
        serde_json::json!([{ "file": "WindSpeed_IsbL-{level:4}", "name": "ws", "levels": [350] }]);
    let engine = GribEngine::new("caps", &config(source.dir.as_path(), &[0, 12], tokens)).unwrap();
    let fixture: serde_json::Value = serde_json::from_str(RECORDED).unwrap();
    let link = &fixture["message"]["links"][0];
    let href = link["href"].as_str().unwrap();
    let recorded = notification(href, link["length"].as_u64().map(|length| length as usize));
    let now = recorded.pubtime;

    for other in [
        href.replace("dd1.weather.gc.ca", "example.com"),
        href.replace("https://", "http://"),
        href.replace("WindSpeed", "WindDir"),
        href.replace("/20261230/", "/20261230/../20261230/%2e%2e/"),
        "https://169.254.169.254/latest/meta-data".to_owned(),
    ] {
        assert!(
            !apply(&engine, &notification(&other, Some(1000)), now),
            "{other}"
        );
    }
    assert!(apply(&engine, &recorded, now));
    assert!(!apply(&engine, &recorded, now), "a copy tells nothing new");
    // A size no message has is left for the scan to ask for.
    let huge = notification(&href.replace("017", "003"), Some(usize::MAX / 4));
    assert!(!apply(&engine, &huge, now));
}

/// A run is served step by step as its files are announced, the run before
/// it staying until it is whole. A file nobody announced is found by the
/// next scan, and the records the notifications name are learned for each
/// level collection.
#[tokio::test(flavor = "multi_thread")]
async fn a_runs_steps_are_served_as_they_are_announced() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let hour = |ago| {
        let time = now - chrono::Duration::hours(ago);
        let time = time.date_naive().and_hms_opt(time.hour(), 0, 0).unwrap();
        time.and_utc()
    };
    let (old, new) = (hour(5), hour(4));
    let write = |run, token: &str, lead: u32| {
        let base = 280.0 + lead as f32;
        let number = if token == "DewPoint" { 6 } else { 0 };
        let bytes = parameter_message(0, number, 0x30, base, [0, 1, 2, 3], 103, 2);
        let path = dir.join(file(run, token, lead));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let written = std::fs::File::options().write(true).open(&path).unwrap();
        written.set_modified(hour_ago).unwrap();
        bytes.len()
    };
    for token in ["AirTemp", "DewPoint"] {
        for lead in [0, 3, 17] {
            write(old, token, lead);
        }
    }
    let tokens = serde_json::json!([
        { "file": "AirTemp", "name": "2t" },
        { "file": "DewPoint", "name": "2d" },
    ]);
    let mut config = config(dir, &[old.hour(), new.hour()], tokens);
    let engine = GribEngine::new("caps", &config).unwrap();
    assert_eq!(engine.latest_reference_time(), Some(old));

    // The subscription is up before the next run's first file.
    let status = Status::new();
    status.set_connected();
    status.set_subscribed();
    let mut session = Session::default();
    assert!(
        session.update(files(&engine), &status.snapshot()),
        "a scan is due"
    );
    assert!(!session.update(files(&engine), &status.snapshot()));
    engine.scan_at(now).unwrap();

    let announce = |engine: &GribEngine, token: &str, lead: u32| {
        let length = write(new, token, lead);
        let href = format!("https://dd2.weather.gc.ca/{}", file(new, token, lead));
        assert!(apply(engine, &notification(&href, Some(length)), now));
        engine.publish_announced(files(engine), now);
    };
    announce(&engine, "AirTemp", 0);
    assert_eq!(engine.latest_reference_time(), Some(old), "half a step");
    announce(&engine, "DewPoint", 0);
    assert_eq!(engine.latest_reference_time(), Some(new));
    assert_eq!(series(&engine, "2t").len(), 1);
    assert_eq!(engine.get_instances().len(), 2, "the run before stays");

    // Lead 3's dew point is there, but its notification was lost.
    announce(&engine, "AirTemp", 3);
    write(new, "DewPoint", 3);
    announce(&engine, "AirTemp", 17);
    announce(&engine, "DewPoint", 17);
    assert_eq!(series(&engine, "2t").len(), 2);
    engine.scan_at(now).unwrap();
    let values = series(&engine, "2t");
    let expected = [6.85, 9.85, 23.85];
    assert_eq!(values.len(), expected.len());
    for (value, expected) in values.iter().zip(expected) {
        assert!((value.unwrap() - expected).abs() < 1e-3, "{values:?}");
    }
    assert_eq!(engine.get_instances().len(), 1, "it is whole");

    config.level_types = serde_json::from_value(serde_json::json!(["single", "pressure"])).unwrap();
    let engine = GribEngine::new("caps", &config).unwrap();
    let records = Arc::new(LearnedRecords::default());
    engine.learn_records_into(records.clone());
    let href = format!("https://dd1.weather.gc.ca/{}", file(new, "AirTemp", 0));
    let n = notification(&href, Some(1));
    apply(&engine, &n, now);
    let named = n.metadata_id.unwrap();
    for id in ["caps-single", "caps-pressure"] {
        let learned = records.get(id).unwrap();
        assert_eq!(learned.len(), 1);
        assert_eq!(learned[0].as_str(), named);
    }
    assert!(records.get("caps").is_none());
}

/// With a server that lists its directories, a file announced is served
/// without a page being asked for, and the pages, which round its size, then
/// find nothing changed.
#[tokio::test(flavor = "multi_thread")]
async fn an_announced_file_does_not_wait_for_a_listing() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let hour = |ago| {
        let time = now - chrono::Duration::hours(ago);
        let time = time.date_naive().and_hms_opt(time.hour(), 0, 0).unwrap();
        time.and_utc()
    };
    let (old, new) = (hour(5), hour(4));
    let write = |run, lead: u32| {
        let bytes = parameter_message(0, 0, 0x30, 280.0 + lead as f32, [0; 4], 103, 2);
        let path = dir.join(file(run, "AirTemp", lead));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let written = std::fs::File::options().write(true).open(&path).unwrap();
        written.set_modified(hour_ago).unwrap();
        bytes.len()
    };
    for lead in [0, 3, 17] {
        write(old, lead);
    }
    let (url, requests) = crate::files_tests::apache(source.dir.clone());
    let tokens = serde_json::json!([{ "file": "AirTemp", "name": "2t" }]);
    let mut config = config(dir, &[old.hour(), new.hour()], tokens);
    config.data_path = Some(url.as_str().into());
    let engine = GribEngine::new("caps", &config).unwrap();
    assert_eq!(engine.latest_reference_time(), Some(old));
    let pages = || {
        let made = std::mem::take(&mut *requests.lock().unwrap());
        made.iter().filter(|made| made.ends_with('/')).count()
    };
    assert!(pages() > 0, "found by its pages");

    let status = Status::new();
    status.set_connected();
    status.set_subscribed();
    Session::default().update(files(&engine), &status.snapshot());
    engine.scan_at(now).unwrap();
    pages();

    for (steps, lead) in [(1, 0), (2, 3), (3, 17)] {
        let length = write(new, lead);
        let href = format!("https://dd2.weather.gc.ca/{}", file(new, "AirTemp", lead));
        assert!(apply(&engine, &notification(&href, Some(length)), now));
        engine.publish_announced(files(&engine), now);
        assert_eq!(engine.latest_reference_time(), Some(new));
        assert_eq!(series(&engine, "2t").len(), steps);
        assert_eq!(pages(), 0, "lead {lead}");
        // The scan between two announcements leaves what was announced.
        let version = engine.content_version();
        engine.scan_at(now).unwrap();
        assert_eq!(engine.content_version(), version, "lead {lead}");
    }
    let later = now + chrono::Duration::hours(1);
    pages();
    let version = engine.content_version();
    engine.scan_at(later).unwrap();
    assert!(pages() > 0, "the published run is looked at again");
    assert_eq!(engine.content_version(), version);
    assert!(series(&engine, "2t").iter().all(Option::is_some));
}

/// While a run arrives, no step is taken to have been published without a
/// file: not one still to be announced, nor one a scan looked for and did
/// not find. Its map would be nodata (#1776), and cached. Only once the run
/// is published without the file is it so, until the file comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_not_announced_yet_is_not_one_published_without() {
    let source = TestSource::new();
    let dir = source.dir.as_path();
    let now = Utc::now();
    let hour = now - chrono::Duration::hours(4);
    let run = hour.date_naive().and_hms_opt(hour.hour(), 0, 0).unwrap();
    let run = run.and_utc();
    let tokens = serde_json::json!([
        { "file": "T-{level}", "name": "t", "levels": [850, 700] },
        { "file": "T-{level}", "name": "t", "levels": [500], "leads": "0" },
    ]);
    let mut config = config(dir, &[run.hour()], tokens);
    config.level_types = serde_json::from_value(serde_json::json!(["pressure"])).unwrap();
    let engine = GribEngine::new("caps", &config).unwrap();
    let status = Status::new();
    status.set_connected();
    status.set_subscribed();
    Session::default().update(files(&engine), &status.snapshot());
    engine.scan_at(now).unwrap();

    let announce = |level: u32, lead: u32, now| {
        let token = format!("T-{level}");
        let field = parameter_message(0, 0, 0x30, 280.0, [0; 4], 100, level * 100);
        let path = dir.join(file(run, &token, lead));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &field).unwrap();
        let href = format!("https://dd2.weather.gc.ca/{}", file(run, &token, lead));
        assert!(apply(&engine, &notification(&href, Some(field.len())), now));
        engine.publish_announced(files(&engine), now);
    };
    // The levels each step served is said to have been published without.
    let without = || -> Vec<(u32, Vec<u32>)> {
        let catalog = engine.source.catalog.load();
        let steps = catalog.runs.get(&run).into_iter();
        let steps = steps.flat_map(|run| &run.steps);
        let levels = steps.map(|(step, file)| {
            let levels = file.unpublished.iter().filter_map(|key| key.level);
            (step.whole_hours().unwrap(), levels.collect())
        });
        levels.collect()
    };
    let map = |level: f64, lead: i64| {
        let views = engine.level_collections();
        let time = Some(run + chrono::Duration::hours(lead));
        let crs = ds_core::map_engine::OutputCrs::Wgs84;
        let bbox = [0.0, 0.0, 1.0, 1.0];
        let version = views[0].content_version_for(Some("t"), time, None, Some(level));
        let tile = views[0].get_raster_tile(bbox, 2, 2, time, &crs, Some("t"), Some(level), None);
        (version, tile.map(|tile| tile.values.value_at(0)))
    };

    for level in [850, 700] {
        announce(level, 0, now);
        assert!(without().is_empty(), "the step waits for its last file");
    }
    announce(500, 0, now);
    assert_eq!(without(), [(0, vec![])]);
    announce(850, 3, now);
    assert_eq!(without(), [(0, vec![])], "700 hPa at 3 h is to come");
    // The feed passes it, and a scan does not find it.
    announce(850, 17, now);
    announce(700, 17, now);
    engine.scan_at(now).unwrap();
    assert_eq!(without(), [(0, vec![]), (17, vec![500])]);
    assert_eq!(map(500.0, 17).1.unwrap(), None, "not configured there");

    // The run is published without it.
    let later = now + chrono::Duration::minutes(31);
    engine.scan_at(later).unwrap();
    assert_eq!(without()[1], (3, vec![700, 500]));
    let (missing, tile) = map(700.0, 3);
    assert_eq!(tile.unwrap(), None);
    announce(700, 3, later);
    assert_eq!(without()[1], (3, vec![500]));
    let (drawn, tile) = map(700.0, 3);
    assert!(tile.unwrap().is_some());
    assert_ne!(missing, drawn, "the nodata tile is not served again");
}

/// An interruption, one over by the next look included, makes a scan due;
/// health names a lost broker after its delay and a silent feed.
#[test]
fn interruptions_are_scanned_for_and_silence_degrades() {
    let source = TestSource::new();
    let tokens = serde_json::json!([{ "file": "AirTemp", "name": "2t" }]);
    let engine = GribEngine::new("caps", &config(source.dir.as_path(), &[0], tokens)).unwrap();
    let wis2 = files(&engine).wis2().unwrap();
    let degraded = |reason| LiveStatus::Degraded { reason };
    let now = Utc::now();
    assert_eq!(wis2.health(now), degraded("connecting to WIS2 broker"));
    assert!(engine.live_health().is_empty(), "it has no data");
    assert!(engine.wis2_status().is_none());

    let status = Arc::new(Status::new());
    wis2.set_status(status.clone());
    assert_eq!(wis2.health(now), degraded("connecting to WIS2 broker"));
    status.set_connected();
    assert_eq!(
        wis2.health(now),
        degraded("WIS2 subscription not acknowledged")
    );
    status.set_subscribed();
    assert_eq!(wis2.health(now), LiveStatus::Ready);
    let later = now + chrono::Duration::hours(25);
    assert_eq!(
        wis2.health(later),
        degraded("no file announced over WIS2 within stale_after")
    );

    let mut session = Session::default();
    assert!(session.update(files(&engine), &status.snapshot()));
    status.set_disconnected();
    assert_eq!(
        wis2.health(now),
        LiveStatus::Ready,
        "for degrade_after_secs"
    );
    assert!(!session.update(files(&engine), &status.snapshot()));
    status.set_connected();
    status.set_subscribed();
    assert!(session.update(files(&engine), &status.snapshot()));
    status.set_disconnected();
    status.set_connected();
    status.set_subscribed();
    assert!(session.update(files(&engine), &status.snapshot()));
}

/// The poll loop runs without a broker to reach, and stops.
#[tokio::test(flavor = "multi_thread")]
async fn the_poll_loop_stops_without_a_broker() {
    let source = TestSource::new();
    let tokens = serde_json::json!([{ "file": "AirTemp", "name": "2t" }]);
    let engine = GribEngine::new("caps", &config(source.dir.as_path(), &[0], tokens)).unwrap();
    let engine = Arc::new(engine);
    let running = engine.clone();
    let polling = tokio::spawn(async move { running.poll_loop().await });
    while engine.wis2_status().is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    engine.shutdown();
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), polling).await;
    stopped.expect("the loop stops").unwrap();
}
