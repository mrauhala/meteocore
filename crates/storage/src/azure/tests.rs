//! The SAS token's life on a paused clock, over an in-memory token
//! endpoint, and the Azure store over a local container and endpoint
//! ([`BlobServer`]).

use object_store::ObjectStore;

use super::*;
use crate::test_store::JsonLog;
use crate::test_util::{BlobServer, FailingReads, SlowReads, TOKEN_SECRET};
use crate::{RangeRefusal, ReadAnswer};

/// The life of the Planetary Computer's tokens.
const LIFE: Duration = Duration::from_secs(45 * 60);

/// The token document number `number`, expiring `life` from now.
fn document(number: usize, life: Duration) -> Vec<u8> {
    let at = (Utc::now() + life).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    format!("{{\"token\":\"se={at}&sig={TOKEN_SECRET}{number}\"}}").into_bytes()
}

fn tokens(endpoint: Arc<dyn ObjectStore>) -> Arc<SasTokens> {
    SasTokens::new("blobs.test/ecmwf", DataStore::new(endpoint), "token".into())
}

/// Which [`document`] a read's token came from.
async fn number(tokens: &Arc<SasTokens>) -> Result<usize, SasError> {
    let AzureCredential::SASToken(pairs) = &*tokens.token().await? else {
        panic!("not a SAS token");
    };
    let (_, sig) = pairs.iter().find(|(key, _)| key == "sig").unwrap();
    Ok(sig.strip_prefix(TOKEN_SECRET).unwrap().parse().unwrap())
}

/// Let what was spawned run, a few milliseconds of paused time.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(5)).await;
}

/// The warnings a JSON log holds, none of them, nor any other line, with a
/// token in it.
fn warnings(log: &JsonLog) -> Vec<String> {
    let lines = log.lines();
    for line in &lines {
        assert!(!line.to_string().contains(TOKEN_SECRET), "{line}");
    }
    lines
        .iter()
        .filter(|line| line["level"] == "WARN")
        .map(|line| line["message"].as_str().unwrap().to_string())
        .collect()
}

/// Reads sent together share one fetch; from ten minutes before the token
/// expires the next read renews it without waiting, even for an endpoint
/// that takes seconds.
#[tokio::test(start_paused = true)]
async fn one_fetch_serves_every_read_and_the_token_is_renewed_ahead() {
    let endpoint = Arc::new(SlowReads::new(Duration::from_secs(2)));
    endpoint.put("token", document(1, LIFE));
    let tokens = tokens(endpoint.clone());
    let reads = futures::future::join_all((0..20).map(|_| number(&tokens))).await;
    assert!(reads.into_iter().all(|read| read.unwrap() == 1));
    assert_eq!(endpoint.reads(), 1);

    tokio::time::sleep(LIFE - RENEW_AHEAD - Duration::from_secs(10)).await;
    assert_eq!(number(&tokens).await.unwrap(), 1);
    settle().await;
    assert_eq!(endpoint.reads(), 1, "not due yet");

    endpoint.put("token", document(2, LIFE));
    tokio::time::sleep(Duration::from_secs(10)).await;
    let asked = Instant::now();
    for _ in 0..20 {
        assert_eq!(number(&tokens).await.unwrap(), 1);
    }
    assert_eq!(asked.elapsed(), Duration::ZERO, "no read waits");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(number(&tokens).await.unwrap(), 2);
    assert_eq!(endpoint.reads(), 2);
}

