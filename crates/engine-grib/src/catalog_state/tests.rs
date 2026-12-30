//! The catalog snapshot (#1559): a restart reads no index file the
//! snapshot holds as listed, reads one written again, drops one the store
//! no longer lists, and treats a snapshot it cannot use as no snapshot.

use super::*;
use crate::passed_over::Why;
use crate::publication::PUBLISHING_GRACE;
use crate::test_support::log::capture;
use crate::test_support::store::{mirror, poll_reads, TestStore};
use crate::test_support::{message, TestSource};
use crate::ScanMode;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// What the server's `state_dir` holds, in memory.
#[derive(Debug, Default)]
struct MemoryState(Mutex<HashMap<String, Vec<u8>>>);

impl StateStore for MemoryState {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn save(&self, key: &str, bytes: &[u8]) -> Result<(), StateError> {
        self.0.lock().unwrap().insert(key.into(), bytes.to_vec());
        Ok(())
    }
    fn describe(&self, key: &str) -> String {
        format!("memory:{key}")
    }
}

fn t(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

fn reference(run: &str) -> DateTime<Utc> {
    chrono::NaiveDateTime::parse_from_str(&format!("{run}00"), "%Y%m%d%H%M")
        .unwrap()
        .and_utc()
}

const R12: &str = "2026040512";
const R18: &str = "2026040518";
const R00: &str = "2026040600";
const ID: &str = "catalog-state";

/// Runs published as a remote source lays them out, a `YYYYMMDD/HH/`
/// folder per run, in a bucket that counts its LISTs and index GETs. The
/// engines are built as the server builds them with a `state_dir`, over
/// one empty folder (so their configured source is one), then read the
/// bucket.
struct Bucket {
    upstream: TestSource,
    store: Arc<TestStore>,
    config: GribConfig,
    state: Arc<MemoryState>,
    _built_over: TestSource,
}

impl Bucket {
    fn new(max_runs: usize) -> Self {
        let built_over = TestSource::new();
        let mut config = built_over.config();
        config.max_runs = Some(max_runs);
        Self {
            upstream: TestSource::new(),
            store: Arc::new(TestStore::default()),
            config,
            state: Arc::default(),
            _built_over: built_over,
        }
    }

    /// Write step `step` of `run` (`YYYYMMDDHH`) holding `param` into the
    /// bucket: a new version when the file was there.
    fn write(&self, run: &str, step: u32, param: &str) {
        let folder = format!("{}/{}", &run[..8], &run[8..]);
        std::fs::create_dir_all(self.upstream.dir.join(&folder)).unwrap();
        self.upstream.write_run(
            &format!("{folder}/f{step:03}"),
            run,
            &[(
                param,
                "2 m above ground",
                &format!("{step} hour fcst"),
                message(0, 280.0, [0; 4], 103, 2),
            )],
        );
        mirror(&self.upstream.dir, &self.store);
    }

    /// Delete the file at `path` from the bucket.
    fn remove(&self, path: &str) {
        use ds_storage::object_store::{path::Path, ObjectStoreExt};
        std::fs::remove_file(self.upstream.dir.join(path)).unwrap();
        crate::runtime::run_fetches(self.store.inner.delete(&Path::from(path))).unwrap();
    }

    /// `run`'s steps `0..=last`, every 6 h.
    fn publish_run(&self, run: &str, last: u32) {
        for step in (0..=last).step_by(6) {
            self.write(run, step, "TMP");
        }
    }

    /// The engine with `config` and this bucket's state store, restored
    /// from its snapshot, reading `store`, after its first scan at `now`.
    fn start_over(
        &self,
        config: &GribConfig,
        store: Arc<TestStore>,
        now: DateTime<Utc>,
    ) -> GribEngine {
        let state: Arc<dyn StateStore> = self.state.clone();
        let mut engine = GribEngine::build(ID, config, Some(state)).unwrap();
        let source = Arc::get_mut(&mut engine.source).unwrap();
        source.store = ds_storage::DataStore::new(store);
        source.scan_mode = ScanMode::Remote {
            prefix_pattern: "%Y%m%d/{run}/".into(),
        };
        engine.scan_at(now).unwrap();
        engine
    }

    fn start(&self, now: DateTime<Utc>) -> GribEngine {
        self.start_over(&self.config, self.store.clone(), now)
    }

    /// The snapshot the state store holds.
    fn snapshot(&self) -> Vec<u8> {
        let key = collection_key(ID, KIND);
        self.state.0.lock().unwrap()[&key].clone()
    }

    fn put_snapshot(&self, bytes: Vec<u8>) {
        let key = collection_key(ID, KIND);
        self.state.0.lock().unwrap().insert(key, bytes);
    }

    /// The index files the snapshot holds.
    fn snapshot_indexes(&self) -> usize {
        let source = SourceRepr::of(&self.config, IndexFormat::Wgrib2);
        decode(&self.snapshot(), ID, &source)
            .unwrap()
            .restored
            .len()
    }
}

fn runs(engine: &GribEngine) -> Vec<DateTime<Utc>> {
    engine.catalog().runs.keys().copied().collect()
}

fn written(outcome: Option<WriteOutcome>) -> bool {
    matches!(outcome, Some(WriteOutcome::Written { .. }))
}

/// The three runs `max_runs = 2` keeps after a restart, five steps each.
fn three_runs() -> Bucket {
    let bucket = Bucket::new(2);
    for run in [R12, R18, R00] {
        bucket.publish_run(run, 24);
    }
    bucket
}

/// A restart with a snapshot lists the prefixes a cold start lists and
/// reads none of the index files the snapshot holds as listed: its catalog
/// is the cold start's, bit for bit.
#[test]
fn a_restart_reads_no_index_file_the_snapshot_holds() {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    let cold = bucket.start(boot);
    let (cold_lists, gets) = poll_reads(&bucket.store);
    assert_eq!(gets.len(), 15, "a cold start reads every index file");
    assert!(written(cold.write_state(false)));
    assert_eq!(bucket.snapshot_indexes(), 15);
    // Rate-limited: an unchanged catalog is not written again so soon.
    assert!(matches!(
        cold.write_state(false),
        Some(WriteOutcome::NotDue)
    ));

    let restarted = bucket.start(boot + minutes(5));
    let (lists, gets) = poll_reads(&bucket.store);
    assert_eq!(gets, Vec::<String>::new());
    assert_eq!(lists, cold_lists, "one LIST per prefix, as a cold start");
    let three = [reference(R12), reference(R18), reference(R00)];
    assert_eq!(runs(&restarted), three);
    assert_eq!(
        restarted.catalog().content_version,
        cold.catalog().content_version
    );
    assert_eq!(restarted.source.restored.lock().unwrap().len(), 0);
    assert_eq!(restarted.source.known_indexes.lock().unwrap().len(), 15);

    // It goes on as the cold start would: the next poll reads nothing,
    // and the grace evicts the run kept on top.
    restarted
        .scan_at(boot + PUBLISHING_GRACE + minutes(5))
        .unwrap();
    assert_eq!(runs(&restarted), three[1..]);
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());

    // Without a state store there is nothing to write or flush.
    let source = TestSource::new();
    let engine = GribEngine::new("no-state", &source.config()).unwrap();
    assert!(engine.write_state(true).is_none());
    engine.shutdown();
}

