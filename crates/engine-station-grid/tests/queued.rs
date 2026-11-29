//! What the station-grid pool runs after its requester stops waiting, over
//! the repository's real station fixture (`testdata/weather.csv`) through
//! the public CSV engine: a request's queued analysis still unstarted past
//! its deadline and `REQUEST_GRACE` is dropped, a request that does not
//! wait queues at most `MAX_STARTS_WITHOUT_WAITING` analyses, and the
//! poll's pre-compute starts while request jobs hold every shared slot.
//!
//! The pool and the computation budget are process-wide, so this binary's
//! tests run one at a time and compare the budget's reserved bytes exactly.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use ds_core::config::{StationGridConfig, StationGridGeometry};
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::feature::{DatetimeInterval, FeatureQuery};
use ds_core::feature_engine::FeatureEngine;
use ds_core::map_engine::{MapEngine, OutputCrs};
use ds_core::model::{CoverageResponse, LocationSnapshot, ParameterDescriptions};
use engine_station_grid::engine::{MAX_STARTS_WITHOUT_WAITING, REQUEST_GRACE};
use engine_station_grid::{budget_metrics, pool_workers, StationGridEngine};

/// The tests share the pool and the budget: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn utc(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, day, hour, 0, 0).unwrap()
}

/// The CSV fixture, with area queries for the `gated` analysis times held
/// until the gate opens, and every slice read logged (its window's end).
struct Gated {
    csv: Arc<dyn EdrEngine>,
    gated: HashSet<DateTime<Utc>>,
    open: Mutex<bool>,
    opened: Condvar,
    /// Area queries waiting at the gate now.
    waiting: AtomicUsize,
    reads: Mutex<Vec<DateTime<Utc>>>,
}

impl Gated {
    fn new(gated: impl IntoIterator<Item = DateTime<Utc>>) -> Arc<Self> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/weather.csv");
        let store = engine_csv::CsvDataStore::load(path).expect("weather.csv loads");
        Arc::new(Self {
            csv: Arc::new(engine_csv::CsvEngine::new(store)),
            gated: gated.into_iter().collect(),
            open: Mutex::new(false),
            opened: Condvar::new(),
            waiting: AtomicUsize::new(0),
            reads: Mutex::new(Vec::new()),
        })
    }

    fn open(&self) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.opened.notify_all();
    }

    fn reads(&self) -> Vec<DateTime<Utc>> {
        let mut reads = self.reads.lock().unwrap().clone();
        reads.sort();
        reads
    }
}

impl EdrEngine for Gated {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        self.csv.get_locations()
    }

    fn query_location(
        &self,
        id: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.csv
            .query_location(id, datetime, parameters, z, reference_time)
    }

    fn get_parameters(&self) -> Vec<String> {
        self.csv.get_parameters()
    }

    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        self.csv.get_parameter_descriptions()
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.csv.get_temporal_extent()
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        self.csv.get_spatial_extent()
    }

    fn supported_query_types(&self) -> Vec<String> {
        self.csv.supported_query_types()
    }

    fn serves_station_series(&self) -> bool {
        self.csv.serves_station_series()
    }

    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let (_, end) = datetime.expect("the engine always sends a window");
        self.reads.lock().unwrap().push(end);
        if self.gated.contains(&end) {
            self.waiting.fetch_add(1, Ordering::SeqCst);
            let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            while !*open {
                open = self.opened.wait(open).unwrap_or_else(|e| e.into_inner());
            }
            drop(open);
            self.waiting.fetch_sub(1, Ordering::SeqCst);
        }
        self.csv
            .query_area(coords, datetime, parameters, z, reference_time)
    }
}

