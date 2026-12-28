use object_store::memory::InMemory;
use object_store::throttle::{ThrottleConfig, ThrottledStore};
use object_store::ObjectStoreExt;
use std::time::Duration;

use super::*;
use crate::test_store::JsonLog;
use crate::test_util::{quick_container_backoff, BlobServer, ThrottledBucket, TOKEN_SECRET};
use crate::throttle::{Timing, COOL_DOWN, TRIAL_PATIENCE};
use crate::{build_azure_store, RangeRefusal, ReadAnswer};
use ds_core::error::DataServerError;

const BUSY: Option<&str> = Some("503 Server Busy");

/// Two containers and the store reading the first, else the second.
fn pair(collection: &str) -> (BlobServer, BlobServer, DataStore) {
    let (primary, fallback) = (BlobServer::new(), BlobServer::new());
    let store = build_azure_store(&primary.source())
        .unwrap()
        .with_fallback(build_azure_store(&fallback.source()).unwrap())
        .for_collection(collection);
    (primary, fallback, store)
}

fn count(collection: &str) -> u64 {
    failovers()
        .into_iter()
        .filter(|failover| failover.collection.as_deref() == Some(collection))
        .map(|failover| failover.count)
        .sum()
}

/// An in-memory bucket holding `body` at `a/1`.
async fn bucket(name: &str, body: &'static str) -> (ThrottledBucket, DataStore) {
    let objects = InMemory::new();
    objects.put(&"a/1".into(), body.into()).await.unwrap();
    let bucket = ThrottledBucket::new(name);
    let store = bucket.store(Arc::new(objects));
    (bucket, store)
}

/// Every kind of read moves to the fallback while the primary answers 503
/// through its retries, is counted there, and comes back afterwards. While
/// the primary backs off it gets no request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_primary_is_read_from_the_fallback() {
    let (primary, fallback, store) = pair("fallback-reads");
    let quick = quick_container_backoff(&primary.source());
    primary.put("a/1", "primary");
    fallback.put("a/1", "fallbck");
    let path = Path::from("a/1");
    assert_eq!(store.get(&path).unwrap(), &b"primary"[..]);
    assert!(fallback.take_requests().is_empty());
    assert_eq!(count("fallback-reads"), 0);

    primary.fail_blobs(BUSY);
    assert_eq!(store.get(&path).unwrap(), &b"fallbck"[..]);
    assert!(
        !store.back_off().unwrap().backing_off,
        "the fallback serves"
    );
    primary.take_requests();
    assert_eq!(store.get_range(&path, 0..4).unwrap(), &b"fall"[..]);
    assert_eq!(store.list(&"a".into()).unwrap().len(), 1);
    assert_eq!(store.head(&path).unwrap().size, 7);
    assert_eq!(primary.take_requests(), Vec::<String>::new());
    assert_eq!(count("fallback-reads"), 4);
    let [served] = &failovers()
        .into_iter()
        .filter(|served| served.collection.as_deref() == Some("fallback-reads"))
        .collect::<Vec<_>>()[..]
    else {
        panic!("one pair of sources");
    };
    assert_eq!(served.store, primary.label());
    assert_eq!(served.fallback, fallback.label());

    primary.fail_blobs(None);
    quick.0.quiet();
    assert_eq!(store.get(&path).unwrap(), &b"primary"[..]);
    assert_eq!(count("fallback-reads"), 4);
    forget_failovers(["fallback-reads"]);
    assert_eq!(count("fallback-reads"), 0);
}

/// A primary whose token cannot be had is unavailable as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_without_a_token_is_read_from_the_fallback() {
    let (primary, fallback, store) = pair("fallback-token");
    primary.fail_tokens(Some("403 Forbidden"));
    fallback.put("a/1", "fallback");
    assert_eq!(store.get(&"a/1".into()).unwrap(), &b"fallback"[..]);
    assert_eq!(count("fallback-token"), 1);
}

