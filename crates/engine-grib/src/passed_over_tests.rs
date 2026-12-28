//! Index files a scan read and kept nothing of: every message dropped by
//! the `parameters` filter (#1604), or their step outside `time_window`.
//! Listed unchanged they are not read again, and a step without a kept
//! message is on no axis.

use super::*;
use crate::test_support::store::{mirror, poll_reads, TestStore};
use crate::test_support::{message, parameter_message, TestSource};

pub(super) const RUN: &str = "2026040500";

pub(super) fn at(hour: i64) -> DateTime<Utc> {
    "2026-04-05T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + chrono::Duration::hours(hour)
}

/// One folder of index files behind a store that counts its reads.
pub(super) struct Folder {
    pub(super) source: TestSource,
    pub(super) store: Arc<TestStore>,
    pub(super) engine: GribEngine,
}

impl Folder {
    pub(super) fn new(parameters: Option<&[&str]>, time_window: Option<&str>) -> Self {
        let source = TestSource::new();
        let mut config = source.config();
        config.parameters = parameters.map(|names| names.iter().map(|n| n.to_string()).collect());
        config.time_window = time_window.map(str::to_owned);
        let mut engine = GribEngine::new("passed-over", &config).unwrap();
        // A map of the last record HEADs its file for the length.
        let store = Arc::new(TestStore {
            allow_heads: true,
            ..Default::default()
        });
        Arc::get_mut(&mut engine.source).unwrap().store = ds_storage::DataStore::new(store.clone());
        Self {
            source,
            store,
            engine,
        }
    }

    /// Write `name` at `step` of [`RUN`], one message per parameter.
    fn write(&self, name: &str, step: u32, params: &[&str]) {
        self.write_run(name, RUN, step, params);
    }

    fn write_run(&self, name: &str, run: &str, step: u32, params: &[&str]) {
        let forecast = match step {
            0 => "anl".to_string(),
            step => format!("{step} hour fcst"),
        };
        let records: Vec<_> = params
            .iter()
            .map(|&param| {
                let field = message(0, 280.0, [0; 4], 103, 2);
                (param, "2 m above ground", forecast.as_str(), field)
            })
            .collect();
        self.source.write_run(name, run, &records);
        mirror(&self.source.dir, &self.store);
    }

    pub(super) fn remove(&self, name: &str) {
        use ds_storage::object_store::{path::Path, ObjectStoreExt};
        let file = format!("{name}.idx");
        std::fs::remove_file(self.source.dir.join(&file)).unwrap();
        crate::runtime::run_fetches(self.store.inner.delete(&Path::from(file))).unwrap();
    }

    /// The index files a scan at `now` read.
    pub(super) fn scan(&self, now: DateTime<Utc>) -> Vec<String> {
        self.engine.scan_at(now).unwrap();
        poll_reads(&self.store).1
    }

    pub(super) fn times(&self) -> Vec<DateTime<Utc>> {
        self.engine.raster_info().times.to_vec()
    }
}

const NONE: [&str; 0] = [];

/// #1604: `b.idx` holds nothing the filter keeps, in a step `a.idx` gives
/// data. It is read once, and again only when it was written again.
#[test]
fn an_index_the_filter_empties_is_read_once() {
    let folder = Folder::new(Some(&["TMP"]), None);
    folder.write("a", 0, &["TMP"]);
    folder.write("b", 0, &["DPT"]);
    assert_eq!(folder.scan(at(1)), ["a.idx", "b.idx"]);
    assert_eq!(folder.scan(at(2)), NONE);
    // A new file's scan rebuilds the catalog, and forgets neither.
    folder.write("c", 6, &["TMP"]);
    assert_eq!(folder.scan(at(3)), ["c.idx"]);
    assert_eq!(folder.scan(at(4)), NONE);

    // Written again, still empty, then with a message the filter keeps.
    folder.write("b", 0, &["DPT", "RH"]);
    assert_eq!(folder.scan(at(5)), ["b.idx"]);
    assert_eq!(folder.scan(at(6)), NONE);
    folder.write("b", 12, &["TMP"]);
    assert_eq!(folder.scan(at(7)), ["b.idx"]);
    assert_eq!(folder.times(), [at(0), at(6), at(12)]);
    assert_eq!(folder.scan(at(8)), NONE);
}