/// While the endpoint is down the token there is serves until it expires,
/// the endpoint asked at most once per hold-off. Then reads fail as
/// `Unavailable`, and the endpoint's return serves them again. One WARN a
/// minute at most.
#[tokio::test(start_paused = true)]
async fn a_failed_renewal_keeps_the_token_until_it_expires() {
    let log = JsonLog::default();
    let _default = tracing::subscriber::set_default(log.subscriber());
    let endpoint = Arc::new(FailingReads::default());
    endpoint.put("token", document(1, LIFE));
    let tokens = tokens(endpoint.clone());
    let start = Instant::now();
    number(&tokens).await.unwrap();
    endpoint.fail_with(Some(503));

    tokio::time::sleep_until(start + LIFE - RENEW_AHEAD).await;
    let down = Instant::now();
    let asked = endpoint.reads();
    while start.elapsed() < LIFE - Duration::from_secs(5) {
        assert_eq!(number(&tokens).await.unwrap(), 1);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let asked = endpoint.reads() - asked;
    let most = down.elapsed().as_secs() / FETCH_HOLD_OFF.as_secs() + 1;
    assert!((2..=most as usize).contains(&asked), "{asked} of {most}");
    let warned = warnings(&log);
    assert!((2..=11).contains(&warned.len()), "{warned:#?}");
    assert!(
        warned[0].contains("cannot get a new SAS token"),
        "{warned:?}"
    );

    tokio::time::sleep(Duration::from_secs(20)).await;
    let error = number(&tokens).await.unwrap_err();
    assert!(matches!(error, SasError::NoToken { .. }));
    let error = DataServerError::from(crate::StorageError::from(object_store::Error::from(error)));
    assert!(matches!(error, DataServerError::Unavailable(_)), "{error}");

    endpoint.fail_with(None);
    endpoint.put("token", document(2, LIFE));
    tokio::time::sleep(FETCH_HOLD_OFF).await;
    assert_eq!(number(&tokens).await.unwrap(), 2);
}

/// A read dropped at its deadline leaves its fetch running for the next.
#[tokio::test(start_paused = true)]
async fn a_dropped_read_leaves_its_fetch_to_the_next() {
    let endpoint = Arc::new(SlowReads::new(Duration::from_secs(5)));
    endpoint.put("token", document(1, LIFE));
    let tokens = tokens(endpoint.clone());
    let read = tokio::time::timeout(Duration::from_secs(3), number(&tokens));
    assert!(read.await.is_err());
    let asked = Instant::now();
    assert_eq!(number(&tokens).await.unwrap(), 1);
    assert_eq!(asked.elapsed(), Duration::from_secs(2));
    assert_eq!(endpoint.reads(), 1);
}

/// Refusals of a token in use drop it, once for reads refused together; a
/// token just fetched is kept, so a container refusing everything does not
/// have a token fetched per read.
#[tokio::test(start_paused = true)]
async fn a_refused_token_is_replaced_once() {
    let endpoint = Arc::new(SlowReads::new(Duration::ZERO));
    endpoint.put("token", document(1, LIFE));
    let tokens = tokens(endpoint.clone());
    number(&tokens).await.unwrap();
    tokio::time::sleep(REFUSABLE_AGE).await;
    endpoint.put("token", document(2, LIFE));
    for _ in 0..5 {
        let error = tokens.refused(StatusCode::FORBIDDEN);
        assert!(error.to_string().contains("403"), "{error}");
        assert_eq!(number(&tokens).await.unwrap(), 2);
    }
    assert_eq!(endpoint.reads(), 2);
}

/// The token's own `se` counts, percent-encoded or not, and so does the
/// document's `msft:expiry` when earlier. An answer that is no token
/// document is an error that does not repeat it.
#[test]
fn a_token_document_is_parsed_and_never_repeated() {
    let read = |body: &str| parse(body.as_bytes());
    let (credential, expiry) = read(
        r#"{"msft:expiry":"2026-11-22T09:00:00Z","token":"se=2026-11-22T08%3A45%3A00Z&sp=rl&sig=a%2Bb%3D"}"#,
    )
    .unwrap();
    assert_eq!(expiry.to_rfc3339(), "2026-11-22T08:45:00+00:00");
    let AzureCredential::SASToken(pairs) = credential else {
        panic!("not a SAS token");
    };
    assert_eq!(pairs[2], ("sig".to_string(), "a+b=".to_string()));
    let (_, expiry) =
        read(r#"{"msft:expiry":"2026-11-22T09:00:00Z","token":"sp=rl&sig=x"}"#).unwrap();
    assert_eq!(expiry.to_rfc3339(), "2026-11-22T09:00:00+00:00");

    for body in [
        "<html>hunter2</html>",
        r#"{"token":["hunter2"]}"#,
        r#"{"token":"hunter2"}"#,
        r#"{"token":"se=2026-11-22T09:00:00Z&sp=hunter2"}"#,
        r#"{"token":"sig=hunter2"}"#,
        r#"{"token":"se=hunter2&sig=hunter2"}"#,
    ] {
        let Err(error) = read(body) else {
            panic!("{body} was read");
        };
        assert!(!error.contains("hunter2"), "{error}");
    }
}

#[test]
fn stores_of_one_container_share_their_tokens() {
    let shared = |container, url| SasTokens::shared(container, url).unwrap();
    let one = shared("shared.test/ecmwf", "https://tokens.test/a");
    assert!(Arc::ptr_eq(
        &one,
        &shared("shared.test/ecmwf", "https://tokens.test/a")
    ));
    assert!(!Arc::ptr_eq(
        &one,
        &shared("shared.test/other", "https://tokens.test/a")
    ));
    assert!(!format!("{one:?}").contains("tokens.test"));
}

/// An http source to another machine is refused by the store too, not only
/// at config load.
#[test]
fn an_unsafe_source_builds_no_store() {
    let mut source = BlobServer::new().source();
    source.token_url = "http://tokens.example/t".into();
    assert!(matches!(
        build_azure_store(&source),
        Err(DataServerError::Config(_))
    ));
}

/// Every read the engines make, with a token from the endpoint, and the
/// container's gauges.
#[tokio::test(flavor = "multi_thread")]
async fn a_container_is_read_with_a_token_from_its_endpoint() {
    let server = BlobServer::new();
    server.put("20261122/00z/a.index", *b"0123456789");
    server.put("20261122/06z/b.index", *b"b");
    let store = build_azure_store(&server.source()).unwrap();
    assert_eq!(server.tokens_issued(), 0, "building sends nothing");
    let path = ObjectPath::from("20261122/00z/a.index");
    assert_eq!(store.get(&path).unwrap(), &b"0123456789"[..]);
    assert_eq!(store.get_range(&path, 2..5).unwrap(), &b"234"[..]);
    assert_eq!(store.head(&path).unwrap().size, 10);
    let listed = store.list(&ObjectPath::from("20261122/00z")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((&listed[0].location, listed[0].size), (&path, 10));
    let missing = store.get_or_refusal(&ObjectPath::from("missing"), None);
    assert_eq!(
        missing.unwrap(),
        ReadAnswer::Refused(RangeRefusal::NotFound)
    );

    let other = build_azure_store(&server.source()).unwrap();
    other.get(&path).unwrap();
    assert_eq!(server.tokens_issued(), 1, "one for both stores");
    let label = server.label();
    let requests = crate::requests_to(|host| host == label);
    assert_eq!(requests.len(), 1, "one series per container");
    assert_eq!(requests[0].limit, crate::bucket::S3_INITIAL_LIMIT);
}

/// Reads go on across several tokens' lives and none is refused.
#[tokio::test(flavor = "multi_thread")]
async fn reads_outlive_their_tokens_without_a_refusal() {
    let server = BlobServer::new();
    server.set_token_life(Duration::from_secs(4));
    server.put("a", *b"a");
    let store = build_azure_store(&server.source()).unwrap();
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(7) {
        store.get(&ObjectPath::from("a")).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(server.refusals(), 0);
    assert!(server.tokens_issued() >= 2);
}

/// A token the container refuses, and one the endpoint does not give, are
/// `Unavailable` for every kind of read, with a WARN; the token is in no
/// log line and no error.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_or_missing_token_is_unavailable_and_logged() {
    let path = ObjectPath::from("a");
    let unavailable = |store: &DataStore| {
        let reads = [
            store.get(&path).map(drop),
            store.get_range(&path, 0..1).map(drop),
            store.head(&path).map(drop),
            store.list(&path).map(drop),
            store.get_or_refusal(&path, None).map(drop),
            store.get_range_or_refusal(&path, 0..1).map(drop),
            store.head_or_refusal(&path).map(drop),
        ];
        for read in reads {
            let error = read.unwrap_err();
            assert!(matches!(error, DataServerError::Unavailable(_)), "{error}");
            assert!(!error.to_string().contains(TOKEN_SECRET), "{error}");
        }
    };

    let log = JsonLog::default();
    let _default = tracing::subscriber::set_default(log.subscriber());
    let server = BlobServer::new();
    server.put("a", *b"a");
    let store = build_azure_store(&server.source()).unwrap();
    store.get(&path).unwrap();
    server.revoke_tokens();
    unavailable(&store);
    assert_eq!(server.tokens_issued(), 1, "a new token is kept a while");
    assert_eq!(server.refusals(), 7, "a refusal is not retried");
    let warned = warnings(&log);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("SAS token was refused"), "{warned:?}");

    let server = BlobServer::new();
    server.fail_tokens(Some("403 Forbidden"));
    unavailable(&build_azure_store(&server.source()).unwrap());
    assert!(server.take_requests().is_empty(), "no read without a token");
}

/// The container is backed off as a bucket: its 503s count, cut its limit
/// and pace it.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_container_backs_off() {
    let server = BlobServer::new();
    server.fail_blobs(Some("503 The server is busy"));
    let source = server.source();
    let store = build_azure_store(&source).unwrap();
    let _quick = crate::test_util::quick_container_backoff(&source);
    let path = ObjectPath::from("a");
    assert!(!store.back_off().unwrap().backing_off);
    let error = store.get(&path).unwrap_err();
    assert!(matches!(error, DataServerError::Unavailable(_)), "{error}");
    let back_off = store.back_off().unwrap();
    assert!(back_off.backing_off);
    assert_eq!(back_off.throttled, 7, "one per attempt");
    let label = server.label();
    let requests = crate::requests_to(|host| host == label);
    assert!(requests[0].limit < crate::bucket::S3_INITIAL_LIMIT);
}

/// A redirect is not followed: it would carry the token's URL to another
/// host in a `Referer`.
#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_is_not_followed() {
    let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let status: &'static str = Box::leak(
        format!(
            "302 Found\r\nLocation: http://{}/x",
            elsewhere.local_addr().unwrap()
        )
        .into_boxed_str(),
    );
    let server = BlobServer::new();
    server.fail_blobs(Some(status));
    let store = build_azure_store(&server.source()).unwrap();
    assert!(store.get(&ObjectPath::from("a")).is_err());
    assert!(elsewhere.accept().is_err(), "nobody connected");
}
