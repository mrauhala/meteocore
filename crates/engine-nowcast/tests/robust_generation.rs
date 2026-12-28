//! A generation over degenerate source input, a panic or a shutdown ends as
//! a counted failure or an early return, never a stop of the poll loop
//! (#1616).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use chrono::{DateTime, Duration, Utc};

use ds_core::config::NowcastConfig;
use ds_core::error::DataServerError;
use ds_core::events::{EventPoint, EventSource};
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};
use engine_nowcast::NowcastEngine;

const W: u32 = 200;
const H: u32 = 200;
const EXTENT: [f64; 4] = [0.0, 50.0, 10.0, 60.0];
const ECHO_RAW: u8 = 175;
const NODATA: u8 = 255;

fn t0() -> DateTime<Utc> {
    "2026-07-20T12:00:00Z".parse().unwrap()
}

/// A disc of 40 dBZ moving 4 px per 5 minutes to the right.
fn truth_frame(t: DateTime<Utc>) -> Vec<u8> {
    let cx = 60.0 + 4.0 * (t - t0()).num_seconds() as f64 / 300.0;
    let mut data = vec![0u8; (W * H) as usize];
    for (i, cell) in data.iter_mut().enumerate() {
        let x = (i % W as usize) as f64 + 0.5;
        let y = (i / W as usize) as f64 + 0.5;
        if (x - cx).powi(2) + (y - 100.0).powi(2) <= 15.0 * 15.0 {
            *cell = ECHO_RAW;
        }
    }
    data
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Every tile is one value short of its width × height.
    ShortBuffer,
    /// The next tile panics, the ones after it are good.
    PanicOnce,
    /// Reading a tile shuts the engine down, as a reload may at any time.
    ShutDown,
}

struct Source {
    times: RwLock<Vec<DateTime<Utc>>>,
    extent: [f64; 4],
    grid_size: [u32; 2],
    fault: Mutex<Fault>,
    reads: AtomicUsize,
    engine: OnceLock<Weak<NowcastEngine>>,
}

impl MapEngine for Source {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let mut data = truth_frame(time.unwrap());
        let fault = {
            let mut fault = self.fault.lock().unwrap();
            let now = *fault;
            if now == Fault::PanicOnce {
                *fault = Fault::None;
            }
            now
        };
        match fault {
            Fault::None => {}
            Fault::ShortBuffer => {
                data.pop();
            }
            Fault::PanicOnce => panic!("a malformed frame"),
            Fault::ShutDown => self.engine.get().unwrap().upgrade().unwrap().shutdown(),
        }
        Ok(RasterTile {
            width,
            height,
            values: RasterValues::U8 {
                data,
                nodata: Some(NODATA),
                gain: 0.4,
                offset: -30.0,
            },
        })
    }

    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some(self.extent),
            times: self.times.read().unwrap().clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
            vertical: None,
            grid_size: Some(self.grid_size),
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

fn source(times: &[DateTime<Utc>]) -> Source {
    Source {
        times: RwLock::new(times.to_vec()),
        extent: EXTENT,
        grid_size: [W, H],
        fault: Mutex::new(Fault::None),
        reads: AtomicUsize::new(0),
        engine: OnceLock::new(),
    }
}

fn two_frames() -> [DateTime<Utc>; 2] {
    [t0(), t0() + Duration::minutes(5)]
}

fn config(step: Option<&str>) -> NowcastConfig {
    let mut config: NowcastConfig =
        serde_json::from_value(serde_json::json!({"source": "mock", "horizon": "PT30M"})).unwrap();
    config.step = step.map(str::to_owned);
    config
}

fn build(source: Source, step: Option<&str>) -> (Arc<Source>, Arc<NowcastEngine>) {
    let source = Arc::new(source);
    let engine = Arc::new(NowcastEngine::new("nc", "mock", source.clone(), &config(step)).unwrap());
    source.engine.set(Arc::downgrade(&engine)).unwrap();
    (source, engine)
}

/// `(generations, failures)`.
fn counts(engine: &NowcastEngine) -> (u64, u64) {
    let (generations, failures, ..) = engine.metrics();
    (generations, failures)
}

/// One poll, failing the test instead of hanging it.
fn poll(engine: &Arc<NowcastEngine>) {
    let (done, wait) = std::sync::mpsc::channel();
    let polled = engine.clone();
    std::thread::spawn(move || {
        polled.poll_once();
        done.send(()).unwrap();
    });
    wait.recv_timeout(std::time::Duration::from_secs(120))
        .expect("the poll returns");
}

#[test]
fn a_degenerate_source_extent_fails_the_generation() {
    for extent in [
        [5.0, 50.0, 5.0, 60.0],
        [0.0, 55.0, 10.0, 55.0],
        [f64::NAN, 50.0, 10.0, 60.0],
        // Across the antimeridian: the working grid cannot describe it.
        [170.0, 50.0, -170.0, 60.0],
    ] {
        let mut source = source(&two_frames());
        source.extent = extent;
        let (source, engine) = build(source, None);
        poll(&engine);
        assert_eq!(counts(&engine), (0, 1), "{extent:?}");
        assert_eq!(source.reads.load(Ordering::Relaxed), 0, "{extent:?}");
    }
}

