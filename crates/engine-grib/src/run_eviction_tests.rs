//! `max_runs` while a run publishes (#1562): the newest run is kept on top
//! of the newest `max_runs` runs that have finished, so its first steps add
//! to the horizon instead of replacing the run that covers it, until no
//! scan has seen a new index of it for [`PUBLISHING_GRACE`], by the
//! engine's own clock. A quiet poll reads no index of a run `max_runs`
//! does not keep (#1567).
//!
//! The source is laid out as a remote one is, a `YYYYMMDD/HH/` folder per
//! run, and scanned as remote run prefixes are; each file's modification
//! time is set as the store would report it.

use super::*;
use crate::publication::PUBLISHING_GRACE;
use crate::test_support::store::{mirror, poll_reads, TestStore};
use crate::test_support::{message, TestSource};
use ds_core::map_engine::default_request_time;

fn t(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

/// The three runs the issue saw, as ECMWF publishes them: 12Z to +48 h,
/// 18Z to +24 h, 00Z to +48 h, every 6 h, each `TMP` a constant field.
const R12: &str = "2026040512";
const R18: &str = "2026040518";
const R00: &str = "2026040600";

fn reference(run: &str) -> DateTime<Utc> {
    let date = chrono::NaiveDateTime::parse_from_str(&format!("{run}00"), "%Y%m%d%H%M").unwrap();
    date.and_utc()
}

/// Each run's own temperature, in °C as the engine serves it.
fn celsius(run: &str) -> f64 {
    match run {
        R12 => 12.0,
        R18 => 18.0,
        _ => 0.0,
    }
}

struct Runs {
    source: TestSource,
    engine: GribEngine,
    /// How far the store's clock is ahead of the engine's.
    skew: chrono::Duration,
}

impl Runs {
    fn new(max_runs: usize) -> Self {
        Self::with(max_runs, None)
    }

    /// `run_hours`: the run hours scanned, `[0, 6, 12, 18]` unless set.
    fn with(max_runs: usize, run_hours: Option<Vec<u32>>) -> Self {
        Self::configured(|config| {
            config.max_runs = Some(max_runs);
            config.run_hours = run_hours;
        })
    }

    /// `max_runs` runs kept, 00Z expected to have the steps `schedule`.
    fn expecting(max_runs: usize, schedule: &str) -> Self {
        Self::configured(|config| {
            config.max_runs = Some(max_runs);
            config.expected_steps = Some([("00".to_owned(), schedule.to_owned())].into());
        })
    }

    fn configured(change: impl FnOnce(&mut GribConfig)) -> Self {
        let source = TestSource::new();
        let mut config = source.config();
        change(&mut config);
        // Built over the empty directory, then scanned by run prefix.
        let mut engine = GribEngine::new("publishing", &config).unwrap();
        Arc::get_mut(&mut engine.source).unwrap().scan_mode = ScanMode::Remote {
            prefix_pattern: "%Y%m%d/{run}/".into(),
        };
        Self {
            source,
            engine,
            skew: chrono::Duration::zero(),
        }
    }

    /// Publish step `step` of `run` (`YYYYMMDDHH`) at `written`, by the
    /// engine's clock.
    fn publish(&self, run: &str, step: u32, written: DateTime<Utc>) {
        let folder = format!("{}/{}", &run[..8], &run[8..]);
        std::fs::create_dir_all(self.source.dir.join(&folder)).unwrap();
        let name = format!("{folder}/f{step:03}");
        let kelvin = (celsius(run) + 273.15) as f32;
        self.source.write_run(
            &name,
            run,
            &[(
                "TMP",
                "2 m above ground",
                &format!("{step} hour fcst"),
                message(0, kelvin, [0; 4], 103, 2),
            )],
        );
        for extension in ["idx", "grib2"] {
            let path = self.source.dir.join(format!("{name}.{extension}"));
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified((written + self.skew).into())
                .unwrap();
        }
    }

    /// Publish `run`'s steps `first..=last` every 6 h, one a minute from
    /// `from`.
    fn publish_run(&self, run: &str, first: u32, last: u32, from: DateTime<Utc>) {
        for (i, step) in (first..=last).step_by(6).enumerate() {
            self.publish(run, step, from + minutes(i as i64));
        }
    }

    /// 12Z and 18Z, published long before the scans.
    fn finished_runs(&self) {
        self.publish_run(R12, 0, 48, t("2026-04-05T19:00:00Z"));
        self.publish_run(R18, 0, 24, t("2026-04-06T01:00:00Z"));
    }

    fn scan(&self, now: DateTime<Utc>) {
        self.engine.scan_at(now).unwrap();
    }

    /// Serve the source from a bucket that counts its LISTs and index
    /// GETs, holding the files published so far; [`mirror`] copies later
    /// ones.
    fn counted(&mut self) -> Arc<TestStore> {
        let store = Arc::new(TestStore::default());
        mirror(&self.source.dir, &store);
        Arc::get_mut(&mut self.engine.source).unwrap().store =
            ds_storage::DataStore::new(store.clone());
        store
    }

    /// The next scan lists every run prefix, as the hourly re-list does.
    fn relist_all(&self) {
        *self.engine.source.last_full_scan.lock().unwrap() = None;
    }

    fn runs(&self) -> Vec<DateTime<Utc>> {
        self.engine.catalog().runs.keys().copied().collect()
    }

    /// The one value of a map at `time`, its run resolved as the API
    /// layers resolve it.
    fn map(&self, time: DateTime<Utc>) -> Result<(DateTime<Utc>, f64), DataServerError> {
        let run = self.engine.resolve_reference_time(Some(time), None);
        let tile = self.engine.get_raster_tile(
            [0.0, 0.0, 1.0, 1.0],
            1,
            1,
            Some(time),
            &OutputCrs::Wgs84,
            None,
            None,
            run,
        )?;
        let value = tile.values.value_at(0).unwrap();
        Ok((run.unwrap(), (value * 100.0).round() / 100.0))
    }

    /// The EDR position series: its times and `TMP` values.
    fn position(
        &self,
        datetime: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> (Vec<DateTime<Utc>>, Vec<Option<f64>>) {
        let CoverageResponse::Single(result) = self
            .engine
            .query_position(
                "POINT(0.5 0.5)",
                datetime.map(|t| (t, t)),
                None,
                None,
                reference_time,
            )
            .unwrap()
        else {
            panic!("expected one series")
        };
        let DomainDescription::PointSeries { t, .. } = result.domain else {
            panic!("expected a point series")
        };
        let values = result.ranges["TMP"]
            .values
            .iter()
            .map(|v| v.map(|v| (v * 100.0).round() / 100.0))
            .collect();
        (t, values)
    }
}

/// With `max_runs = 2`, the 12Z run stays while the 00Z run publishes, and
/// every API answers from the three runs alike; it goes once no scan has
/// seen a new 00Z index for the grace, with no new index to say so.
#[test]
fn the_oldest_finished_run_stays_until_the_newest_has_published() {
    let runs = Runs::new(2);
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    assert_eq!(runs.runs(), [reference(R12), reference(R18)]);

    // The 00Z run's analysis.
    runs.publish(R00, 0, t("2026-04-06T07:41:00Z"));
    runs.scan(t("2026-04-06T07:42:00Z"));
    let three = [reference(R12), reference(R18), reference(R00)];
    assert_eq!(runs.runs(), three, "12Z is kept while 00Z publishes");

    // Instances, the map axes and defaults, and EDR agree on them.
    let engine = &runs.engine;
    let instances: Vec<_> = engine
        .get_instances()
        .iter()
        .map(|r| r.reference_time)
        .collect();
    assert_eq!(instances, three);
    assert_eq!(engine.instance_reference_times(), three);
    assert_eq!(engine.latest_reference_time(), Some(reference(R00)));
    let info = engine.raster_info_shared();
    assert_eq!(info.reference_times, three);
    let horizon = reference(R12) + chrono::Duration::hours(48);
    assert_eq!(info.times.last(), Some(&horizon));
    assert_eq!(default_request_time(engine, &info, None), Some(horizon));
    assert_eq!(
        engine.run_times(None, reference(R12)).map(|t| t.len()),
        Some(9)
    );
    // Past 18Z's last step only 12Z covers: maps and EDR read it there.
    assert_eq!(runs.map(horizon).unwrap(), (reference(R12), celsius(R12)));
    assert_eq!(
        runs.position(Some(horizon), None),
        (vec![horizon], vec![Some(celsius(R12))])
    );
    assert_eq!(
        runs.position(Some(horizon), Some(reference(R12))),
        (vec![horizon], vec![Some(celsius(R12))])
    );
    // At 00Z's analysis the newest run draws; without a datetime EDR reads
    // the latest run, 00Z, as before.
    assert_eq!(
        runs.map(reference(R00)).unwrap(),
        (reference(R00), celsius(R00))
    );
    assert_eq!(
        runs.position(None, None),
        (vec![reference(R00)], vec![Some(celsius(R00))])
    );

    // The rest of 00Z, one step a minute, seen by the 07:55 scan; then a
    // scan inside the grace.
    runs.publish_run(R00, 6, 48, t("2026-04-06T07:43:00Z"));
    let last_seen = t("2026-04-06T07:55:00Z");
    runs.scan(last_seen);
    assert_eq!(runs.runs(), three);
    runs.scan(last_seen + PUBLISHING_GRACE - chrono::Duration::seconds(1));
    assert_eq!(runs.runs(), three, "still inside the grace");

    // The grace has passed: 12Z goes, with no new index.
    runs.scan(last_seen + PUBLISHING_GRACE);
    let two = [reference(R18), reference(R00)];
    assert_eq!(runs.runs(), two);
    assert_eq!(runs.engine.instance_reference_times(), two);
    let info = runs.engine.raster_info_shared();
    assert_eq!(info.reference_times, two);
    let horizon = reference(R00) + chrono::Duration::hours(48);
    assert_eq!(
        default_request_time(&runs.engine, &info, None),
        Some(horizon)
    );
    assert_eq!(runs.map(horizon).unwrap(), (reference(R00), celsius(R00)));
}

/// A store whose clock is three hours ahead changes nothing: its times only
/// tell a rewritten file, and the grace runs on the engine's clock.
#[test]
fn a_store_clock_ahead_does_not_extend_the_grace() {
    let mut runs = Runs::new(2);
    runs.skew = chrono::Duration::hours(3);
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish(R00, 0, t("2026-04-06T07:41:00Z"));
    let seen = t("2026-04-06T07:42:00Z");
    runs.scan(seen);
    assert_eq!(runs.runs().len(), 3);
    runs.scan(seen + PUBLISHING_GRACE - chrono::Duration::seconds(1));
    assert_eq!(runs.runs().len(), 3);
    runs.scan(seen + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}

/// A run whose publication stops keeps the extra run only for the grace.
#[test]
fn a_run_that_stops_publishing_keeps_the_extra_run_only_for_the_grace() {
    let runs = Runs::new(2);
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish(R00, 0, t("2026-04-06T07:41:00Z"));
    runs.publish(R00, 6, t("2026-04-06T07:41:00Z"));
    let seen = t("2026-04-06T07:42:00Z");
    runs.scan(seen);
    assert_eq!(runs.runs().len(), 3);

    // No more 00Z files, and a listing that finds none meanwhile: the
    // grace neither restarts nor ends.
    let folder = runs.source.dir.join("20260406");
    let away = runs.source.dir.join("20260406-away");
    std::fs::rename(&folder, &away).unwrap();
    runs.scan(seen + minutes(20));
    std::fs::rename(&away, &folder).unwrap();
    assert_eq!(runs.runs().len(), 3);
    runs.scan(seen + PUBLISHING_GRACE - chrono::Duration::seconds(1));
    assert_eq!(runs.runs().len(), 3);

    runs.scan(seen + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
    let times = runs.engine.run_times(None, reference(R00)).unwrap();
    assert_eq!(times.len(), 2, "the stalled run serves what it has");
}

/// An index that cannot be read is new once: listings that miss it in
/// between, its folder gone or the scan listing nothing, do not make it
/// new again and restart the grace.
#[test]
fn an_unreadable_index_does_not_restart_the_grace() {
    let runs = Runs::new(2);
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish(R00, 0, t("2026-04-06T07:41:00Z"));
    std::fs::write(runs.source.dir.join("20260406/00/bad.idx"), "invalid index").unwrap();
    let seen = t("2026-04-06T07:42:00Z");
    runs.scan(seen);
    assert_eq!(runs.runs().len(), 3);

    let folder = runs.source.dir.join("20260406");
    let away = runs.source.dir.join("20260406-away");
    for (i, at) in [10, 20, 29].into_iter().enumerate() {
        let hidden = i % 2 == 0;
        if hidden {
            std::fs::rename(&folder, &away).unwrap();
        }
        runs.scan(seen + minutes(at));
        if hidden {
            std::fs::rename(&away, &folder).unwrap();
        }
        assert_eq!(runs.runs().len(), 3, "{at} min");
    }
    runs.scan(seen + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}

/// Once the newest run has finished, an index of it rewritten, or a stalled
/// run's late step, does not make it publish again: the hourly re-list
/// does not read back the run already evicted.
#[test]
fn a_finished_run_rewritten_does_not_bring_back_the_evicted_run() {
    let runs = Runs::new(2);
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish_run(R00, 0, 42, t("2026-04-06T07:41:00Z"));
    let seen = t("2026-04-06T07:50:00Z");
    runs.scan(seen);
    runs.scan(seen + PUBLISHING_GRACE);
    let two = [reference(R18), reference(R00)];
    assert_eq!(runs.runs(), two);

    // Its analysis written again, and its last step, late.
    let later = seen + PUBLISHING_GRACE + minutes(5);
    runs.publish(R00, 0, later - minutes(1));
    runs.publish(R00, 48, later - minutes(1));
    runs.relist_all();
    runs.scan(later);
    assert_eq!(runs.runs(), two, "12Z is not read back");
    assert_eq!(
        runs.engine.run_times(None, reference(R00)).unwrap().len(),
        9
    );
    // Nor by the next re-list, within the grace of the rewrite.
    runs.relist_all();
    runs.scan(later + minutes(1));
    assert_eq!(runs.runs(), two, "12Z is not read back later");
    let known = runs.engine.source.known_indexes.lock().unwrap();
    assert!(
        !known.keys().any(|path| path.starts_with("20260405/12")),
        "{known:?}"
    );
}

/// In one directory every run's files are listed together: an older run's
/// file written again does not make the newest run publish, nor keep the
/// older run on top of `max_runs`.
#[test]
fn an_older_runs_file_written_again_keeps_no_extra_run() {
    let source = TestSource::new();
    let rewrite = |run: &str, written: Option<DateTime<Utc>>| {
        let name = format!("r{run}");
        let record = (
            "TMP",
            "2 m above ground",
            "anl",
            message(0, 280.0, [0; 4], 103, 2),
        );
        source.write_run(&name, run, &[record]);
        for extension in written.map_or(&[][..], |_| &["idx", "grib2"][..]) {
            std::fs::File::options()
                .write(true)
                .open(source.dir.join(format!("{name}.{extension}")))
                .unwrap()
                .set_modified(written.unwrap().into())
                .unwrap();
        }
    };
    rewrite("2026040606", None);
    rewrite("2026040607", None);
    let mut config = source.config();
    config.max_runs = Some(1);
    // A restart: 07Z might still publish.
    let engine = GribEngine::new("one-directory", &config).unwrap();
    let start = Utc::now();
    let runs = |engine: &GribEngine| engine.catalog().runs.keys().copied().collect::<Vec<_>>();
    let both = [reference("2026040606"), reference("2026040607")];
    assert_eq!(runs(&engine), both);

    // A sync writes the 06Z file again while 07Z publishes: not 07Z's.
    rewrite("2026040606", Some(start + minutes(19)));
    engine.scan_at(start + minutes(20)).unwrap();
    assert_eq!(runs(&engine), both);
    engine.scan_at(start + PUBLISHING_GRACE).unwrap();
    assert_eq!(runs(&engine), [reference("2026040607")]);

    // And again once 07Z has finished.
    let rewritten = start + PUBLISHING_GRACE + minutes(1);
    rewrite("2026040606", Some(rewritten));
    engine.scan_at(rewritten + minutes(1)).unwrap();
    assert_eq!(runs(&engine), [reference("2026040607")]);
}

/// Hourly runs published back to back, each starting before the one below
/// it has finished: `max_runs + 1` runs throughout, the one kept on top
/// always the newest, the other the run just below it.
#[test]
fn back_to_back_runs_keep_the_run_just_below_the_newest() {
    let runs = Runs::with(1, Some((0..24).collect()));
    let hour = |h: u32| format!("20260406{h:02}");
    runs.publish_run(&hour(5), 0, 12, t("2026-04-06T05:40:00Z"));
    runs.scan(t("2026-04-06T05:45:00Z"));
    runs.scan(t("2026-04-06T06:20:00Z"));
    assert_eq!(runs.runs(), [reference(&hour(5))]);

    for h in 6..=8 {
        let start = reference(&hour(h)) + minutes(40);
        runs.publish(&hour(h), 0, start);
        runs.scan(start + minutes(1));
        assert_eq!(
            runs.runs(),
            [reference(&hour(h - 1)), reference(&hour(h))],
            "{h}Z publishes"
        );
        // Its other steps, and the next run's analysis within the grace.
        runs.publish_run(&hour(h), 6, 12, start + minutes(10));
        runs.scan(start + minutes(15));
        assert_eq!(runs.runs().len(), 2);
    }
    // The last one finishes.
    runs.scan(reference(&hour(8)) + minutes(55) + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(&hour(8))]);
}

/// A restart cannot tell whether the newest run still publishes: it lists
/// one more run and keeps it for the grace.
#[test]
fn a_restart_lists_one_more_run_and_keeps_it_for_the_grace() {
    // While 00Z publishes: the run it replaces is found too.
    let runs = Runs::new(2);
    runs.finished_runs();
    runs.publish_run(R00, 0, 12, t("2026-04-06T07:41:00Z"));
    let restart = t("2026-04-06T07:45:00Z");
    runs.scan(restart);
    let three = [reference(R12), reference(R18), reference(R00)];
    assert_eq!(runs.runs(), three);
    runs.publish_run(R00, 18, 48, t("2026-04-06T07:46:00Z"));
    let seen = t("2026-04-06T07:55:00Z");
    runs.scan(seen);
    runs.scan(seen + PUBLISHING_GRACE - chrono::Duration::seconds(1));
    assert_eq!(runs.runs(), three);
    runs.scan(seen + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);

    // Long after: the extra run is kept for the grace from the restart.
    let runs = Runs::new(2);
    runs.finished_runs();
    runs.publish_run(R00, 0, 48, t("2026-04-06T07:41:00Z"));
    let restart = t("2026-04-06T12:00:00Z");
    runs.scan(restart);
    assert_eq!(runs.runs(), three);
    runs.scan(restart + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}

/// A run whose indexes a throttling bucket leaves unread stays publishing
/// while they wait, however long past the grace the throttle lasts (#1530:
/// on 2026-11-22 it lasted 40 minutes): the extra run stays until they are
/// read, and goes the grace after the last scan that listed one unread.
#[test]
fn indexes_a_throttle_left_unread_keep_the_newest_run_publishing() {
    let mut runs = Runs::new(2);
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish_run(R00, 0, 48, t("2026-04-06T07:41:00Z"));

    // The same files, now in a bucket that refuses one of 00Z's indexes.
    let bucket = ds_storage::test_util::ThrottledBucket::new("s3.test/forecasts");
    let store = Arc::new(TestStore {
        bucket: Some(bucket.clone()),
        ..Default::default()
    });
    mirror(&runs.source.dir, &store);
    let refused = "20260406/00/f006.idx";
    store.reads.lock().unwrap().throttled.insert(refused.into());
    let reads: Arc<dyn ds_storage::object_store::ObjectStore> = store.clone();
    Arc::get_mut(&mut runs.engine.source).unwrap().store = bucket.store(reads);

    let three = [reference(R12), reference(R18), reference(R00)];
    let seen = t("2026-04-06T07:42:00Z");
    runs.scan(seen);
    assert_eq!(runs.runs(), three);
    for at in [
        PUBLISHING_GRACE + minutes(1),
        PUBLISHING_GRACE + minutes(15),
    ] {
        runs.scan(seen + at);
        assert_eq!(runs.runs(), three, "{at}: the index is still to come");
    }
    assert!(!runs
        .engine
        .source
        .known_indexes
        .lock()
        .unwrap()
        .contains_key(refused));

    bucket.quiet();
    store.reads.lock().unwrap().throttled.clear();
    let last_unread = seen + PUBLISHING_GRACE + minutes(15);
    runs.scan(last_unread + minutes(5));
    assert!(runs
        .engine
        .source
        .known_indexes
        .lock()
        .unwrap()
        .contains_key(refused));
    assert_eq!(
        runs.runs(),
        three,
        "the grace runs from its last unread listing"
    );
    runs.scan(last_unread + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}

/// After a restart, a poll with no new data lists the kept runs' prefixes,
/// and the newer ones still empty, and reads no index (#1567): the runs the
/// first scan settled count toward the scan budget, so no poll walks back
/// through the older runs of the window, reading and evicting one a poll.
#[test]
fn quiet_polls_after_a_restart_list_only_the_kept_runs() {
    let mut runs = Runs::new(2);
    for run in ["2026040500", "2026040506", R12, R18, R00] {
        runs.publish_run(run, 0, 24, reference(run) + chrono::Duration::hours(7));
    }
    let store = runs.counted();
    // The window's prefixes from 04-06 12Z down: 12Z and 06Z hold nothing.
    let listed = |runs: &[&str]| {
        ["20260406/12", "20260406/06"]
            .iter()
            .chain(runs)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    let none = Vec::<String>::new;

    let restart = t("2026-04-06T12:00:00Z");
    runs.scan(restart);
    let three = [reference(R12), reference(R18), reference(R00)];
    assert_eq!(runs.runs(), three);
    let (lists, gets) = poll_reads(&store);
    assert_eq!(
        lists,
        listed(&["20260406/00", "20260405/18", "20260405/12"])
    );
    assert_eq!(gets.len(), 15, "three runs of five steps");

    for at in [10, 20, 29] {
        runs.scan(restart + minutes(at));
        assert_eq!(runs.runs(), three, "{at} min");
        let reads = poll_reads(&store);
        assert_eq!(reads, (listed(&["20260406/00"]), none()), "{at} min");
    }
    // The grace has passed: 12Z goes, and no poll reads it back.
    let two = [reference(R18), reference(R00)];
    for at in [30, 40, 50] {
        runs.scan(restart + minutes(at));
        assert_eq!(runs.runs(), two, "{at} min");
        let reads = poll_reads(&store);
        assert_eq!(reads, (listed(&["20260406/00"]), none()), "{at} min");
    }
    // Nor the hourly re-list, which lists the kept runs.
    runs.relist_all();
    runs.scan(restart + minutes(60));
    assert_eq!(runs.runs(), two);
    let reads = poll_reads(&store);
    assert_eq!(reads, (listed(&["20260406/00", "20260405/18"]), none()));

    // A new run: its indexes are read, its prefix listed with the run
    // below it, which then settles; while it publishes, the polls list it
    // alone, the settled runs counted.
    let r06 = "2026040606";
    runs.publish_run(r06, 0, 24, restart + minutes(61));
    mirror(&runs.source.dir, &store);
    let published = restart + minutes(70);
    runs.scan(published);
    let three = [reference(R18), reference(R00), reference(r06)];
    assert_eq!(runs.runs(), three);
    let (lists, gets) = poll_reads(&store);
    assert_eq!(lists, listed(&["20260406/00"]));
    assert_eq!(gets.len(), 5, "{gets:?}");
    assert!(gets.iter().all(|path| path.starts_with("20260406/06/")));
    runs.scan(published + minutes(10));
    assert_eq!(runs.runs(), three);
    assert_eq!(poll_reads(&store), (listed(&[]), none()));
    runs.scan(published + PUBLISHING_GRACE);
    assert_eq!(runs.runs(), [reference(R00), reference(r06)]);
    assert_eq!(poll_reads(&store), (listed(&[]), none()));
}

/// A directory holding more runs than `max_runs` reads none of them again
/// on a quiet poll (#1567): an evicted run's index listed unchanged is not
/// read, inside the grace or after it. One written again is read again, so
/// a sync that reuses its file name for a newer run is seen.
#[test]
fn a_directory_of_more_runs_than_max_runs_reads_no_index_on_a_quiet_poll() {
    let source = TestSource::new();
    let mut config = source.config();
    config.max_runs = Some(1);
    let mut engine = GribEngine::new("one-directory", &config).unwrap();
    let store = Arc::new(TestStore::default());
    Arc::get_mut(&mut engine.source).unwrap().store = ds_storage::DataStore::new(store.clone());
    let write = |name: &str, run: &str| {
        let record = (
            "TMP",
            "2 m above ground",
            "anl",
            message(0, 280.0, [0; 4], 103, 2),
        );
        source.write_run(name, run, &[record]);
        mirror(&source.dir, &store);
    };
    for run in ["2026040606", "2026040607", "2026040608"] {
        write(&format!("r{run}"), run);
    }
    let runs = || engine.catalog().runs.keys().copied().collect::<Vec<_>>();
    let gets = || poll_reads(&store).1;

    let start = t("2026-04-06T09:00:00Z");
    engine.scan_at(start).unwrap();
    assert_eq!(runs(), [reference("2026040607"), reference("2026040608")]);
    assert_eq!(gets().len(), 3);
    engine.scan_at(start + minutes(10)).unwrap();
    assert_eq!(gets(), Vec::<String>::new(), "06Z is not read again");
    engine.scan_at(start + PUBLISHING_GRACE).unwrap();
    assert_eq!(runs(), [reference("2026040608")]);
    assert_eq!(gets(), Vec::<String>::new());
    engine
        .scan_at(start + PUBLISHING_GRACE + minutes(10))
        .unwrap();
    assert_eq!(gets(), Vec::<String>::new(), "nor 07Z");

    // A sync writes the newer 09Z run under 06Z's file name.
    write("r2026040606", "2026040609");
    let rewritten = start + PUBLISHING_GRACE + minutes(20);
    engine.scan_at(rewritten).unwrap();
    assert_eq!(gets(), ["r2026040606.idx"]);
    assert_eq!(runs(), [reference("2026040608"), reference("2026040609")]);
    engine.scan_at(rewritten + minutes(10)).unwrap();
    assert_eq!(gets(), Vec::<String>::new());
}

/// The WARN lines about expected steps logged while `scan` runs.
fn missing_step_warnings(scan: impl FnOnce()) -> Vec<String> {
    let ((), lines) = crate::test_support::log::capture(tracing::Level::WARN, scan);
    lines
        .iter()
        .filter_map(|line| line["message"].as_str())
        .filter(|message| message.contains("expected_steps"))
        .map(str::to_owned)
        .collect()
}

/// With `expected_steps`, the run the newest replaces goes on the scan that
/// reads the last expected step, not a grace later (#1569), and the run
/// stays finished.
#[test]
fn a_run_with_every_expected_step_has_finished_at_once() {
    let runs = Runs::expecting(2, "0/24/6,36/48/12");
    let warnings = missing_step_warnings(|| {
        runs.finished_runs();
        runs.scan(t("2026-04-06T07:30:00Z"));
        runs.publish_run(R00, 0, 36, t("2026-04-06T07:41:00Z"));
        runs.scan(t("2026-04-06T07:50:00Z"));
        let three = [reference(R12), reference(R18), reference(R00)];
        assert_eq!(runs.runs(), three, "48 h is still to come");

        // 42 h, which the schedule does not name, stays unpublished.
        runs.publish(R00, 48, t("2026-04-06T07:54:00Z"));
        runs.scan(t("2026-04-06T07:55:00Z"));
        let two = [reference(R18), reference(R00)];
        assert_eq!(runs.runs(), two, "every expected step is read");
        // What the catalog snapshot keeps for a restart (#1603).
        let finished = runs.engine.source.publication.lock().unwrap();
        assert_eq!(finished.finished_run(), Some(reference(R00)));
        drop(finished);

        // A late file is still served, and keeps no run on top again.
        runs.publish(R00, 42, t("2026-04-06T07:56:00Z"));
        runs.relist_all();
        runs.scan(t("2026-04-06T08:00:00Z"));
        assert_eq!(runs.runs(), two);
        let times = runs.engine.run_times(None, reference(R00)).unwrap();
        assert_eq!(times.len(), 9);
        runs.scan(t("2026-04-06T09:00:00Z"));
    });
    assert_eq!(warnings, Vec::<String>::new());
}

/// A schedule the run never meets falls back to the grace, and one WARN
/// names the steps it lacks (#1569).
#[test]
fn a_schedule_the_run_does_not_meet_falls_back_to_the_grace() {
    let runs = Runs::expecting(2, "0/60/6");
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish_run(R00, 0, 48, t("2026-04-06T07:41:00Z"));
    let seen = t("2026-04-06T07:55:00Z");
    let warnings = missing_step_warnings(|| {
        runs.scan(seen);
        runs.scan(seen + PUBLISHING_GRACE - chrono::Duration::seconds(1));
        assert_eq!(runs.runs().len(), 3);
    });
    assert_eq!(warnings, Vec::<String>::new());
    let warnings = missing_step_warnings(|| {
        runs.scan(seen + PUBLISHING_GRACE);
        assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
        runs.scan(seen + PUBLISHING_GRACE + minutes(5));
    });
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("2026-04-06T00:00:00Z")
            && warnings[0].contains("2 of its 11 expected_steps: 54 h, 60 h"),
        "{warnings:?}"
    );
}

/// An index a throttle left unread holds the run open though every expected
/// step has been read, as it does the grace (#1530).
#[test]
fn an_index_a_throttle_left_unread_holds_a_complete_run_open() {
    let mut runs = Runs::expecting(2, "0/36/6");
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish_run(R00, 0, 42, t("2026-04-06T07:41:00Z"));
    let bucket = ds_storage::test_util::ThrottledBucket::new("s3.test/forecasts");
    let store = Arc::new(TestStore {
        bucket: Some(bucket.clone()),
        ..Default::default()
    });
    mirror(&runs.source.dir, &store);
    let refused = "20260406/00/f042.idx";
    store.reads.lock().unwrap().throttled.insert(refused.into());
    let reads: Arc<dyn ds_storage::object_store::ObjectStore> = store.clone();
    Arc::get_mut(&mut runs.engine.source).unwrap().store = bucket.store(reads);

    runs.scan(t("2026-04-06T07:55:00Z"));
    assert_eq!(runs.runs().len(), 3, "42 h waits for the next poll");

    bucket.quiet();
    store.reads.lock().unwrap().throttled.clear();
    runs.scan(t("2026-04-06T08:00:00Z"));
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}

/// A run hour the schedule does not name keeps the grace, with no WARN.
#[test]
fn a_run_hour_without_expected_steps_keeps_the_grace() {
    let runs = Runs::expecting(1, "0/48/6");
    let warnings = missing_step_warnings(|| {
        runs.publish_run(R12, 0, 48, t("2026-04-05T19:00:00Z"));
        runs.scan(t("2026-04-05T20:00:00Z"));
        runs.publish_run(R18, 0, 24, t("2026-04-06T01:00:00Z"));
        let seen = t("2026-04-06T01:10:00Z");
        runs.scan(seen);
        assert_eq!(runs.runs(), [reference(R12), reference(R18)]);
        runs.scan(seen + PUBLISHING_GRACE);
        assert_eq!(runs.runs(), [reference(R18)]);
    });
    assert_eq!(warnings, Vec::<String>::new());
}

/// An expected step whose index was read counts though none of it is
/// served: its valid time is outside `time_window`, or the `parameters`
/// filter emptied it.
#[test]
fn an_expected_step_read_and_not_catalogued_counts() {
    // The window leaves out 00Z's steps to 6 h from the first scan of them.
    let runs = Runs::configured(|config| {
        config.max_runs = Some(2);
        config.expected_steps = Some([("00".to_owned(), "0/48/6".to_owned())].into());
        config.time_window = Some("P3D".into());
    });
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish_run(R00, 0, 48, t("2026-04-06T07:41:00Z"));
    runs.scan(t("2026-04-06T07:55:00Z"));
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
    let times = runs.engine.run_times(None, reference(R00)).unwrap();
    assert_eq!(times.len(), 7);

    // 0 h holds only a field the filter drops.
    let runs = Runs::configured(|config| {
        config.max_runs = Some(2);
        config.expected_steps = Some([("00".to_owned(), "0/48/6".to_owned())].into());
        config.parameters = Some(vec!["TMP".into()]);
    });
    runs.finished_runs();
    runs.scan(t("2026-04-06T07:30:00Z"));
    runs.publish_run(R00, 6, 48, t("2026-04-06T07:41:00Z"));
    runs.source.write_run(
        "20260406/00/f000",
        R00,
        &[(
            "RH",
            "2 m above ground",
            "anl",
            message(0, 50.0, [0; 4], 103, 2),
        )],
    );
    runs.scan(t("2026-04-06T07:55:00Z"));
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}

/// A run complete when the server starts is finished on the first scan: the
/// extra run that scan reads is not kept for the grace.
#[test]
fn a_start_after_a_complete_run_keeps_no_extra_run() {
    let runs = Runs::expecting(2, "0/48/6");
    runs.finished_runs();
    runs.publish_run(R00, 0, 48, t("2026-04-06T07:41:00Z"));
    runs.scan(t("2026-04-06T12:00:00Z"));
    assert_eq!(runs.runs(), [reference(R18), reference(R00)]);
}