/// A file the store no longer lists is forgotten, whichever way it was
/// passed over; a failed listing forgets none.
#[test]
fn a_passed_over_index_is_forgotten_when_the_listing_lacks_it() {
    let mut folder = Folder::new(Some(&["TMP"]), Some("PT12H"));
    folder.write("in", 12, &["TMP"]);
    folder.write("empty", 0, &["DPT"]);
    folder.write("late", 48, &["TMP"]);
    folder.scan(at(0));
    let remembered = |folder: &Folder| folder.engine.source.passed_over.lock().unwrap().len();
    assert_eq!(remembered(&folder), 2);

    let down = Arc::new(TestStore {
        fail_lists: true,
        ..Default::default()
    });
    let source = Arc::get_mut(&mut folder.engine.source).unwrap();
    let up = std::mem::replace(&mut source.store, ds_storage::DataStore::new(down));
    folder.engine.scan_at(at(1)).unwrap();
    assert_eq!(remembered(&folder), 2);
    Arc::get_mut(&mut folder.engine.source).unwrap().store = up;
    assert_eq!(folder.scan(at(2)), NONE);

    folder.remove("empty");
    assert_eq!(folder.scan(at(3)), NONE);
    assert_eq!(remembered(&folder), 1);
    folder.remove("late");
    assert_eq!(folder.scan(at(4)), NONE);
    assert_eq!(remembered(&folder), 0);
    // Back again, as a new file.
    folder.write("empty", 0, &["DPT"]);
    assert_eq!(folder.scan(at(5)), ["empty.idx"]);
}

/// One below a prefix no scan lists any more goes after two days.
#[test]
fn a_passed_over_index_no_scan_lists_expires() {
    use ds_storage::object_store::path::Path;
    let mut files = passed_over::PassedOver::default();
    let version = (100, at(0));
    for (path, why) in [
        ("r00/f.idx", passed_over::Why::Filter),
        ("r06/f.idx", passed_over::Why::Window),
    ] {
        files.insert(path.into(), version, (at(0), Step::ZERO), why, at(0));
    }
    let generation = files.generation();
    let other = [Path::from("r12")];
    files.forget_unlisted(&other, ["r12/f.idx"].into_iter(), at(47));
    assert_eq!(files.len(), 2);
    assert_eq!(files.generation(), generation);
    // Listed: kept for two more days.
    assert!(files.skips("r06/f.idx", version, at(47), |_| false));
    files.forget_unlisted(&other, std::iter::empty(), at(48));
    assert_eq!((files.len(), files.contains("r06/f.idx")), (1, true));
    assert_ne!(files.generation(), generation, "the snapshot loses it");
    files.forget_unlisted(&other, std::iter::empty(), at(95));
    assert_eq!(files.len(), 0);
}

/// A step past the window's end is read once, then when it comes into the
/// window; one that has left it at the start is not read again.
#[test]
fn an_index_outside_the_time_window_is_read_when_its_step_enters_it() {
    let folder = Folder::new(None, Some("PT12H"));
    for step in [0, 6, 12, 18, 24] {
        folder.write(&format!("f{step:03}"), step, &["TMP"]);
    }
    assert_eq!(folder.scan(at(0)).len(), 5);
    assert_eq!(folder.times(), [at(0), at(6), at(12)]);
    assert_eq!(folder.scan(at(0)), NONE);
    // The analysis leaves; nothing enters yet.
    assert_eq!(folder.scan(at(5)), NONE);
    assert_eq!(folder.times(), [at(6), at(12)]);
    assert_eq!(folder.scan(at(6)), ["f018.idx"]);
    assert_eq!(folder.times(), [at(6), at(12), at(18)]);
    assert_eq!(folder.scan(at(6)), NONE);
    assert_eq!(folder.scan(at(12)), ["f024.idx"]);
    assert_eq!(folder.times(), [at(12), at(18), at(24)]);

    // A sync writes a newer run under the name of a file left behind.
    folder.write_run("f000", "2026040512", 0, &["TMP", "DPT"]);
    assert_eq!(folder.scan(at(12)), ["f000.idx"]);
    assert_eq!(folder.scan(at(12)), NONE);
    assert!(folder.engine.catalog().runs.contains_key(&at(12)));

    // Every step has left: still nothing to read.
    assert_eq!(folder.scan(at(48)), NONE);
    assert_eq!(folder.scan(at(49)), NONE);
    assert!(folder.engine.catalog().runs.is_empty());
}