#[test]
fn a_zero_grid_size_fails_the_generation() {
    for grid_size in [[0, H], [W, 0]] {
        let mut source = source(&two_frames());
        source.grid_size = grid_size;
        let (_source, engine) = build(source, None);
        poll(&engine);
        assert_eq!(counts(&engine), (0, 1), "{grid_size:?}");
    }
}

/// A buffer that does not match its tile fails each poll, which degrades
/// `/health` after a few, and the next good frame clears it.
#[test]
fn a_mismatched_buffer_is_a_counted_failure_until_a_good_frame() {
    let (source, engine) = build(source(&two_frames()), None);
    poll(&engine);
    assert_eq!(counts(&engine), (1, 0));

    *source.fault.lock().unwrap() = Fault::ShortBuffer;
    let next = t0() + Duration::minutes(10);
    source.times.write().unwrap().push(next);
    poll(&engine);
    assert_eq!(counts(&engine), (1, 1));
    assert_eq!(engine.degraded_reason(), None, "one failure is a hiccup");
    poll(&engine);
    poll(&engine);
    assert_eq!(counts(&engine), (1, 3));
    let reason = engine.degraded_reason().expect("three in a row degrade");
    assert!(reason.contains("3 nowcast generations"), "{reason}");

    // The source drops the frame: its newest one is served, so all is well.
    source.times.write().unwrap().pop();
    poll(&engine);
    assert_eq!(engine.degraded_reason(), None);
    source.times.write().unwrap().push(next);

    *source.fault.lock().unwrap() = Fault::None;
    poll(&engine);
    assert_eq!(counts(&engine), (2, 3));
    assert_eq!(engine.degraded_reason(), None);
}

/// Any other panic is counted, and the supervised loop, as the server runs
/// it, polls again.
#[tokio::test(start_paused = true)]
async fn a_panic_is_a_counted_failure_and_polling_goes_on() {
    let (source, engine) = build(source(&two_frames()), None);
    *source.fault.lock().unwrap() = Fault::PanicOnce;
    let supervised = tokio::spawn(ds_poll::supervise(engine.clone(), |_| {}));
    for _ in 0..1000 {
        if engine.has_data() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert_eq!(counts(&engine), (1, 1));
    engine.shutdown();
    supervised.await.unwrap();
}

/// A frame stamped a second before the anchor is no motion pair for a
/// 5-minute step: the frame before it is, and the forecast still tracks.
#[test]
fn a_frame_a_second_before_the_anchor_is_left_out_of_the_motion() {
    let anchor = t0() + Duration::minutes(10);
    let times = [
        t0(),
        t0() + Duration::minutes(5),
        anchor - Duration::seconds(1),
        anchor,
    ];
    let (_source, engine) = build(source(&times), Some("PT5M"));
    poll(&engine);
    assert_eq!(counts(&engine), (1, 0));
    let lead = anchor + Duration::minutes(30);
    let tile = engine
        .get_raster_tile(
            EXTENT,
            W,
            H,
            Some(lead),
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .unwrap();
    let truth = truth_frame(lead);
    let (mut inter, mut union) = (0u32, 0u32);
    for (i, &raw) in truth.iter().enumerate() {
        let forecast = tile.values.value_at(i).is_some_and(|v| v > 35.0);
        let observed = raw == ECHO_RAW;
        inter += u32::from(forecast && observed);
        union += u32::from(forecast || observed);
    }
    let iou = f64::from(inter) / f64::from(union);
    assert!(iou > 0.8, "the forecast must track the echo (IoU {iou})");
}

/// Nothing but frames a second apart: no motion can be measured over them
/// for a 5-minute step, and no lead is advected 300 times over.
#[test]
fn frames_a_second_apart_fail_under_a_long_step() {
    let (source, engine) = build(source(&[t0(), t0() + Duration::seconds(1)]), Some("PT5M"));
    poll(&engine);
    assert_eq!(counts(&engine), (0, 1));
    assert_eq!(source.reads.load(Ordering::Relaxed), 0);
}

#[test]
fn a_shutdown_between_two_reads_abandons_the_generation() {
    let (source, engine) = build(source(&two_frames()), None);
    *source.fault.lock().unwrap() = Fault::ShutDown;
    poll(&engine);
    assert_eq!(source.reads.load(Ordering::Relaxed), 1);
    assert!(!engine.has_data());
    assert_eq!(counts(&engine), (0, 0), "abandoned, not failed");
}

/// The last read of a generation: only the forecast frames follow.
#[test]
fn a_shutdown_before_the_forecast_frames_publishes_nothing() {
    #[derive(Default)]
    struct ShutDown(OnceLock<Weak<NowcastEngine>>);
    impl EventSource for ShutDown {
        fn recent_events(
            &self,
            _start: DateTime<Utc>,
            _end: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<EventPoint>, DataServerError> {
            self.0.get().unwrap().upgrade().unwrap().shutdown();
            Ok(Vec::new())
        }
    }
    let events = Arc::new(ShutDown::default());
    let engine = Arc::new(
        NowcastEngine::new("nc", "mock", Arc::new(source(&two_frames())), &config(None))
            .unwrap()
            .with_lightning_source(events.clone()),
    );
    events.0.set(Arc::downgrade(&engine)).unwrap();
    poll(&engine);
    assert!(!engine.has_data());
    assert_eq!(counts(&engine), (0, 0));
}
