use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;

use object_store::memory::InMemory;
use object_store::ObjectStoreExt;

use super::*;
use crate::discovery::{scan_remote, FilenameMatcher, ScanSpec};
use crate::test_store::{JsonLog, QUICK_S3_RETRY};
use crate::test_util::listing_ceiling;
use crate::DataStore;

const ANY: u64 = u64::MAX;

async fn put(store: &InMemory, key: &str) {
    store.put(&Path::from(key), "x".into()).await.unwrap();
}

/// A remote store labelled `label`, reading for a collection of that name,
/// over an in-memory one holding `keys`.
async fn remote(label: &str, keys: &[&str]) -> (Arc<InMemory>, DataStore) {
    let inner = Arc::new(InMemory::new());
    for key in keys {
        put(&inner, key).await;
    }
    let store = DataStore::remote(inner.clone(), label).for_collection(label);
    (inner, store)
}

/// The refusals counted for collection `id`, as `(limit, count)`.
fn refused(id: &str) -> Vec<(&'static str, u64)> {
    refused_listings()
        .into_iter()
        .filter(|refused| refused.collection.as_deref() == Some(id))
        .map(|refused| (refused.limit, refused.count))
        .collect()
}

/// The refusal WARNs `polls` logs.
fn warnings(polls: impl FnOnce()) -> Vec<String> {
    let log = JsonLog::default();
    tracing::subscriber::with_default(log.subscriber(), polls);
    log.lines()
        .iter()
        .filter(|line| line["level"] == "WARN")
        .map(|line| line["message"].as_str().unwrap().to_string())
        .collect()
}

/// A listing at the ceiling is whole and one entry more is an error, not a
/// shorter listing. Polling it again logs nothing until the prefix has
/// listed again; each refusal is counted.
#[tokio::test(flavor = "multi_thread")]
async fn one_entry_over_the_ceiling_is_refused_and_logged_once() {
    let id = "ceiling-once";
    let _ceiling = listing_ceiling(id, 3, ANY);
    let (inner, store) = remote(id, &["d/1", "d/2", "d/3"]).await;
    let prefix = Path::from("d");
    assert_eq!(store.list(&prefix).unwrap().len(), 3);

    put(&inner, "d/4").await;
    let poll = || store.list(&prefix).unwrap_err().to_string();
    let logged = warnings(|| {
        for _ in 0..3 {
            let error = poll();
            assert!(error.contains("over 3 entries"), "{error}");
        }
    });
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("`d` in ceiling-once"), "{logged:?}");
    assert!(logged[0].contains("over 3 entries"), "{logged:?}");
    assert_eq!(refused(id), [("entries", 3)]);

    inner.delete(&Path::from("d/4")).await.unwrap();
    assert_eq!(store.list(&prefix).unwrap().len(), 3);
    put(&inner, "d/5").await;
    assert_eq!(warnings(|| drop(poll())).len(), 1);

    forget_refused_listings([id]);
    assert_eq!(refused(id), []);
}

/// The scan reports the prefix over the ceiling as failed and keeps the
/// others' files.
#[tokio::test(flavor = "multi_thread")]
async fn a_scan_fails_only_the_prefix_over_the_ceiling() {
    let id = "ceiling-scan";
    let _ceiling = listing_ceiling(id, 2, ANY);
    let keys = [
        "a/f_20261227T0000.h5",
        "b/f_20261228T0000.h5",
        "b/f_20261228T0005.h5",
        "b/f_20261228T0010.h5",
    ];
    let (_inner, store) = remote(id, &keys).await;
    let matcher = FilenameMatcher::from_template("f_%Y%m%dT%H%M.h5").unwrap();
    let prefixes = [Path::from("a"), Path::from("b")];
    let scan = scan_remote(&store, &prefixes, &ScanSpec::new(&matcher, "t")).unwrap();
    assert_eq!(scan.entries.len(), 1);
    let (failed, summary) = scan.failures().unwrap();
    assert_eq!(failed, 1);
    assert!(summary.starts_with("'b': "), "{summary}");
}

/// One level of a prefix counts its folders as well; a local store has no
/// ceiling.
#[tokio::test(flavor = "multi_thread")]
async fn one_level_is_held_to_the_ceiling_and_a_local_store_to_none() {
    let id = "ceiling-dir";
    let _ceiling = listing_ceiling(id, 2, ANY);
    let (inner, store) = remote(id, &["d/1", "d/a/1", "d/b/1"]).await;
    let error = store.list_dir(&Path::from("d")).unwrap_err().to_string();
    assert!(error.contains("over 2 entries"), "{error}");

    let local = DataStore::new(inner);
    assert_eq!(local.list(&Path::from("d")).unwrap().len(), 3);
}

/// A server handing each request's head to `answer`, which writes the
/// response; the connection closes after it.
fn server(answer: impl Fn(&str, &mut TcpStream) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut head = Vec::new();
            let mut buf = [0; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            answer(&String::from_utf8_lossy(&head), &mut stream);
        }
    });
    host
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let length = body.len();
    let _ = stream.write_all(
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
            .as_bytes(),
    );
}

