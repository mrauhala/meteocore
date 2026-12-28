//! Index files that give no entries: not text, refused by the parser, or
//! larger than their listing says. Listed unchanged they are read once more
//! after `refused::RETRY_AFTER`, then never again, and warned of once.

use super::passed_over_tests::{at, Folder, RUN};
use super::*;
use crate::test_support::store::mirror;
use ds_storage::test_util::{paused_runtime, run_as_time_passes, ThrottledBucket};

fn minutes(n: i64) -> DateTime<Utc> {
    at(1) + chrono::Duration::minutes(n)
}

/// An index line per `(parameter, time descriptor)`.
fn index(records: &[(&str, &str)]) -> Vec<u8> {
    records
        .iter()
        .enumerate()
        .map(|(i, (param, time))| {
            format!("{}:{}:d={RUN}:{param}:surface:{time}:\n", i + 1, i * 100)
        })
        .collect::<String>()
        .into_bytes()
}

fn put(folder: &Folder, name: &str, bytes: &[u8]) {
    std::fs::write(folder.source.dir.join(name), bytes).unwrap();
    mirror(&folder.source.dir, &folder.store);
}

/// The index files a scan at `now` read, and its warnings.
fn scan(folder: &Folder, now: DateTime<Utc>) -> (Vec<String>, Vec<String>) {
    let (read, lines) = test_support::log::capture(tracing::Level::WARN, || folder.scan(now));
    let warnings = lines
        .iter()
        .map(|line| line["message"].as_str().unwrap().to_owned())
        .collect();
    (read, warnings)
}

fn quiet() -> (Vec<String>, Vec<String>) {
    Default::default()
}

/// Whatever is wrong with it, a file is read, warned of by name once, read
/// once more when it has settled, and then left alone until it changes.
#[test]
fn a_refused_index_is_read_again_once_and_warned_of_once() {
    let folder = Folder::new(None, None);
    put(&folder, "good.idx", &index(&[("TMP", "anl")]));
    let bad: [(&str, Vec<u8>); 5] = [
        ("empty.idx", Vec::new()),
        ("garbage.idx", b"<html>404</html>".to_vec()),
        ("mixed.idx", index(&[("TMP", "anl"), ("RH", "6 hour fcst")])),
        ("notext.idx", vec![0xff, 0xfe, 0x00]),
        ("unknown.idx", index(&[("TMP", "1 month fcst")])),
    ];
    for (name, bytes) in &bad {
        put(&folder, name, bytes);
    }
    let names: Vec<_> = bad.iter().map(|(name, _)| *name).collect();

    let (read, warnings) = scan(&folder, minutes(0));
    assert_eq!(read.len(), 6);
    assert_eq!(warnings.len(), 5, "{warnings:?}");
    for name in &names {
        assert!(warnings.iter().any(|w| w.contains(name)), "{name}");
    }
    assert_eq!(scan(&folder, minutes(1)), quiet());
    // Another file's scan rebuilds the catalog, and forgets none.
    put(&folder, "later.idx", &index(&[("TMP", "3 hour fcst")]));
    assert_eq!(scan(&folder, minutes(9)).0, ["later.idx"]);

    let (read, warnings) = scan(&folder, minutes(10));
    assert_eq!(read, names);
    assert_eq!(warnings, [""; 0]);
    for later in [11, 20, 60, 24 * 60, 47 * 60, 90 * 60] {
        assert_eq!(scan(&folder, minutes(later)), quiet(), "{later}");
    }

    // Written again: refused anew, with its own warning, then readable.
    let now = 91 * 60;
    put(&folder, "garbage.idx", b"<html>503</html>");
    let (read, warnings) = scan(&folder, minutes(now));
    assert_eq!((read.len(), warnings.len()), (1, 1), "{warnings:?}");
    assert_eq!(scan(&folder, minutes(now + 1)), quiet());
    put(&folder, "garbage.idx", &index(&[("TMP", "6 hour fcst")]));
    let (read, warnings) = scan(&folder, minutes(now + 2));
    assert_eq!((read, warnings), (vec!["garbage.idx".to_owned()], vec![]));
    assert_eq!(folder.times(), [at(0), at(3), at(6)]);
    assert_eq!(scan(&folder, minutes(now + 3)), quiet());

    // The other four are remembered until the listing lacks them.
    let remembered = || folder.engine.source.refused.lock().unwrap().len();
    assert_eq!(remembered(), 4);
    folder.remove("mixed");
    assert_eq!(scan(&folder, minutes(now + 4)), quiet());
    assert_eq!(remembered(), 3);
}

/// A store that lists an upload whole while it still serves its start: the
/// body cut short is refused, and the listing never changes. The later read
/// gets it, and one that fails is made again.
#[test]
fn an_index_cut_short_under_an_unchanged_listing_is_read_once_it_settles() {
    let folder = Folder::new(None, None);
    put(&folder, "cut.part", b"1:0:d=20260405");
    put(&folder, "cut.idx", &index(&[("TMP", "anl")]));
    let reads = || folder.store.reads.lock().unwrap();
    reads().instead.insert("cut.idx".into(), "cut.part".into());
    assert_eq!(scan(&folder, minutes(0)).0, ["cut.idx"]);
    reads().instead.clear();
    assert_eq!(scan(&folder, minutes(5)), quiet());
    reads().fail_once.insert("cut.idx".into());
    assert_eq!(scan(&folder, minutes(10)).0, ["cut.idx"]);
    assert!(folder.times().is_empty());
    assert_eq!(scan(&folder, minutes(11)).0, ["cut.idx"]);
    assert_eq!(folder.times(), [at(0)]);
    assert_eq!(scan(&folder, minutes(30)), quiet());
}

/// A GET its host held back until the scan gave up on it was no answer: the
/// file is a failed read, made again at the next poll, not a refused file
/// that waits `RETRY_AFTER`.
#[test]
fn an_index_whose_read_was_never_sent_is_read_at_the_next_poll() {
    let runtime = paused_runtime();
    let _entered = runtime.enter();
    let mut folder = Folder::new(None, None);
    let bucket = ThrottledBucket::new("s3.test/unsent");
    Arc::get_mut(&mut folder.engine.source).unwrap().store = bucket.store(folder.store.clone());
    drop(_entered);
    put(&folder, "a.idx", &index(&[("TMP", "anl")]));
    put(&folder, "b.idx", &index(&[("TMP", "3 hour fcst")]));
    let held = "b.idx".to_owned();
    folder.store.reads.lock().unwrap().unsent.insert(held);

    bucket.slow_down();
    let (read, warnings) = run_as_time_passes(&runtime, || scan(&folder, minutes(0)));
    assert_eq!(read, ["a.idx"]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let expected = ["failed to read index file b.idx", "not sent"];
    assert!(expected.iter().all(|part| warnings[0].contains(part)));
    assert_eq!(folder.times(), [at(0)]);
    assert_eq!(folder.engine.source.refused.lock().unwrap().len(), 0);

    bucket.quiet();
    folder.store.reads.lock().unwrap().unsent.clear();
    let (read, warnings) = run_as_time_passes(&runtime, || scan(&folder, minutes(1)));
    assert_eq!((read, warnings), (vec!["b.idx".to_owned()], vec![]));
    assert_eq!(folder.times(), [at(0), at(3)]);
}