/// `three_runs`' engine once 00Z has finished publishing: 18Z and 00Z are
/// kept, 12Z was evicted, and the snapshot is flushed.
fn settled() -> (Bucket, GribEngine, DateTime<Utc>) {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    let engine = bucket.start(boot);
    let later = boot + PUBLISHING_GRACE;
    engine.scan_at(later).unwrap();
    assert_eq!(runs(&engine), [reference(R18), reference(R00)]);
    engine.shutdown();
    assert_eq!(bucket.snapshot_indexes(), 10);
    poll_reads(&bucket.store);
    (bucket, engine, later)
}

/// A restart once the newest run has finished publishing reads no index
/// file (#1603): the snapshot says it has, so the run below the kept ones,
/// evicted before the restart, is neither listed nor read, by the first
/// scan or a later one, and its own snapshot says so again.
#[test]
fn a_quiet_restart_does_not_read_the_run_below_the_kept_ones() {
    let (bucket, before, later) = settled();
    let mut at = later;
    for _ in 0..2 {
        at += minutes(5);
        let restarted = bucket.start(at);
        for poll in 0..3 {
            let (lists, gets) = poll_reads(&bucket.store);
            assert_eq!(gets, Vec::<String>::new(), "poll {poll}");
            assert!(!lists.iter().any(|prefix| prefix.starts_with("20260405/12")));
            assert_eq!(runs(&restarted), runs(&before));
            at += minutes(10);
            restarted.scan_at(at).unwrap();
        }
        poll_reads(&bucket.store);
        restarted.shutdown();
    }
}

/// A new run that appeared while the server was down publishes: it is kept
/// on top of the runs the snapshot holds, and only its files are read.
#[test]
fn a_run_published_while_down_is_kept_on_top_of_the_settled_ones() {
    let (bucket, _, later) = settled();
    let r06 = "2026040606";
    bucket.write(r06, 0, "TMP");
    let restarted = bucket.start(later + minutes(5));
    assert_eq!(poll_reads(&bucket.store).1, ["20260406/06/f000.idx"]);
    let kept = [R18, R00, r06].map(reference);
    assert_eq!(runs(&restarted), kept);
    restarted
        .scan_at(later + minutes(5) + PUBLISHING_GRACE)
        .unwrap();
    assert_eq!(runs(&restarted), kept[1..]);
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());
}