/// Precipitation has no message at the analysis. With `parameters` naming
/// it alone, that step is on no axis, and the default map draws.
#[test]
fn a_step_the_filter_empties_is_advertised_nowhere() {
    let folder = Folder::new(Some(&["APCP"]), None);
    let write = |name: &str, run: &str, forecast: &str, param: &str| {
        let field = parameter_message(1, 8, 0x30, 4.0, [0; 4], 1, 0);
        folder
            .source
            .write_run(name, run, &[(param, "surface", forecast, field)]);
        mirror(&folder.source.dir, &folder.store);
    };
    write("a0", RUN, "anl", "TMP");
    write("a6", RUN, "0-6 hour acc fcst", "APCP");
    // A run just begun: its analysis alone.
    write("b0", "2026040506", "anl", "TMP");
    folder.scan(at(7));

    let engine = &folder.engine;
    let info = engine.raster_info();
    assert_eq!(info.times.to_vec(), [at(6)]);
    assert_eq!(info.reference_times.to_vec(), [at(0)]);
    assert_eq!(engine.run_times(None, at(0)).unwrap().to_vec(), [at(6)]);
    assert!(engine.run_times(None, at(6)).is_none());
    let instances: Vec<_> = engine
        .get_instances()
        .iter()
        .map(|run| (run.reference_time, run.valid_times.clone()))
        .collect();
    assert_eq!(instances, [(at(0), vec![at(6)])]);
    assert_eq!(engine.get_temporal_extent(), Some((at(6), at(6))));
    let parameter = "APCP_acc_6h";
    if let Some(times) = engine.parameter_times(parameter) {
        assert_eq!(times.to_vec(), [at(6)]);
    }

    for time in info.times.iter().copied().map(Some).chain([None]) {
        for parameter in [None, Some(parameter)] {
            let tile = engine
                .get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    time,
                    &OutputCrs::Wgs84,
                    parameter,
                    None,
                    None,
                )
                .unwrap_or_else(|e| panic!("{time:?} {parameter:?}: {e}"));
            assert_eq!(tile.values.value_at(0), Some(4.0));
        }
    }

    // The new run's first field brings it in.
    write("b6", "2026040506", "0-6 hour acc fcst", "APCP");
    assert_eq!(folder.scan(at(8)), ["b6.idx"]);
    assert_eq!(engine.raster_info().times.to_vec(), [at(6), at(12)]);
}

/// #1613: a folder that grows past the listing ceiling is refused, and the
/// engine keeps the steps it serves.
#[test]
fn a_refused_listing_keeps_the_catalog() {
    let id = "grib-refused";
    let _ceiling = ds_storage::test_util::listing_ceiling(id, 4, u64::MAX);
    let mut folder = Folder::new(None, None);
    Arc::get_mut(&mut folder.engine.source).unwrap().store =
        ds_storage::DataStore::remote(folder.store.clone(), id);
    // An index and a data file each.
    folder.write("a", 0, &["TMP"]);
    folder.write("b", 6, &["TMP"]);
    folder.scan(at(1));
    assert_eq!(folder.times(), [at(0), at(6)]);

    folder.write("c", 12, &["TMP"]);
    assert_eq!(folder.scan(at(2)), NONE);
    assert_eq!(folder.times(), [at(0), at(6)]);
}
