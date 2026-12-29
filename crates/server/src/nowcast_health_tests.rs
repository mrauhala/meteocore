//! Nowcast generations that keep failing degrade the collection in
//! `/health` (#1616), over a mock source.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use ds_core::error::DataServerError;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};

use super::{effective_health, CollectionHealth, CollectionStatus};

struct Source {
    times: Mutex<Vec<DateTime<Utc>>>,
    /// Values missing from every tile.
    short_by: Mutex<usize>,
}

impl MapEngine for Source {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        _time: Option<DateTime<Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let len = (width * height) as usize - *self.short_by.lock().unwrap();
        Ok(RasterTile {
            width,
            height,
            values: RasterValues::F32 {
                data: vec![0.0; len],
                nodata: None,
            },
        })
    }

    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some([20.0, 60.0, 24.0, 64.0]),
            times: self.times.lock().unwrap().clone(),
            parameter: "DBZH".into(),
            unit: "dBZ".into(),
            parameters: vec![],
            vertical: None,
            grid_size: Some([64, 64]),
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

#[test]
fn failing_generations_degrade_health_until_one_succeeds() {
    let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata");
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [[collections]]\nid = \"alerts\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"cap\"\napis = [\"features\"]\n\
             [collections.cap]\ndata_path = \"{testdata}/cap\"\n"
        ),
    )
    .unwrap();
    let state = crate::watcher::tests::build_state(&config);

    let t0: DateTime<Utc> = "2026-07-20T12:00:00Z".parse().unwrap();
    let source = Arc::new(Source {
        times: Mutex::new(vec![t0, t0 + Duration::minutes(5)]),
        short_by: Mutex::new(1),
    });
    let nowcast =
        serde_json::from_value(serde_json::json!({"source": "radar", "horizon": "PT10M"})).unwrap();
    let engine = Arc::new(
        engine_nowcast::NowcastEngine::new("nc", "radar", source.clone(), &nowcast).unwrap(),
    );
    state.nowcast_engines.write().unwrap().push(engine.clone());
    state.health.write().unwrap().push(CollectionHealth {
        id: "nc".into(),
        engine_type: "nowcast".into(),
        status: CollectionStatus::Degraded,
        error: Some("waiting for first nowcast generation".into()),
    });
    let health = || {
        let entry = effective_health(&state).into_iter().find(|h| h.id == "nc");
        entry.map(|h| (h.status, h.error)).unwrap()
    };
    let failing = |(status, reason): (CollectionStatus, Option<String>)| {
        assert_eq!(status, CollectionStatus::Degraded);
        let reason = reason.unwrap();
        assert!(reason.contains("nowcast generations failed"), "{reason}");
        assert!(!reason.contains("4095"), "no internal detail: {reason}");
    };

    // Before any generation: the reason says that they fail.
    engine.poll_once();
    assert_eq!(
        health().1.as_deref(),
        Some("waiting for first nowcast generation")
    );
    engine.poll_once();
    engine.poll_once();
    failing(health());

    *source.short_by.lock().unwrap() = 0;
    engine.poll_once();
    assert_eq!(health(), (CollectionStatus::Ready, None));

    // And over the generation it still serves.
    *source.short_by.lock().unwrap() = 1;
    source
        .times
        .lock()
        .unwrap()
        .push(t0 + Duration::minutes(10));
    for _ in 0..3 {
        engine.poll_once();
    }
    assert!(engine.has_data());
    failing(health());
}