/// A small grid over the fixture's stations: 26 × 24 cells.
fn config(precompute: usize) -> StationGridConfig {
    StationGridConfig {
        source: "weather".into(),
        parameters: vec!["temperature".into()],
        elevation_source: None,
        elevation_parameter: None,
        land_mask_source: None,
        land_mask_parameter: None,
        exclude_where: Default::default(),
        grid: StationGridGeometry {
            crs: "EPSG:4326".into(),
            bbox: [19.0, 59.0, 32.0, 71.0],
            resolution: 0.5,
        },
        method: "idw".into(),
        power: None,
        correlation_length_km: None,
        max_neighbours: 8,
        search_radius_km: 150.0,
        max_age: "PT1H".into(),
        cadence: Some("PT1H".into()),
        poll_interval_secs: 60,
        precompute,
    }
}

fn engine(id: &str, source: &Arc<Gated>, precompute: usize) -> Arc<StationGridEngine> {
    let source: Arc<dyn EdrEngine> = source.clone();
    Arc::new(StationGridEngine::new(id, "weather", source, &config(precompute)).unwrap())
}

fn reserved() -> u64 {
    budget_metrics().0
}

fn analyses(engine: &StationGridEngine) -> u64 {
    engine.metrics().0
}

/// Wait until `done`, failing after a few seconds.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let give_up = Instant::now() + StdDuration::from_secs(10);
    while !done() {
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(StdDuration::from_millis(5));
    }
}

fn position(
    engine: &StationGridEngine,
    t: DateTime<Utc>,
) -> Result<CoverageResponse, DataServerError> {
    engine.query_position("POINT(24.95 60.25)", Some((t, t)), None, None, None)
}

/// Requests without a deadline whose analyses wait at the gate, one per
/// shared pool slot, so every later request job queues. The gate opens
/// when they are released or dropped (a failed assertion included).
struct Held {
    gate: Arc<Gated>,
    threads: Vec<JoinHandle<Result<CoverageResponse, DataServerError>>>,
}

impl Held {
    fn every_shared_slot(engine: &Arc<StationGridEngine>, gate: &Arc<Gated>) -> Self {
        let mut times: Vec<DateTime<Utc>> = gate.gated.iter().copied().collect();
        times.sort();
        let threads = times
            .into_iter()
            .map(|t| {
                let engine = engine.clone();
                std::thread::spawn(move || position(&engine, t))
            })
            .collect();
        let held = Self {
            gate: gate.clone(),
            threads,
        };
        until("every shared slot is held at the gate", || {
            gate.waiting.load(Ordering::SeqCst) == gate.gated.len()
        });
        held
    }