/// Were the runs kept gone from the store, a restart serves the older run
/// it evicted, as a cold start does.
#[test]
fn a_restart_serves_an_older_run_when_the_kept_ones_are_gone() {
    let (bucket, _, later) = settled();
    for folder in ["20260405/18", "20260406/00"] {
        for step in (0..=24).step_by(6) {
            bucket.remove(&format!("{folder}/f{step:03}.idx"));
        }
    }
    let restarted = bucket.start(later + minutes(5));
    assert_eq!(poll_reads(&bucket.store).1.len(), 5);
    assert_eq!(runs(&restarted), [reference(R12)]);
}

/// A boot while the store fails every LIST forgets neither the runs nor
/// that the newest has finished.
#[test]
fn an_outage_at_boot_keeps_the_newest_run_finished() {
    let (bucket, before, later) = settled();
    let down = Arc::new(TestStore {
        fail_lists: true,
        ..Default::default()
    });
    let during = bucket.start_over(&bucket.config, down, later + minutes(5));
    assert!(runs(&during).is_empty());
    during.shutdown();
    let restarted = bucket.start(later + minutes(10));
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());
    assert_eq!(runs(&restarted), runs(&before));
}

/// The shutdown flush writes the catalog whatever the write policy says:
/// a redeploy right after a poll that read new index files keeps them, and
/// the next start fetches none.
#[test]
fn the_shutdown_flush_keeps_what_the_polls_read_since_the_last_write() {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    let engine = bucket.start(boot);
    assert!(written(engine.write_state(false)));
    let r06 = "2026040606";
    bucket.write(r06, 0, "TMP");
    engine.scan_at(boot + minutes(10)).unwrap();
    poll_reads(&bucket.store);
    // The poll's write comes too soon after the last one.
    assert!(matches!(
        engine.write_state(false),
        Some(WriteOutcome::NotDue)
    ));
    assert_eq!(bucket.snapshot_indexes(), 15);

    // 06Z's first step is in it, and 12Z, which 06Z evicted, is not.
    engine.shutdown();
    assert_eq!(bucket.snapshot_indexes(), 15 - 5 + 1);
    let restarted = bucket.start(boot + minutes(15));
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());
    assert_eq!(runs(&restarted), runs(&engine));
}

/// An index file written again while the server was down (a new size or
/// last-modified time in the LIST) is read again; one the store no longer
/// lists is not catalogued and leaves the snapshot; a new run's are read.
/// The entries of a run the restart does not list stay, and are written
/// back.
#[test]
fn a_restart_reads_what_changed_and_drops_what_is_gone() {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    let cold = bucket.start(boot);
    poll_reads(&bucket.store);
    assert!(written(cold.write_state(false)));

    // While down: 00Z's +6 h written again with another field, 18Z's
    // +24 h deleted, and the first step of 06Z published.
    bucket.write(R00, 6, "DPT");
    bucket.remove("20260405/18/f024.idx");
    let r06 = "2026040606";
    bucket.write(r06, 0, "TMP");

    let restarted = bucket.start(t("2026-04-06T13:00:00Z"));
    let (lists, gets) = poll_reads(&bucket.store);
    assert_eq!(gets, ["20260406/06/f000.idx", "20260406/00/f006.idx"]);
    // 06Z publishes, kept on top of 00Z and 18Z: 12Z is not listed.
    assert!(!lists.iter().any(|prefix| prefix.starts_with("20260405/12")));
    assert_eq!(
        runs(&restarted),
        [reference(R18), reference(R00), reference(r06)]
    );
    let catalog = restarted.catalog();
    let steps = |run: &str| -> Vec<Step> {
        catalog.runs[&reference(run)]
            .steps
            .keys()
            .copied()
            .collect()
    };
    assert_eq!(steps(R18), [0, 6, 12, 18].map(Step::hours));
    assert_eq!(steps(R00), [0, 6, 12, 18, 24].map(Step::hours));
    let params = |step: u32| catalog.runs[&reference(R00)].steps[&Step::hours(step)].param_names();
    assert_eq!(params(6), ["DPT"]);
    assert_eq!(params(12), ["TMP"]);

    // 12Z's five entries wait for a poll that lists them, and are written
    // back with the ten catalogued, so the next restart has them too.
    assert_eq!(restarted.source.restored.lock().unwrap().len(), 5);
    assert!(written(restarted.write_state(false)));
    assert_eq!(bucket.snapshot_indexes(), 15);
}

/// The server came up while its store failed every LIST: the catalog is
/// empty, and the snapshot it writes still holds every entry, so the
/// restart once the store is back reads none.
#[test]
fn a_restart_during_an_outage_keeps_the_snapshot() {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    assert!(written(bucket.start(boot).write_state(false)));
    poll_reads(&bucket.store);

    let down = Arc::new(TestStore {
        fail_lists: true,
        ..Default::default()
    });
    let during = bucket.start_over(&bucket.config, down, boot + minutes(5));
    assert!(runs(&during).is_empty());
    assert!(written(during.write_state(false)));
    assert_eq!(bucket.snapshot_indexes(), 15);

    let restarted = bucket.start(boot + minutes(10));
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());
    assert_eq!(runs(&restarted).len(), 3);
}