/// A missing object is the primary's answer. A fallback that lacks the
/// object leaves an unavailable primary's: `Unavailable`, not a 404.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_primarys_answer_stands_unless_the_fallback_serves() {
    let (primary, fallback, store) = pair("fallback-answers");
    let _quick = quick_container_backoff(&primary.source());
    fallback.put("a/1", "fallback");
    let missing = store.get_or_refusal(&"a/1".into(), None);
    assert!(matches!(
        missing.unwrap(),
        ReadAnswer::Refused(RangeRefusal::NotFound)
    ));
    assert!(fallback.take_requests().is_empty());

    primary.fail_blobs(BUSY);
    let error = store.get(&"a/2".into()).unwrap_err();
    assert!(matches!(error, DataServerError::Unavailable(_)), "{error}");
    assert!(!error.to_string().contains(TOKEN_SECRET), "{error}");
    assert_eq!(count("fallback-answers"), 0);
}

/// While the primary backs off, an object the fallback lacks yet is asked
/// of the primary. The pair backs off only when both sources do, and then
/// the primary is read, not the fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_back_off_moves_reads_and_both_backing_off_moves_none() {
    let (first, primary) = bucket("primary.test/both", "primary").await;
    let (second, fallback) = bucket("fallback.test/both", "fallback").await;
    let late = Path::from("a/2");
    primary.inner().put(&late, "late".into()).await.unwrap();
    let store = primary.with_fallback(fallback).for_collection("both");
    let path = Path::from("a/1");
    first.slow_down();
    assert_eq!(store.get(&path).unwrap(), &b"fallback"[..]);
    assert_eq!(store.get(&late).unwrap(), &b"late"[..]);
    let state = store.back_off().unwrap();
    assert!(!state.backing_off && state.throttled > 0);
    second.slow_down();
    assert!(store.back_off().unwrap().backing_off);
    assert_eq!(store.get(&path).unwrap(), &b"primary"[..]);
    first.quiet();
    assert!(!store.back_off().unwrap().backing_off);
    assert_eq!(store.get(&path).unwrap(), &b"primary"[..]);
}

/// A read waiting for the primary moves to the fallback when the back-off
/// starts, within a request's deadline. The switch is one WARN, naming the
/// collection and both sources, and the return one INFO.
#[tokio::test(start_paused = true)]
async fn a_read_under_way_moves_over_when_the_back_off_starts() {
    let log = JsonLog::default();
    let _default = tracing::subscriber::set_default(log.subscriber());
    let objects = InMemory::new();
    objects.put(&"a/1".into(), "primary".into()).await.unwrap();
    let slow = ThrottledStore::new(
        objects,
        ThrottleConfig {
            wait_get_per_call: Duration::from_secs(60),
            ..Default::default()
        },
    );
    let first = ThrottledBucket::new("primary.test/slow");
    let (_second, fallback) = bucket("fallback.test/slow", "fallback").await;
    let store = first
        .store(Arc::new(slow))
        .with_fallback(fallback)
        .for_collection("under-way");
    let path = Path::from("a/1");
    let read = || async {
        store
            .inner()
            .get(&path)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
    };
    let start = Instant::now();
    let throttled = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.slow_down();
    };
    let (body, ()) = futures::join!(read(), throttled);
    assert_eq!(body, &b"fallback"[..]);
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    for _ in 0..5 {
        assert_eq!(read().await, &b"fallback"[..]);
    }
    first.quiet();
    assert_eq!(read().await, &b"primary"[..]);

    let lines = log.lines();
    let said = |level: &str| {
        lines
            .iter()
            .filter(|line| line["level"] == level && line["collection"] == "under-way")
            .map(|line| line["message"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let warned = said("WARN");
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("primary.test/slow throttles"));
    assert!(warned[0].contains("fallback.test/slow"));
    assert_eq!(said("INFO").len(), 1);
}

/// A changed pair is still the same two sources and one byte count, and a
/// pair over other sources is another store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_pair_keeps_its_sources_and_byte_count() {
    let (first, primary) = bucket("primary.test/kept", "primary").await;
    let (_second, fallback) = bucket("fallback.test/kept", "fallback").await;
    let store = primary.clone().with_fallback(fallback.clone());
    let background = store.clone().for_collection("kept").for_background();
    assert!(background.has_fallback() && background.same_store(&store));
    assert!(!store.same_store(&primary));
    assert!(!store.same_store(&fallback.with_fallback(primary)));
    first.slow_down();
    let limited = background.with_request_limit(1);
    assert_eq!(limited.get(&"a/1".into()).unwrap(), &b"fallback"[..]);
    assert_eq!(store.bytes_read(), 8);
}