/// An S3 bucket whose listing never ends, three keys a page, and the pages
/// it has served.
fn endless_bucket() -> (String, Arc<AtomicUsize>) {
    let pages = Arc::new(AtomicUsize::new(0));
    let served = pages.clone();
    let host = server(move |_, stream| {
        let page = served.fetch_add(1, Ordering::SeqCst);
        let keys: String = (0..3)
            .map(|i| {
                format!(
                    "<Contents><Key>d/{page:04}{i}</Key><Size>1</Size>\
                     <LastModified>2026-12-27T00:00:00.000Z</LastModified></Contents>"
                )
            })
            .collect();
        let body = format!(
            "<ListBucketResult><IsTruncated>true</IsTruncated>{keys}\
             <NextContinuationToken>t{page}</NextContinuationToken></ListBucketResult>"
        );
        respond(stream, "200 OK", &body);
    });
    (host, pages)
}

fn bucket(host: &str, id: &str) -> DataStore {
    crate::s3_store_from_parts(&format!("http://{host}"), "bucket", QUICK_S3_RETRY)
        .unwrap()
        .for_collection(id)
}

/// The ceiling falls inside the second page: no third is asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_paged_listing_stops_at_the_page_that_crosses_the_ceiling() {
    let (host, pages) = endless_bucket();
    let _ceiling = listing_ceiling(&format!("{host}/bucket"), 4, ANY);
    let store = bucket(&host, "ceiling-paged");
    let error = store.list(&Path::from("d")).unwrap_err().to_string();
    assert!(error.contains("over 4 entries"), "{error}");
    assert_eq!(pages.load(Ordering::SeqCst), 2);
}

/// object_store collects every page of a one-level listing before it
/// answers: the bytes of the pages together stop it.
#[tokio::test(flavor = "multi_thread")]
async fn pages_add_up_to_the_byte_ceiling() {
    let (host, pages) = endless_bucket();
    let _ceiling = listing_ceiling(&format!("{host}/bucket"), usize::MAX, 1000);
    let store = bucket(&host, "ceiling-bytes");
    let error = store.list_dir(&Path::from("d")).unwrap_err().to_string();
    assert!(error.contains("over 1000 bytes"), "{error}");
    let read = pages.load(Ordering::SeqCst);
    assert!((2..=4).contains(&read), "{read} pages");
    assert_eq!(refused("ceiling-bytes"), [("bytes", 1)]);
}

/// A `PROPFIND` reply for `files` files under `/d/`.
fn multistatus(files: usize) -> String {
    let files: String = (0..files)
        .map(|i| {
            format!(
                "<D:response><D:href>/d/{i}</D:href><D:propstat><D:prop>\
                 <D:getlastmodified>Sun, 27 Dec 2026 00:00:00 GMT</D:getlastmodified>\
                 <D:getcontentlength>1</D:getcontentlength><D:resourcetype/></D:prop>\
                 <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            )
        })
        .collect();
    format!("<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">{files}</D:multistatus>")
}

/// A WebDAV reply without end is cut off while it streams, one declared
/// over the ceiling is refused before it is read, both without a retry, and
/// one under it lists. A file's GET is not held to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_propfind_reply_is_held_to_the_byte_ceiling() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let host = server(move |head, stream| {
        if head.starts_with("GET ") {
            return respond(stream, "200 OK", &"x".repeat(8000));
        }
        assert!(head.starts_with("PROPFIND "), "{head}");
        seen.fetch_add(1, Ordering::SeqCst);
        if head.contains(" /d ") {
            return respond(stream, "207 Multi-Status", &multistatus(3));
        }
        if head.contains(" /declared ") {
            let _ = stream
                .write_all(b"HTTP/1.1 207 Multi-Status\r\nContent-Length: 9999999999999\r\n\r\n<");
            // Held open: a client waiting for the body would hang.
            let _ = stream.read(&mut [0]);
            return;
        }
        let _ =
            stream.write_all(b"HTTP/1.1 207 Multi-Status\r\nTransfer-Encoding: chunked\r\n\r\n");
        let chunk = format!("400\r\n{}\r\n", "x".repeat(0x400));
        while stream.write_all(chunk.as_bytes()).is_ok() {}
    });
    let _ceiling = listing_ceiling(&host, usize::MAX, 4000);
    let (store, _) = crate::build_http_store(&format!("http://{host}/")).unwrap();
    let store = store.for_collection("ceiling-dav");

    assert_eq!(store.list(&Path::from("d")).unwrap().len(), 3);
    assert_eq!(store.get(&Path::from("file")).unwrap().len(), 8000);
    for prefix in ["endless", "declared"] {
        let error = store.list(&Path::from(prefix)).unwrap_err().to_string();
        assert!(error.contains("over 4000 bytes"), "{prefix}: {error}");
    }
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(refused("ceiling-dav"), [("bytes", 2)]);
}

/// A refusal is the first source's answer: its fallback, which holds the
/// same files, is not listed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_listing_does_not_fail_over() {
    let _ceiling = listing_ceiling("ceiling-first", 1, ANY);
    let (_first, primary) = remote("ceiling-first", &["d/1", "d/2"]).await;
    let (_second, fallback) = remote("ceiling-second", &["d/1", "d/2"]).await;
    let store = primary.with_fallback(fallback);
    let error = store.list(&Path::from("d")).unwrap_err().to_string();
    assert!(error.contains("over 1 entries"), "{error}");
    assert_eq!(refused("ceiling-first"), [("entries", 1)]);
}