/// A missing, corrupt, truncated or foreign snapshot (another format
/// version, another collection's, written under other source settings)
/// builds the engine, says so at INFO, and its first scan reads every
/// index file, as without a state store.
#[test]
fn a_snapshot_it_cannot_use_is_a_scan_that_reads_every_index_file() {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    assert!(written(bucket.start(boot).write_state(false)));
    poll_reads(&bucket.store);
    let good = bucket.snapshot();
    let json = {
        let mut json = String::new();
        GzDecoder::new(&good[..]).read_to_string(&mut json).unwrap();
        json
    };
    let gzip = |json: String| {
        let mut out = GzEncoder::new(Vec::new(), Compression::fast());
        out.write_all(json.as_bytes()).unwrap();
        out.finish().unwrap()
    };
    let mut filtered = bucket.config.clone();
    filtered.parameters = Some(vec!["TMP".into()]);
    let too_long = {
        let mut snapshot: serde_json::Value = serde_json::from_str(&json).unwrap();
        snapshot["indexes"][0]["messages"][0][4] = ((1u64 << 30) + 1).into();
        snapshot.to_string()
    };

    let cases: Vec<(&str, Option<Vec<u8>>, &GribConfig, &str)> = vec![
        ("none", None, &bucket.config, "no GRIB catalog snapshot"),
        (
            "not gzip",
            Some(b"{\"format\":".to_vec()),
            &bucket.config,
            "not gzip-compressed",
        ),
        (
            "truncated",
            Some(good[..good.len() / 2].to_vec()),
            &bucket.config,
            "not a snapshot",
        ),
        (
            "another version",
            Some(gzip(json.replacen(
                &format!("\"version\":{VERSION},"),
                "\"version\":4,",
                1,
            ))),
            &bucket.config,
            "snapshot version 4",
        ),
        (
            "another collection's",
            Some(gzip(json.replacen(ID, "other", 1))),
            &bucket.config,
            "snapshot of collection 'other'",
        ),
        (
            "a message over the length limit",
            Some(gzip(too_long)),
            &bucket.config,
            "over the 1073741824-byte limit",
        ),
        (
            "other source settings",
            Some(good.clone()),
            &filtered,
            "other source settings",
        ),
    ];
    for (case, snapshot, config, reason) in cases {
        bucket.state.0.lock().unwrap().clear();
        if let Some(snapshot) = snapshot {
            bucket.put_snapshot(snapshot);
        }
        let (engine, lines) = capture(tracing::Level::INFO, || {
            bucket.start_over(config, bucket.store.clone(), boot + minutes(5))
        });
        assert_eq!(runs(&engine).len(), 3, "{case}");
        assert_eq!(poll_reads(&bucket.store).1.len(), 15, "{case}");
        let said = lines.iter().find(|line| {
            line["message"]
                .as_str()
                .is_some_and(|message| message.contains(reason))
        });
        let said = said.unwrap_or_else(|| panic!("{case}: {lines:#?}"));
        assert_eq!(said["level"], "INFO", "{case}");
        assert!(
            lines.iter().all(|line| line["level"] == "INFO"),
            "{case}: {lines:#?}"
        );
    }
}

/// A snapshot naming no fallback, as every one written before
/// `[grib.fallback]` (#1560), restores a collection without one. Once a
/// fallback is configured it is another source's: every index file is read.
#[test]
fn a_snapshot_naming_no_fallback_restores_only_a_collection_without_one() {
    let bucket = three_runs();
    let boot = t("2026-04-06T12:00:00Z");
    assert!(written(bucket.start(boot).write_state(false)));
    poll_reads(&bucket.store);
    let good = bucket.snapshot();
    let mut json = String::new();
    GzDecoder::new(&good[..]).read_to_string(&mut json).unwrap();
    assert!(json.contains(&format!("\"version\":{VERSION},")));
    assert!(!json.contains("fallback"));

    let restarted = bucket.start(boot + minutes(5));
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());
    assert_eq!(runs(&restarted).len(), 3);

    let mut config = bucket.config.clone();
    config.fallback = Some(ds_core::config::GribFallbackConfig {
        endpoint: Some("https://s3.example.com".into()),
        bucket: Some("mirror".into()),
        azure: None,
    });
    let source = SourceRepr::of(&config, IndexFormat::Wgrib2);
    let refused = decode(&good, ID, &source).err().unwrap();
    assert!(refused.contains("other source settings"), "{refused}");
    let rebuilt = bucket.start_over(&config, bucket.store.clone(), boot + minutes(10));
    assert_eq!(poll_reads(&bucket.store).1.len(), 15);
    assert_eq!(runs(&rebuilt).len(), 3);
}

