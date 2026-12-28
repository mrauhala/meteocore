//! Waiting for a grid never holds a worker of the shared query runtime
//! (#1617): EDR queries and WMS GetFeatureInfo run as tasks there, and the
//! source read a grid needs can need that runtime too, as a pooled PostGIS
//! connection's I/O task does. Twice as many queries as the runtime has
//! workers wait at once here, over a source whose read runs a task on it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use ds_core::config::{StationGridConfig, StationGridGeometry};
use ds_core::edr_engine::EdrEngine;
use ds_core::error::DataServerError;
use ds_core::model::{CoverageResponse, LocationSnapshot, ParameterDescriptions};
use ds_executor::{query_runtime, query_workers, RenderJob};
use engine_station_grid::StationGridEngine;

/// How long a query may wait for its grid. Without the fix every query
/// waits this long and fails; with it they take well under a second.
const QUERY_DEADLINE: StdDuration = StdDuration::from_secs(8);

/// The CSV fixture, whose area queries wait for a task on the query
/// runtime once `queries` have filled that runtime's workers.
struct ReadsThroughTheQueryRuntime {
    csv: Arc<engine_csv::CsvEngine>,
    /// Queries that reached the engine.
    queries: Arc<AtomicUsize>,
    reads: AtomicUsize,
}

impl EdrEngine for ReadsThroughTheQueryRuntime {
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

    /// Runs on the station-grid pool.
    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let give_up = Instant::now() + StdDuration::from_secs(5);
        while self.queries.load(Ordering::SeqCst) < query_workers() {
            assert!(Instant::now() < give_up, "the queries never started");
            std::thread::sleep(StdDuration::from_millis(1));
        }
        // From reaching the engine to waiting for the grid.
        std::thread::sleep(StdDuration::from_millis(100));
        let (tx, rx) = std::sync::mpsc::channel();
        query_runtime().spawn(async move {
            let _ = tx.send(());
        });
        rx.recv().expect("the query runtime runs the read's task");
        self.csv
            .query_area(coords, datetime, parameters, z, reference_time)
    }
}

/// A small grid over the fixture's stations: 26 × 24 cells.
fn config() -> StationGridConfig {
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
        precompute: 0,
    }
}

/// Queries at `times`, one task each on the query runtime, all at once:
/// each returns a value and the source is read once per distinct time.
async fn every_query_is_served(
    csv: &Arc<engine_csv::CsvEngine>,
    id: &str,
    times: Vec<DateTime<Utc>>,
    feature_info: bool,
) {
    let queries = Arc::new(AtomicUsize::new(0));
    let source = Arc::new(ReadsThroughTheQueryRuntime {
        csv: csv.clone(),
        queries: queries.clone(),
        reads: AtomicUsize::new(0),
    });
    let engine =
        Arc::new(StationGridEngine::new(id, "weather", source.clone(), &config()).unwrap());
    let distinct: std::collections::HashSet<_> = times.iter().copied().collect();
    let slots = Arc::new(tokio::sync::Semaphore::new(times.len()));

    let mut running = Vec::new();
    for t in times {
        let engine = engine.clone();
        let queries = queries.clone();
        let query = move || {
            queries.fetch_add(1, Ordering::SeqCst);
            engine.query_position("POINT(24.95 60.25)", Some((t, t)), None, None, None)
        };
        running.push(if feature_info {
            let job = RenderJob::acquire_feature_info(slots.clone())
                .await
                .expect("a free slot");
            tokio::spawn(async move { job.run_query(query).await.expect("the query ran") })
        } else {
            // As api-edr's executor: a task under the query's deadline.
            query_runtime().spawn(async move {
                let _deadline = ds_core::deadline::enter(Some(Instant::now() + QUERY_DEADLINE));
                query()
            })
        });
    }
    for query in running {
        let answer = query.await.expect("no panic");
        assert!(answer.is_ok(), "{id}: {answer:?}");
    }
    assert_eq!(source.reads.load(Ordering::SeqCst), distinct.len(), "{id}");
}

fn utc(hour: usize) -> DateTime<Utc> {
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
    start + chrono::Duration::hours(hour as i64)
}

/// Queries that fill every worker, each waiting for a grid of its own (the
/// queued job's result) or all for one (another query's computation), get
/// their grids, though each grid's read needs a worker. The two paths park
/// in different calls. One test, since the runtime is process-wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queries_waiting_on_every_query_worker_still_get_their_grids() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/weather.csv");
    let store = engine_csv::CsvDataStore::load(path).expect("weather.csv loads");
    let csv = Arc::new(engine_csv::CsvEngine::new(store));
    let queries = 2 * query_workers();
    for feature_info in [false, true] {
        let own = (0..queries).map(utc).collect();
        every_query_is_served(&csv, "waits-own", own, feature_info).await;
        let shared = vec![utc(0); queries];
        every_query_is_served(&csv, "waits-shared", shared, feature_info).await;
    }
}
