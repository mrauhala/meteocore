//! A poll whose listing finds no file keeps the catalog and the poll
//! interval (#1584). Only a failed LIST or a failed read backs the poll off,
//! so a source that publishes late is caught up with on the next poll, not
//! up to 16 intervals later. The loop runs with a sleep the test drives: no
//! interval is waited out.

use std::sync::atomic::Ordering;
use std::time::Duration;

use ds_storage::DataStore;
use tokio::sync::{mpsc, Semaphore};

use super::*;
use crate::remote_header_tests::{FlakyStore, FIXTURE, KEY};

/// The frame the source publishes after it has been empty.
const LATE_KEY: &str = "d/radar_20260324T2320Z.tif";
const LATE_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../testdata/radar/radar_20260324T2320Z.tif"
);

/// The collection's `poll_interval_secs`.
const INTERVAL: Duration = Duration::from_secs(300);

/// More failures than any test makes reads: every range read fails.
const EVERY_READ: usize = usize::MAX / 2;

/// An engine over `store`'s prefix `d`, its one frame catalogued: a fixed
/// prefix, whose failed LIST fails the scan, or with `dated`, a
/// `prefix_pattern` source, whose prefixes are listed and fail apart. No
/// tile cache, so no poll pre-warms.
fn engine(store: &Arc<FlakyStore>, dated: bool) -> Arc<GeoTiffEngine> {
    let config: GeoTiffConfig = serde_json::from_value(serde_json::json!({
        "filename_template": "radar_%Y%m%dT%H%MZ.tif",
        "parameter": "reflectivity",
        "unit": "dBZ",
        "poll_interval_secs": INTERVAL.as_secs(),
        "tile_cache_mb": 0,
    }))
    .unwrap();
    let data_store = DataStore::new(store.clone());
    let mut engine =
        GeoTiffEngine::remote_for_test("poll-backoff", &config, data_store.clone(), "d").unwrap();
    if dated {
        engine.store_mode = StoreMode::RemoteDynamic {
            store: data_store.for_collection("poll-backoff"),
            prefix_pattern: "d".to_string(),
            scan_days: 1,
            time_window: None,
        };
    }
    assert_eq!(catalogued(&engine), [KEY]);
    Arc::new(engine)
}

/// The keys the catalog holds, oldest first.
fn catalogued(engine: &GeoTiffEngine) -> Vec<String> {
    engine
        .catalog
        .load()
        .entries
        .values()
        .map(|entry| entry.path.to_string_lossy().into_owned())
        .collect()
}

/// A running poll loop whose every sleep hands its delay to the test and
/// lasts until the test lets the loop poll.
struct Loop {
    delays: mpsc::UnboundedReceiver<Duration>,
    polls: Arc<Semaphore>,
    task: tokio::task::JoinHandle<()>,
}

impl Loop {
    fn start(engine: &Arc<GeoTiffEngine>) -> Self {
        let (sent, delays) = mpsc::unbounded_channel();
        let polls = Arc::new(Semaphore::new(0));
        let (engine, permits) = (Arc::clone(engine), Arc::clone(&polls));
        let task = tokio::spawn(async move {
            engine
                .poll_loop_with(move |delay| {
                    let (sent, permits) = (sent.clone(), Arc::clone(&permits));
                    async move {
                        sent.send(delay).unwrap();
                        // Closed: the test ends the loop.
                        permits
                            .acquire()
                            .await
                            .map(|permit| permit.forget())
                            .is_ok()
                    }
                })
                .await;
        });
        Self {
            delays,
            polls,
            task,
        }
    }

    /// The delay the loop sleeps next.
    async fn sleeping(&mut self) -> Duration {
        tokio::time::timeout(Duration::from_secs(10), self.delays.recv())
            .await
            .expect("the loop goes to sleep")
            .expect("the loop runs")
    }

    /// Let the loop poll once; the delay it then sleeps.
    async fn poll(&mut self) -> Duration {
        self.polls.add_permits(1);
        self.sleeping().await
    }

    async fn stop(self) {
        self.polls.close();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("the loop ends")
            .unwrap();
    }
}

/// The source empties for longer than the old back-off took to reach 16×,
/// then a frame arrives: every empty poll keeps the catalog and waits the
/// interval, a failed LIST in between backs off as before, and the first
/// poll after the frame lands catalogues it.
async fn empty_then_late(dated: bool) {
    let store = FlakyStore::with_object(std::fs::read(FIXTURE).unwrap());
    let engine = engine(&store, dated);
    let mut polls = Loop::start(&engine);
    assert_eq!(polls.sleeping().await, INTERVAL);

    store.delete(KEY);
    for poll in 1..=12 {
        assert_eq!(polls.poll().await, INTERVAL, "empty poll {poll}");
        assert_eq!(catalogued(&engine), [KEY], "the catalog is kept");
    }
    assert_eq!(engine.consecutive_empty_polls.load(Ordering::SeqCst), 12);

    // A LIST that fails is a failure: 2×, 4×, 8×, then 16× the interval.
    store.fail_lists.store(true, Ordering::SeqCst);
    for factor in [2, 4, 8, 16, 16] {
        assert_eq!(polls.poll().await, INTERVAL * factor, "dated: {dated}");
        assert_eq!(catalogued(&engine), [KEY]);
    }
    // The first poll that lists ends the back-off, though it finds nothing.
    store.fail_lists.store(false, Ordering::SeqCst);
    assert_eq!(polls.poll().await, INTERVAL);
    assert_eq!(catalogued(&engine), [KEY]);

    store.put(LATE_KEY, std::fs::read(LATE_FIXTURE).unwrap());
    assert_eq!(polls.poll().await, INTERVAL);
    assert_eq!(catalogued(&engine), [LATE_KEY], "the next poll has it");
    assert_eq!(engine.consecutive_empty_polls.load(Ordering::SeqCst), 0);
    polls.stop().await;
}