    fn release(mut self) {
        self.gate.open();
        for thread in self.threads.drain(..) {
            assert!(thread.join().unwrap().is_ok(), "a held request is served");
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.gate.open();
    }
}

/// One gated time per shared pool slot.
fn gated_times() -> Vec<DateTime<Utc>> {
    (0..pool_workers() as u32)
        .map(|h| utc(5 + h / 24, h % 24))
        .collect()
}

/// A request's analysis still queued when its deadline and `REQUEST_GRACE`
/// have passed is dropped without reading the source or computing: its
/// reservation is released while the pool is still busy, and its key is
/// free, so a later request computes it.
#[test]
fn queued_request_analyses_past_their_deadline_are_not_computed() {
    let _serial = serial();
    let gate = Gated::new(gated_times());
    let engine = engine("queued-deadline", &gate, 0);
    let held = Held::every_shared_slot(&engine, &gate);
    let busy = reserved();

    // Map tiles whose deadline, with the grace, ends 100 ms from now: each
    // queues its analysis behind the held slots and is a 503 at once.
    let queued = [utc(10, 0), utc(10, 1), utc(10, 2)];
    {
        let deadline = Instant::now()
            .checked_sub(REQUEST_GRACE)
            .expect("an uptime past the grace")
            + StdDuration::from_millis(100);
        let _deadline = ds_core::deadline::enter(Some(deadline));
        for t in queued {
            let tile = engine.get_raster_tile(
                [24.0, 60.0, 26.0, 61.0],
                4,
                4,
                Some(t),
                &OutputCrs::Wgs84,
                None,
                None,
                None,
            );
            assert!(matches!(tile, Err(DataServerError::ResourceExhausted)));
        }
    }
    assert!(reserved() > busy, "the queued analyses hold their bytes");
    until("the unstarted analyses release their bytes", || {
        reserved() == busy
    });

    held.release();
    until("the pool is idle", || reserved() == 0);
    let reads = gate.reads();
    assert!(
        queued.iter().all(|t| !reads.contains(t)),
        "an unstarted analysis read nothing: {reads:?}"
    );
    assert_eq!(analyses(&engine), gated_times().len() as u64);

    // Its key was released: a later request computes it.
    assert!(position(&engine, queued[0]).is_ok());
    assert_eq!(analyses(&engine), gated_times().len() as u64 + 1);
    assert!(gate.reads().contains(&queued[0]));
}

/// A Features request runs without a deadline and does not wait: it queues
/// at most `MAX_STARTS_WITHOUT_WAITING` of its missing analyses and answers
/// 503 at once; each retry queues the next ones until the page is served.
#[test]
fn a_request_that_does_not_wait_queues_at_most_a_few_analyses() {
    let _serial = serial();
    let gate = Gated::new([]);
    let engine = engine("queued-features", &gate, 0);
    let times: Vec<DateTime<Utc>> = (0..10).map(|h| utc(12, h)).collect();
    let query = FeatureQuery {
        datetime: Some(DatetimeInterval {
            start: Some(times[0]),
            end: Some(times[9]),
        }),
        limit: 10_000,
        ..Default::default()
    };
    assert!(MAX_STARTS_WITHOUT_WAITING < times.len());

    let mut computed = 0;
    for attempt in 1.. {
        let started = Instant::now();
        let page = engine.get_features(&query);
        assert!(started.elapsed() < StdDuration::from_secs(1), "no wait");
        until("the queued analyses finish", || reserved() == 0);
        let before = computed;
        computed = analyses(&engine) as usize;
        match page {
            Ok(page) => {
                assert_eq!(computed, times.len(), "attempt {attempt}");
                assert_eq!(before, computed, "the last attempt is served cached");
                assert!(page.number_matched.unwrap() > 0);
                assert_eq!(
                    attempt,
                    times.len().div_ceil(MAX_STARTS_WITHOUT_WAITING) + 1
                );
                break;
            }
            Err(e) => {
                assert!(matches!(e, DataServerError::ResourceExhausted), "{e}");
                let queued = (times.len() - before).min(MAX_STARTS_WITHOUT_WAITING);
                assert_eq!(computed - before, queued, "attempt {attempt}");
                // The earliest missing analyses, each read once.
                assert_eq!(gate.reads(), times[..computed], "attempt {attempt}");
            }
        }
    }
}

/// The poll's pre-compute has a pool slot of its own: it runs while
/// request jobs hold every shared slot and another request job queues
/// behind them.
#[test]
fn the_poll_pre_computes_while_request_jobs_hold_the_pool() {
    let _serial = serial();
    let gate = Gated::new(gated_times());
    let busy_engine = engine("queued-busy", &gate, 0);
    let held = Held::every_shared_slot(&busy_engine, &gate);
    let busy = reserved();
    let behind = {
        let engine = busy_engine.clone();
        std::thread::spawn(move || position(&engine, utc(10, 6)))
    };
    until("a request job queues behind the held slots", || {
        reserved() > busy
    });

    let polled = engine("queued-poll", &Gated::new([]), 1);
    let (done, finished) = std::sync::mpsc::channel();
    let poll = {
        let polled = polled.clone();
        std::thread::spawn(move || {
            polled.poll_once();
            let _ = done.send(());
        })
    };
    assert!(
        finished.recv_timeout(StdDuration::from_secs(10)).is_ok(),
        "the poll's pre-compute waited behind request jobs"
    );
    poll.join().unwrap();
    assert_eq!(
        analyses(&polled),
        1,
        "the latest analysis was computed ahead"
    );
    assert_eq!(gate.waiting.load(Ordering::SeqCst), gated_times().len());

    held.release();
    assert!(
        behind.join().unwrap().is_ok(),
        "the queued request is served"
    );
    until("the pool is idle", || reserved() == 0);
}