fn reasons(collection: &str) -> Vec<&'static str> {
    failovers()
        .into_iter()
        .filter(|failover| failover.collection.as_deref() == Some(collection))
        .map(|failover| failover.reason)
        .collect()
}

/// A primary refusing connections is read from the fallback within a
/// request's deadline, and once it is down reads do not ask it: they take
/// no time. A plain store on it fails as it always did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_refusing_connections_fails_over_within_the_deadline() {
    let (tokens, fallback) = (BlobServer::new(), BlobServer::new());
    fallback.put("a/1", "fallback");
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut source = tokens.source();
    source.endpoint = Some(format!("http://{}", closed.local_addr().unwrap()).into());
    drop(closed);
    let primary = build_azure_store(&source).unwrap();
    let store = primary
        .with_fallback(build_azure_store(&fallback.source()).unwrap())
        .for_collection("refusing");
    let path = Path::from("a/1");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let read = {
        let _deadline = ds_core::deadline::enter(Some(deadline));
        store.get(&path)
    };
    assert_eq!(read.unwrap(), &b"fallback"[..]);
    let start = std::time::Instant::now();
    for _ in 0..10 {
        assert_eq!(store.get(&path).unwrap(), &b"fallback"[..]);
    }
    // One attempt on the primary would wait half a second for its retry.
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(count("refusing"), 11);
    assert_eq!(reasons("refusing"), ["unreachable"]);
}

/// Dropped connections and repeated 500s make the primary down: no read
/// asks it during the cool-down. The read after it does, and once that is
/// answered every read is the primary's again. A 404 stands throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_that_is_down_is_left_alone_and_returned_to() {
    let (primary, fallback, store) = pair("down");
    let cool_down = Duration::from_secs(3);
    let quick = quick_container_backoff(&primary.source());
    quick.0.set_timing(Timing {
        cool_down,
        ..Timing::DEFAULT
    });
    primary.put("a/1", "primary");
    fallback.put("a/1", "fallback");
    fallback.put("a/2", "fallback");
    let path = Path::from("a/1");
    let missing = |store: &DataStore| {
        let read = store.get_or_refusal(&"a/2".into(), None).unwrap();
        matches!(read, ReadAnswer::Refused(RangeRefusal::NotFound))
    };
    for outage in ["dropped", "500"] {
        assert_eq!(store.get(&path).unwrap(), &b"primary"[..]);
        assert!(missing(&store), "a 404 is the primary's answer");
        primary.take_requests();
        match outage {
            "dropped" => primary.drop_connections(true),
            _ => primary.fail_blobs(Some("500 Internal Server Error")),
        }
        assert_eq!(store.get(&path).unwrap(), &b"fallback"[..], "{outage}");
        let asked = primary.take_requests().len();
        assert_eq!(asked, 3, "{outage}: moved over at the third failure");
        for _ in 0..5 {
            assert_eq!(store.get(&path).unwrap(), &b"fallback"[..]);
            assert_eq!(store.list(&"a".into()).unwrap().len(), 2);
        }
        assert_eq!(primary.take_requests(), Vec::<String>::new());

        primary.drop_connections(false);
        primary.fail_blobs(None);
        tokio::time::sleep(cool_down).await;
        assert_eq!(store.get(&path).unwrap(), &b"primary"[..]);
        assert!(missing(&store));
    }
    assert_eq!(reasons("down"), ["unreachable"]);
}