/// An index file whose messages the `parameters` filter all drops is in
/// the snapshot too (#1604): a restart does not read it, nor a poll after.
#[test]
fn a_restart_reads_no_index_file_the_filter_emptied() {
    let mut bucket = Bucket::new(2);
    bucket.config.parameters = Some(vec!["TMP".into()]);
    bucket.write(R00, 0, "DPT");
    bucket.write(R00, 6, "TMP");
    let boot = t("2026-04-06T12:00:00Z");
    let cold = bucket.start(boot);
    assert_eq!(poll_reads(&bucket.store).1.len(), 2);
    assert!(written(cold.write_state(false)));
    // An entry as any other, without messages: what a snapshot of version
    // 4 already held for such a file when its step had no other.
    let mut json = Vec::new();
    GzDecoder::new(&bucket.snapshot()[..])
        .read_to_end(&mut json)
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    let fields = |i: usize| -> Vec<&String> {
        let entry = json["indexes"][i].as_object().unwrap();
        entry.keys().collect()
    };
    assert_eq!(json["version"], VERSION);
    assert_eq!(json["indexes"][0]["path"], "20260406/00/f000.idx");
    assert_eq!(json["indexes"][0]["messages"], serde_json::json!([]));
    assert_eq!(fields(0), fields(1));

    let restarted = bucket.start(boot + minutes(5));
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());
    let steps = |engine: &GribEngine| -> Vec<Step> {
        engine.catalog().runs[&reference(R00)]
            .steps
            .keys()
            .copied()
            .collect()
    };
    assert_eq!(steps(&restarted), [6].map(Step::hours));
    restarted.scan_at(boot + minutes(10)).unwrap();
    assert_eq!(poll_reads(&bucket.store).1, Vec::<String>::new());

    // Written back by the restarted server, and read when written again.
    assert!(written(restarted.write_state(true)));
    bucket.write(R00, 0, "TMP");
    let again = bucket.start(boot + minutes(15));
    assert_eq!(poll_reads(&bucket.store).1, ["20260406/00/f000.idx"]);
    assert_eq!(steps(&again), [0, 6].map(Step::hours));
}

/// An index file the parser refuses is not in the snapshot, so a restart
/// reads it: a build that accepts it needs no other [`VERSION`].
#[test]
fn a_restart_reads_an_index_file_the_parser_refused() {
    let bucket = Bucket::new(2);
    bucket.write(R00, 6, "TMP");
    let field = || message(0, 280.0, [0; 4], 103, 2);
    let level = "2 m above ground";
    bucket.upstream.write_run(
        "20260406/00/f000",
        R00,
        &[
            ("TMP", level, "anl", field()),
            ("TMAX", level, "3 hour fcst", field()),
        ],
    );
    mirror(&bucket.upstream.dir, &bucket.store);
    let boot = t("2026-04-06T12:00:00Z");
    let cold = bucket.start(boot);
    assert_eq!(poll_reads(&bucket.store).1.len(), 2);
    assert!(written(cold.write_state(false)));
    assert_eq!(bucket.snapshot_indexes(), 1);

    bucket.start(boot + minutes(5));
    assert_eq!(poll_reads(&bucket.store).1, ["20260406/00/f000.idx"]);
}

/// A fixed-prefix source holding more runs than `max_runs` keeps reads,
/// after a restart, the index files of the runs it evicts once, as a cold
/// start does: the evicted-file memory (#1567) is not in the snapshot.
#[test]
fn a_restart_reads_the_runs_max_runs_evicted_once() {
    let upstream = TestSource::new();
    let built_over = TestSource::new();
    let mut config = built_over.config();
    config.max_runs = Some(1);
    let store = Arc::new(TestStore::default());
    let state: Arc<dyn StateStore> = Arc::new(MemoryState::default());
    for run in ["2026040606", "2026040607", "2026040608"] {
        let record = (
            "TMP",
            "2 m above ground",
            "anl",
            message(0, 280.0, [0; 4], 103, 2),
        );
        upstream.write_run(&format!("r{run}"), run, &[record]);
    }
    mirror(&upstream.dir, &store);
    let start = |now: DateTime<Utc>| {
        let mut engine = GribEngine::build("one-directory", &config, Some(state.clone())).unwrap();
        Arc::get_mut(&mut engine.source).unwrap().store = ds_storage::DataStore::new(store.clone());
        engine.scan_at(now).unwrap();
        engine
    };
    let boot = t("2026-04-06T09:00:00Z");
    let cold = start(boot);
    assert_eq!(poll_reads(&store).1.len(), 3);
    cold.scan_at(boot + PUBLISHING_GRACE).unwrap();
    assert_eq!(runs(&cold), [reference("2026040608")]);
    assert!(written(cold.write_state(false)));

    let later = boot + PUBLISHING_GRACE + minutes(10);
    let restarted = start(later);
    assert_eq!(
        poll_reads(&store).1,
        ["r2026040606.idx", "r2026040607.idx"],
        "08Z is the snapshot's"
    );
    restarted.scan_at(later + minutes(10)).unwrap();
    restarted.scan_at(later + PUBLISHING_GRACE).unwrap();
    assert_eq!(runs(&restarted), [reference("2026040608")]);
    assert_eq!(poll_reads(&store).1, Vec::<String>::new());
}