/// #1584: a listing with no file in it is no failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_listing_keeps_the_interval_and_a_late_frame_is_polled_next() {
    empty_then_late(false).await;
}

/// #1584, on a dated `prefix_pattern` source, whose failed prefix LISTs do
/// not fail the scan: a scan that catalogued nothing because one failed
/// still backs off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_dated_listing_keeps_the_interval_and_a_failed_one_backs_off() {
    empty_then_late(true).await;
}

/// #1584: a listing whose only file fails its header read found the source
/// but could not read it. That poll is a failure and backs off, and the
/// first poll that reads the file catalogues it, at the interval again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_whose_reads_fail_still_backs_off() {
    for dated in [false, true] {
        let store = FlakyStore::with_object(std::fs::read(FIXTURE).unwrap());
        let engine = engine(&store, dated);
        let mut polls = Loop::start(&engine);
        assert_eq!(polls.sleeping().await, INTERVAL);

        store.delete(KEY);
        store.put(LATE_KEY, std::fs::read(LATE_FIXTURE).unwrap());
        store.fail_ranges.store(EVERY_READ, Ordering::SeqCst);
        for factor in [2, 4] {
            assert_eq!(polls.poll().await, INTERVAL * factor, "dated: {dated}");
            assert_eq!(catalogued(&engine), [KEY], "the catalog is kept");
        }
        assert_eq!(engine.consecutive_empty_polls.load(Ordering::SeqCst), 0);

        store.fail_ranges.store(0, Ordering::SeqCst);
        assert_eq!(polls.poll().await, INTERVAL);
        assert_eq!(catalogued(&engine), [LATE_KEY]);
        polls.stop().await;
    }
}

/// The back-off is unchanged: 2×, 4×, 8×, then 16× the interval.
#[test]
fn failed_polls_back_off_to_sixteen_intervals() {
    let delays: Vec<Duration> = (0..=6)
        .map(|failures| poll_delay(INTERVAL, failures))
        .collect();
    assert_eq!(
        delays,
        [1, 2, 4, 8, 16, 16, 16].map(|factor| INTERVAL * factor)
    );
}

/// #1584: a run of empty polls, now at the interval, logs on the polls a
/// run of failed ones makes, as often as the backed-off empty polls did,
/// and its tenth line, the first ERROR, comes as late into the run.
#[test]
fn a_run_of_empty_polls_logs_on_the_polls_a_backed_off_run_makes() {
    // The intervals after its first at which a failing run polls.
    let mut backed_off = Vec::new();
    let mut at = 0;
    for failures in 1..=POLL_LINES_BEFORE_ERROR + 2 {
        backed_off.push(at);
        at += poll_delay(Duration::from_secs(1), failures).as_secs() as u32;
    }
    // At the interval, empty poll n comes n - 1 intervals after the first.
    let logged: Vec<(u32, u32)> = (1..=at)
        .filter_map(|n| empty_poll_line(n).map(|line| (n - 1, line)))
        .collect();
    let expected: Vec<(u32, u32)> = backed_off.into_iter().zip(1..).collect();
    assert_eq!(logged, expected);
    assert_eq!(
        empty_poll_line(111),
        Some(POLL_LINES_BEFORE_ERROR),
        "the first ERROR"
    );
}

/// #1613: a dated prefix over the listing ceiling keeps the frame the
/// catalog held below it, and the other prefix's new one is added.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_prefix_keeps_its_frames() {
    let id = "refused-prefix";
    let _ceiling = ds_storage::test_util::listing_ceiling(id, 2, u64::MAX);
    let day = |back: i64| {
        let day = Utc::now() - chrono::Duration::days(back);
        day.format("%Y%m%d").to_string()
    };
    let (yesterday, today) = (day(1), day(0));
    let store = FlakyStore::with_object(std::fs::read(FIXTURE).unwrap());
    store.delete(KEY);
    let held = format!("{yesterday}/radar_20260324T2315Z.tif");
    let new = format!("{today}/radar_20260324T2320Z.tif");
    store.put(&held, std::fs::read(FIXTURE).unwrap());
    let config: GeoTiffConfig = serde_json::from_value(serde_json::json!({
        "filename_template": "radar_%Y%m%dT%H%MZ.tif",
        "parameter": "reflectivity",
        "unit": "dBZ",
        "tile_cache_mb": 0,
    }))
    .unwrap();
    let remote = DataStore::remote(store.clone(), id);
    let mut engine =
        GeoTiffEngine::remote_for_test(id, &config, remote.clone(), &yesterday).unwrap();
    engine.store_mode = StoreMode::RemoteDynamic {
        store: remote,
        prefix_pattern: "%Y%m%d/".to_string(),
        scan_days: 2,
        time_window: None,
    };
    engine.poll_once();
    assert_eq!(catalogued(&engine), [held.as_str()]);

    store.put(&format!("{yesterday}/a.txt"), b"x".to_vec());
    store.put(&format!("{yesterday}/b.txt"), b"x".to_vec());
    store.put(&new, std::fs::read(LATE_FIXTURE).unwrap());
    engine.poll_once();
    assert_eq!(catalogued(&engine), [held, new]);
}
