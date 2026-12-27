use object_store::memory::InMemory;
use object_store::throttle::{ThrottleConfig, ThrottledStore};
use object_store::ObjectStoreExt;
use std::time::Duration;

use super::*;
use crate::test_store::JsonLog;
use crate::test_util::{quick_container_backoff, BlobServer, ThrottledBucket, TOKEN_SECRET};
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
    assert!(warned[0].contains("primary.test/slow is unavailable"));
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