/// A snapshot entry is taken only at the version it was read at, and gone
/// either way; one below a prefix listed in full is forgotten, as are the
/// rest [`RESTORED_MEMORY`] after the first scan.
#[test]
fn restored_entries_are_taken_at_their_version_and_expire() {
    use ds_storage::object_store::path::Path;
    let at = t("2026-04-06T00:00:00Z");
    let entry = |step: u32| {
        (
            (100, at),
            IndexResult {
                reference_time: at,
                step: Step::hours(step),
                messages: Vec::new(),
            },
        )
    };
    let mut restored = Restored {
        indexes: HashMap::from([
            ("r/a.idx".to_string(), entry(0)),
            ("r/b.idx".to_string(), entry(6)),
            ("r/c.idx".to_string(), entry(12)),
            ("q/d.idx".to_string(), entry(18)),
            ("rr/e.idx".to_string(), entry(24)),
            ("s/f.idx".to_string(), entry(30)),
        ]),
        since: None,
        generation: 0,
    };
    let listed = |files: &[(&str, u64)]| -> HashMap<String, Version> {
        files
            .iter()
            .map(|&(path, size)| (path.to_string(), (size, at)))
            .collect()
    };
    // A file the snapshot does not hold says nothing; one written again does.
    assert!(restored.holds_run(at, &listed(&[("r/a.idx", 100), ("r/new.idx", 1)])));
    assert!(!restored.holds_run(at, &listed(&[("r/a.idx", 100), ("r/b.idx", 101)])));
    assert!(!restored.holds_run(at, &listed(&[("r/new.idx", 1)])));
    assert!(!restored.holds_run(at + minutes(60), &listed(&[("r/a.idx", 100)])));
    assert_eq!(
        restored.take("r/a.idx", (100, at)).map(|r| r.step),
        Some(Step::ZERO)
    );
    assert!(restored.take("r/a.idx", (100, at)).is_none(), "taken once");
    assert!(
        restored.take("r/b.idx", (101, at)).is_none(),
        "another size"
    );
    assert!(restored.take("r/c.idx", (100, at + minutes(1))).is_none());
    assert!(restored.take("x.idx", (100, at)).is_none());
    assert_eq!(restored.len(), 3);
    assert_eq!(restored.generation(), 3);

    // `q` was listed and `d.idx` was not in it; `rr` is not below `r`.
    restored.forget_below(&[Path::from("q/"), Path::from("r")]);
    assert_eq!(restored.len(), 2);
    assert_eq!(restored.generation(), 4);

    let first = t("2026-04-06T12:00:00Z");
    restored.expire(first);
    restored.expire(first + RESTORED_MEMORY - minutes(1));
    assert_eq!(restored.len(), 2);
    restored.expire(first + RESTORED_MEMORY);
    assert_eq!(restored.len(), 0);
    assert_eq!(restored.generation(), 5);
}

