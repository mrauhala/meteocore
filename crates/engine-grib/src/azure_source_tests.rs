//! A collection read from an Azure Blob container with a SAS token (#1560),
//! over a local container and token endpoint.

use super::*;
use crate::test_support::{message, TestSource};
use ds_core::edr_engine::EdrEngine;
use ds_storage::test_util::{BlobServer, TOKEN_SECRET};

const RUN: &str = "runs/00z/";

/// Put step `step` of the run at 2026-04-05T00Z in the container, a 2 m
/// temperature of `kelvin` everywhere.
fn put_step(server: &BlobServer, step: u32, kelvin: f32) {
    let source = TestSource::new();
    let field = message(0, kelvin, [0; 4], 103, 2);
    source.write("f", &[("TMP", "2 m above ground", field)], step);
    for suffix in ["grib2", "idx"] {
        let bytes = std::fs::read(source.dir.join(format!("f.{suffix}"))).unwrap();
        server.put(&format!("{RUN}f{step:03}.{suffix}"), bytes);
    }
}

/// A collection on `server`; its run hour is past at any time of day.
fn config(server: &BlobServer) -> GribConfig {
    let mut config: GribConfig = serde_json::from_value(serde_json::json!({
        "prefix_pattern": "runs/{run}z/", "run_hours": [0],
        "index_format": "wgrib2", "index_suffix": ".idx", "grid_cache_mb": 0
    }))
    .unwrap();
    config.azure = Some(server.source());
    config
}

fn at(hour: i64) -> DateTime<Utc> {
    "2026-04-05T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + chrono::Duration::hours(hour)
}

fn map(engine: &GribEngine, hour: i64) -> Result<RasterTile, DataServerError> {
    engine.get_raster_tile(
        [0.0, 0.0, 1.0, 1.0],
        2,
        2,
        Some(at(hour)),
        &OutputCrs::Wgs84,
        None,
        None,
        None,
    )
}

/// It loads, polls a new step, draws a map and answers a position query.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_loads_polls_renders_and_answers_edr_from_azure() {
    let server = BlobServer::new();
    put_step(&server, 0, 280.0);
    let engine = GribEngine::new("azure", &config(&server)).unwrap();
    let steps = |engine: &GribEngine| engine.catalog().latest_run().unwrap().steps.len();
    assert_eq!(steps(&engine), 1);
    put_step(&server, 1, 290.0);
    engine.scan_once().unwrap();
    assert_eq!(steps(&engine), 2);

    let tile = map(&engine, 1).unwrap();
    assert!(tile.values.iter_values().any(|value| value.is_some()));
    let answer = engine
        .query_position("POINT(0.5 0.5)", None, None, None, None)
        .unwrap();
    let ds_core::model::CoverageResponse::Single(answer) = answer else {
        panic!("one coverage");
    };
    let values: Vec<_> = answer.ranges.values().next().unwrap().values.clone();
    assert_eq!(values.len(), 2);
    assert!(values[1].unwrap() > values[0].unwrap());

    assert_eq!(server.tokens_issued(), 1);
    assert_eq!(server.refusals(), 0);
}

/// A container refusing its token, or one whose token endpoint is down, is
/// the source being unavailable, the APIs' 503, not a fault of the server.
/// The catalog stays, and the reads come back with the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_that_fails_makes_reads_unavailable() {
    let server = BlobServer::new();
    put_step(&server, 0, 280.0);
    let engine = GribEngine::new("azure-token", &config(&server)).unwrap();
    server.revoke_tokens();
    let Err(error) = map(&engine, 0) else {
        panic!("a map without a token");
    };
    assert!(matches!(error, DataServerError::Unavailable(_)), "{error}");
    assert!(!error.to_string().contains(TOKEN_SECRET), "{error}");
    engine.scan_once().unwrap();
    assert!(engine.catalog().latest_run().is_some());

    // Loading with the endpoint down is an empty catalog the poll fills.
    let down = BlobServer::new();
    put_step(&down, 0, 280.0);
    down.fail_tokens(Some("503 Service Unavailable"));
    let engine = GribEngine::new("azure-down", &config(&down)).unwrap();
    assert!(engine.catalog().latest_run().is_none());
}

/// A collection whose first source throttles loads, polls and draws from
/// its fallback, and a new run is not published twice for the copies'
/// modification times (#1560).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_reads_its_fallback_while_the_first_source_is_unavailable() {
    let (first, second) = (BlobServer::new(), BlobServer::new());
    let _quick = ds_storage::test_util::quick_container_backoff(&first.source());
    let mut config = config(&first);
    config.fallback = Some(ds_core::config::GribFallbackConfig {
        endpoint: None,
        bucket: None,
        azure: Some(second.source()),
    });
    first.fail_blobs(Some("503 Server Busy"));
    put_step(&second, 0, 280.0);
    let engine = GribEngine::new("azure-fallback", &config).unwrap();
    assert_eq!(engine.catalog().latest_run().unwrap().steps.len(), 1);
    assert!(!engine.source_backing_off(), "the pre-warm goes on");
    put_step(&second, 1, 290.0);
    engine.scan_once().unwrap();
    assert_eq!(engine.catalog().latest_run().unwrap().steps.len(), 2);
    assert!(map(&engine, 1).is_ok());
    let versions = engine.catalog().content_version;

    // The first source serves again: nothing to read a second time.
    for step in [0, 1] {
        put_step(&first, step, 280.0 + 10.0 * step as f32);
    }
    first.fail_blobs(None);
    second.take_requests();
    engine.scan_once().unwrap();
    assert_eq!(engine.catalog().content_version, versions);

    let failovers = ds_storage::failovers();
    let served = failovers
        .iter()
        .find(|served| served.collection.as_deref() == Some("azure-fallback"))
        .unwrap();
    assert_eq!(served.store, first.label());
    assert_eq!(served.fallback, second.label());
}