/// On the real times: a primary that is down is tried by one read after
/// 30 s, which moves to the fallback after 1.5 s without an answer, and by
/// none for the next 30 s. A trial that is answered brings the reads back.
#[tokio::test(start_paused = true)]
async fn one_read_tries_the_primary_after_each_cool_down() {
    let log = JsonLog::default();
    let _default = tracing::subscriber::set_default(log.subscriber());
    let objects = InMemory::new();
    objects.put(&"a/1".into(), "primary".into()).await.unwrap();
    let config = ThrottleConfig {
        wait_get_per_call: Duration::from_secs(60),
        ..Default::default()
    };
    let slow = Arc::new(ThrottledStore::new(objects, config));
    let first = ThrottledBucket::new("primary.test/trial");
    let (_second, fallback) = bucket("fallback.test/trial", "fallback").await;
    let store = first
        .store(slow.clone())
        .with_fallback(fallback)
        .for_collection("trial");
    let read = || async {
        let start = Instant::now();
        let read = store.inner().get(&"a/1".into()).await.unwrap();
        (read.bytes().await.unwrap(), start.elapsed())
    };
    let fallbacks = (bytes::Bytes::from("fallback"), Duration::ZERO);
    first.go_down();
    for _ in 0..2 {
        assert_eq!(read().await, fallbacks);
        tokio::time::sleep(COOL_DOWN - Duration::from_millis(1)).await;
        assert_eq!(read().await, fallbacks);
        tokio::time::sleep(Duration::from_millis(1)).await;
        let (trial, other) = futures::join!(read(), read());
        assert_eq!(trial, (fallbacks.0.clone(), TRIAL_PATIENCE));
        assert_eq!(other, fallbacks, "one trial at a time");
    }
    slow.config_mut(|config| config.wait_get_per_call = Duration::from_secs(1));
    tokio::time::sleep(COOL_DOWN).await;
    for _ in 0..2 {
        let (body, took) = read().await;
        assert_eq!((&body[..], took), (&b"primary"[..], Duration::from_secs(1)));
    }
    let said: Vec<_> = log
        .lines()
        .iter()
        .filter(|line| line["collection"] == "trial")
        .map(|line| line["message"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("primary.test/trial is unreachable"));
    assert!(said[1].contains("reading primary.test/trial again"));
}

/// A primary that never answers fails no attempt before a request's
/// deadline: three requests that ran into theirs make it down. Reads
/// dropped early say nothing.
#[tokio::test(start_paused = true)]
async fn requests_timing_out_on_a_silent_primary_make_it_down() {
    let config = ThrottleConfig {
        wait_get_per_call: Duration::from_secs(60),
        ..Default::default()
    };
    let silent = ThrottledStore::new(InMemory::new(), config);
    let first = ThrottledBucket::new("primary.test/silent");
    let (_second, fallback) = bucket("fallback.test/silent", "fallback").await;
    let store = first.store(Arc::new(silent)).with_fallback(fallback);
    let path = Path::from("a/1");
    let read = |time| tokio::time::timeout(Duration::from_millis(time), store.inner().get(&path));
    for time in [500, 500, 500, 500, 3000, 3000, 3000] {
        assert!(read(time).await.is_err(), "{time}");
    }
    assert!(read(1).await.unwrap().is_ok());
}

/// With the primary down, an object the fallback lacks is `Unavailable`,
/// not a 404, and the primary is not waited for. A fallback that throttles
/// is still read; with both in trouble the pair backs off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_primary_that_is_down_leaves_what_the_fallback_lacks_unavailable() {
    let (first, primary) = bucket("primary.test/lacks", "primary").await;
    let (second, fallback) = bucket("fallback.test/lacks", "fallback").await;
    let store = primary.with_fallback(fallback);
    first.go_down();
    let read = store.get_or_refusal(&"a/2".into(), None);
    assert!(matches!(read, Err(DataServerError::Unavailable(_))));
    assert!(!store.back_off().unwrap().backing_off);
    second.slow_down();
    assert_eq!(store.get(&"a/1".into()).unwrap(), &b"fallback"[..]);
    assert!(store.back_off().unwrap().backing_off);
}