/// Every message survives the round trip as the catalog holds it: the
/// statistic and its window, a tail of unknown length, an offset that does
/// not follow the message before, a file whose messages the filter all
/// dropped, and a last-modified time to the nanosecond.
#[test]
fn the_snapshot_round_trips_every_entry() {
    let run = t("2026-04-06T00:00:00Z");
    let modified = t("2026-04-06T03:04:05.123456789Z");
    let entry = |origin: &str, param: &str, kind: StepKind, offset: u64, length| MessageEntry {
        source_url: Some(Arc::from(origin)),
        param: param.into(),
        step_kind: kind,
        levtype: "pl".into(),
        level: Some(850),
        offset,
        length,
        at_most: None,
    };
    let sfc = "r/f006.grib2";
    let pl = "r/f006-pl.grib2";
    let (start, end) = (Step::minutes(330), Step::hours(6));
    let messages = vec![
        entry(sfc, "TMP", StepKind::Instant, 0, Some(10)),
        entry(
            sfc,
            "APCP_acc_30min",
            StepKind::Accumulation { start, end },
            10,
            Some(5),
        ),
        entry(
            sfc,
            "TMAX",
            StepKind::MaxOverWindow { start, end },
            40,
            Some(5),
        ),
        entry(
            sfc,
            "TAVG_avg_30min",
            StepKind::Average { start, end },
            45,
            Some(5),
        ),
        entry(
            sfc,
            "TMIN",
            StepKind::MinOverWindow { start, end },
            50,
            None,
        ),
        entry(pl, "UGRD", StepKind::Instant, 0, Some(7)),
    ];
    let mut catalog = Catalog::new();
    catalog.runs.insert(
        run,
        crate::catalog::ForecastRun {
            reference_time: run,
            steps: BTreeMap::from([(
                Step::hours(6),
                StepFile {
                    grib_url: sfc.into(),
                    messages,
                    unpublished: Vec::new(),
                },
            )]),
        },
    );
    let known = HashMap::from([
        ("r/f006.idx".to_string(), (1, modified)),
        ("r/f006-pl.idx".to_string(), (2, modified)),
        // Its data file is not catalogued: left out.
        ("r/f018.idx".to_string(), (4, modified)),
    ]);
    let mut passed_over = PassedOver::default();
    for (path, version, step, why) in [
        ("r/f012.idx", (3, modified), Step::minutes(735), Why::Filter),
        // It is read again when its step enters the window: left out.
        ("r/f240.idx", (5, modified), Step::hours(240), Why::Window),
    ] {
        passed_over.insert(path.into(), version, (run, step), why, modified);
    }
    let config = GribConfig::auto_local("x".into(), ".idx".into(), ".grib2".into(), None);
    let source = SourceRepr::of(&config, IndexFormat::Wgrib2);
    let none = Restored::default();
    let (bytes, count) = encode(
        ID,
        &source,
        &catalog,
        &known,
        &passed_over,
        &none,
        (modified, Some(run)),
    )
    .unwrap();
    assert_eq!(count, 3);
    // Same state, same bytes.
    let again = encode(
        ID,
        &source,
        &catalog,
        &known,
        &passed_over,
        &none,
        (modified, Some(run)),
    );
    assert_eq!(again.unwrap().0, bytes);

    let decoded = decode(&bytes, ID, &source).unwrap();
    assert_eq!(decoded.written_at, modified);
    assert_eq!(decoded.finished_run, Some(run));
    assert_eq!(decoded.runs, 1);
    let shape = |m: &MessageEntry| {
        (
            m.param.clone(),
            m.step_kind,
            m.levtype.clone(),
            m.level,
            m.offset,
            m.length,
        )
    };
    let shapes = |messages: &[MessageEntry]| messages.iter().map(shape).collect::<Vec<_>>();
    let mut restored = decoded.restored;
    let step = &catalog.runs[&run].steps[&Step::hours(6)];
    let sfc_entries = restored.take("r/f006.idx", (1, modified)).unwrap();
    assert_eq!(
        (sfc_entries.reference_time, sfc_entries.step),
        (run, Step::hours(6))
    );
    assert_eq!(shapes(&sfc_entries.messages), shapes(&step.messages[..5]));
    assert!(sfc_entries.messages.iter().all(|m| m.source_url.is_none()));
    let pl_entries = restored.take("r/f006-pl.idx", (2, modified)).unwrap();
    assert_eq!(shapes(&pl_entries.messages), shapes(&step.messages[5..]));
    let empty = restored.take("r/f012.idx", (3, modified)).unwrap();
    assert_eq!((empty.step, empty.messages.len()), (Step::minutes(735), 0));
    assert_eq!(restored.len(), 0);
}

/// The snapshot's size and its encode and decode times, for the format
/// notes in the module doc: the four GFS 0.25° fixtures, and three runs of
/// 290 index files of 164 messages each, as an ECMWF open-data IFS run's
/// index files list them. `--ignored --nocapture`; timings are
/// measurements, not gates.
#[test]
#[ignore]
fn snapshot_size_of_an_ecmwf_run() {
    fn measure(
        what: &str,
        catalog: &Catalog,
        known: &HashMap<String, Version>,
        source: &SourceRepr,
    ) {
        let none = Restored::default();
        let started = Instant::now();
        let (bytes, count) = encode(
            ID,
            source,
            catalog,
            known,
            &PassedOver::default(),
            &none,
            (Utc::now(), None),
        )
        .unwrap();
        let encoded = started.elapsed();
        let started = Instant::now();
        let decoded = decode(&bytes, ID, source).unwrap();
        let decoding = started.elapsed();
        let mut json = Vec::new();
        GzDecoder::new(&bytes[..]).read_to_end(&mut json).unwrap();
        let messages: usize = catalog
            .runs
            .values()
            .flat_map(|run| run.steps.values())
            .map(|file| file.messages.len())
            .sum();
        let heap: usize = catalog
            .runs
            .values()
            .flat_map(|run| run.steps.values())
            .flat_map(|file| &file.messages)
            .map(|m| {
                std::mem::size_of::<MessageEntry>() + m.param.capacity() + m.levtype.capacity()
            })
            .sum();
        println!(
            "{what}: {count} index files, {} runs, {messages} messages: {} bytes JSON, {} bytes \
             gzipped ({} per index file), encoded in {encoded:.1?}, decoded in {decoding:.1?}; \
             the messages hold {heap} bytes in memory",
            decoded.runs,
            json.len(),
            bytes.len(),
            bytes.len() / count.max(1)
        );
    }

    // The GFS fixtures, through the engine's own parser.
    let gfs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/gfs");
    let mut catalog = Catalog::new();
    let mut known = HashMap::new();
    for name in [
        "gfs.t00z.pgrb2.0p25.f000",
        "gfs.t00z.pgrb2.0p25.f003",
        "gfs.t00z.pgrb2.0p25.f006",
        "gfs.t00z.pgrb2.0p25.f384",
    ] {
        let text = std::fs::read_to_string(gfs.join(format!("{name}.idx"))).unwrap();
        let parsed = GribEngine::parse_and_resolve(IndexFormat::Wgrib2, &text).unwrap();
        let data: Arc<str> = Arc::from(format!("gfs/{name}"));
        let run = catalog
            .runs
            .entry(parsed.reference_time)
            .or_insert_with(|| crate::catalog::ForecastRun {
                reference_time: parsed.reference_time,
                steps: BTreeMap::new(),
            });
        let messages = parsed
            .messages
            .into_iter()
            .map(|mut m| {
                m.source_url = Some(data.clone());
                m
            })
            .collect();
        run.steps.insert(
            parsed.step,
            StepFile {
                grib_url: data.to_string(),
                messages,
                unpublished: Vec::new(),
            },
        );
        known.insert(format!("gfs/{name}.idx"), (text.len() as u64, Utc::now()));
    }
    let config = GribConfig::auto_local("x".into(), ".idx".into(), "".into(), None);
    measure(
        "GFS fixtures",
        &catalog,
        &known,
        &SourceRepr::of(&config, IndexFormat::Wgrib2),
    );

    // An ECMWF open-data IFS run: 164 messages per step file, in index
    // order, contiguous, 290 step files per run.
    let mut fields: Vec<(&str, &str, Option<u32>)> = Vec::new();
    for param in ["q", "t", "u", "v", "w", "r", "gh", "d", "vo"] {
        for level in [
            1000, 925, 850, 700, 600, 500, 400, 300, 250, 200, 150, 100, 50,
        ] {
            fields.push((param, "pl", Some(level)));
        }
    }
    for level in 1..=4 {
        fields.push(("sot", "sol", Some(level)));
        fields.push(("vsw", "sol", Some(level)));
    }
    let surface = [
        "2t", "2d", "10u", "10v", "msl", "sp", "tp", "skt", "tcwv", "lsm", "ro", "ssrd", "strd",
        "ssr", "str", "ttr", "tprate", "100u", "100v", "10fg", "cape", "mucape", "ptype", "sf",
        "asn", "rsn", "sd", "sithick", "tcc", "lcc", "mcc", "hcc", "nsss", "ewss", "z", "sdor",
        "slor", "fdir", "cp",
    ];
    for param in surface {
        fields.push((param, "sfc", None));
    }
    fields.truncate(164);
    assert_eq!(fields.len(), 164);
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut length = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        200_000 + seed % 800_000
    };
    let mut catalog = Catalog::new();
    let mut known = HashMap::new();
    for hour in [0, 6, 12] {
        let reference_time = t("2026-04-06T00:00:00Z") + chrono::Duration::hours(hour);
        let mut steps = BTreeMap::new();
        for step in 0..290u32 {
            let stamp = reference_time.format("%Y%m%d%H%M%S");
            let day = reference_time.format("%Y%m%d/%Hz");
            let name = format!("{day}/ifs/0p25/oper/{stamp}-{step}h-oper-fc");
            let data: Arc<str> = Arc::from(format!("{name}.grib2"));
            let mut offset = 0;
            let messages = fields
                .iter()
                .map(|&(param, levtype, level)| {
                    let length = length();
                    let entry = MessageEntry {
                        source_url: Some(data.clone()),
                        param: param.into(),
                        step_kind: StepKind::Instant,
                        levtype: levtype.into(),
                        level,
                        offset,
                        length: Some(length),
                        at_most: None,
                    };
                    offset += length;
                    entry
                })
                .collect();
            steps.insert(
                Step::hours(step),
                StepFile {
                    grib_url: data.to_string(),
                    messages,
                    unpublished: Vec::new(),
                },
            );
            known.insert(format!("{name}.index"), (35_505, Utc::now()));
        }
        catalog.runs.insert(
            reference_time,
            crate::catalog::ForecastRun {
                reference_time,
                steps,
            },
        );
    }
    let config: GribConfig = serde_json::from_value(serde_json::json!({
        "endpoint": "https://example.invalid", "bucket": "b",
        "prefix_pattern": "%Y%m%d/{run}z/ifs/0p25/oper/"
    }))
    .unwrap();
    measure(
        "ECMWF IFS, 3 runs x 290 index files x 164 messages",
        &catalog,
        &known,
        &SourceRepr::of(&config, IndexFormat::EcmwfJson),
    );
}

/// The source a snapshot names prints no credentials of its URLs (#1609),
/// while the snapshot keeps them as configured.
#[test]
fn a_snapshots_source_prints_no_url_secrets() {
    let url = "https://u:s3cret@h.example/a?sig=s3cret";
    let config = GribConfig::auto_local("x".into(), ".idx".into(), "".into(), None);
    let mut source = SourceRepr::of(&config, IndexFormat::Wgrib2);
    source.data_path = Some(url.into());
    source.endpoint = Some(url.into());
    source.azure = Some(url.into());
    source.fallback = Some(url.into());
    let shown = format!("{source:?}");
    assert!(shown.contains("https://h.example/a"), "{shown}");
    assert!(!shown.contains("s3cret"), "{shown}");
    let written = serde_json::to_value(&source).unwrap();
    assert_eq!(written["data_path"], url);
}
