//! Object stores for tests: one that instruments LISTs, for the concurrent
//! listing and catalog scan tests; one that answers HEADs from
//! scripted metadata, for the template prober and request limit tests; and
//! one whose GETs advertise a scripted size, for the caps of whole-object
//! reads. Also a one-object HTTP
//! server and a JSON log sink, for the range read and `storage` span tests.
//! The store whose GET bodies stall, for the fetch budget tests, is
//! [`crate::test_util::StalledBody`], and the one whose GETs are slow, for
//! the batched range read tests, [`crate::test_util::SlowReads`]: other
//! crates' tests use them too.

use std::collections::{BTreeMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::stream::BoxStream;
use futures::StreamExt;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt, PutPayload};

/// Wraps [`InMemory`]: every LIST sleeps for `delay` (or its prefix's entry
/// in `delays`) while it counts as in flight, and a prefix in `failing`
/// fails to list.
#[derive(Debug, Default)]
pub(crate) struct ListProbe {
    pub inner: InMemory,
    pub delay: Duration,
    pub delays: BTreeMap<String, Duration>,
    pub failing: HashSet<String>,
    /// LISTs in flight now, and the most there ever were.
    pub active: Arc<AtomicUsize>,
    pub peak: Arc<AtomicUsize>,
    /// Every prefix listed, in the order the LISTs started.
    pub listed: Arc<Mutex<Vec<String>>>,
}

impl ListProbe {
    /// Store a one-byte object under each key.
    pub async fn with_objects(self, keys: &[&str]) -> Self {
        for key in keys {
            self.inner
                .put(&Path::from(*key), PutPayload::from_static(b"x"))
                .await
                .unwrap();
        }
        self
    }

    /// Store an object of `size` bytes under `key`.
    pub async fn with_object_of_size(self, key: &str, size: usize) -> Self {
        self.inner
            .put(&Path::from(key), PutPayload::from(vec![0u8; size]))
            .await
            .unwrap();
        self
    }
}

impl std::fmt::Display for ListProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ListProbe")
    }
}

#[async_trait::async_trait]
impl ObjectStore for ListProbe {
    async fn put_opts(
        &self,
        path: &Path,
        payload: PutPayload,
        options: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(path, payload, options).await
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        options: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(path, options).await
    }

    async fn get_opts(
        &self,
        path: &Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.inner.get_opts(path, options).await
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(paths)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let name = prefix.map(Path::to_string).unwrap_or_default();
        let delay = self.delays.get(&name).copied().unwrap_or(self.delay);
        let fail = self.failing.contains(&name);
        let inner = self.inner.list(prefix);
        let (active, peak, listed) = (self.active.clone(), self.peak.clone(), self.listed.clone());
        futures::stream::once(async move {
            listed.lock().unwrap().push(name);
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            let objects: Vec<_> = if fail {
                vec![Err(object_store::Error::Generic {
                    store: "ListProbe",
                    source: "partition unavailable".into(),
                })]
            } else {
                inner.collect().await
            };
            active.fetch_sub(1, Ordering::SeqCst);
            futures::stream::iter(objects)
        })
        .flatten()
        .boxed()
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Size and `Last-Modified` per key.
type Metadata = BTreeMap<String, (u64, Option<DateTime<Utc>>)>;

/// Answers HEADs, and GETs with an empty body, from scripted metadata: a
/// key without an entry in `objects` is NotFound, a key in `failing` fails,
/// and a key in `forbidden` is a permission refusal (an S3 403).
/// A key with a `bodies` entry (a THREDDS catalog) is GET as that body.
/// Records every key HEADed and every key GET, counts every GET, and counts
/// the operations in flight while each sleeps `delay`.
#[derive(Debug, Default)]
pub(crate) struct MetaStore {
    pub objects: Mutex<Metadata>,
    pub bodies: Mutex<BTreeMap<String, bytes::Bytes>>,
    pub failing: Mutex<HashSet<String>>,
    pub forbidden: Mutex<HashSet<String>>,
    pub headed: Mutex<Vec<String>>,
    pub fetched: Mutex<Vec<String>>,
    pub delay: Duration,
    /// GETs (not HEADs) asked for.
    pub gets: Arc<AtomicUsize>,
    pub active: Arc<AtomicUsize>,
    pub peak: Arc<AtomicUsize>,
}

impl MetaStore {
    pub fn set(&self, key: &str, size: u64, last_modified: Option<DateTime<Utc>>) {
        self.objects
            .lock()
            .unwrap()
            .insert(key.to_string(), (size, last_modified));
    }

    /// Serve `body` at `key`, in place of what was there.
    pub fn put_body(&self, key: &str, body: impl Into<bytes::Bytes>) {
        let body = body.into();
        self.set(key, body.len() as u64, None);
        self.bodies.lock().unwrap().insert(key.to_string(), body);
    }

    pub fn remove(&self, key: &str) {
        self.objects.lock().unwrap().remove(key);
        self.bodies.lock().unwrap().remove(key);
    }

    /// The keys HEADed since the last call, sorted.
    pub fn take_headed(&self) -> Vec<String> {
        let mut headed = std::mem::take(&mut *self.headed.lock().unwrap());
        headed.sort();
        headed
    }

    /// The keys GET since the last call, sorted.
    pub fn take_fetched(&self) -> Vec<String> {
        let mut fetched = std::mem::take(&mut *self.fetched.lock().unwrap());
        fetched.sort();
        fetched
    }
}

impl std::fmt::Display for MetaStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MetaStore")
    }
}

#[async_trait::async_trait]
impl ObjectStore for MetaStore {
    async fn put_opts(
        &self,
        _path: &Path,
        _payload: PutPayload,
        _options: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        unimplemented!("MetaStore is read-only")
    }

    async fn put_multipart_opts(
        &self,
        _path: &Path,
        _options: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        unimplemented!("MetaStore is read-only")
    }

    async fn get_opts(
        &self,
        path: &Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        let key = path.to_string();
        if options.head {
            self.headed.lock().unwrap().push(key.clone());
        } else {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.fetched.lock().unwrap().push(key.clone());
        }
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.failing.lock().unwrap().contains(&key) {
            return Err(object_store::Error::Generic {
                store: "MetaStore",
                source: "server unavailable".into(),
            });
        }
        if self.forbidden.lock().unwrap().contains(&key) {
            return Err(object_store::Error::PermissionDenied {
                path: key,
                source: "access denied".into(),
            });
        }
        let Some((size, last_modified)) = self.objects.lock().unwrap().get(&key).copied() else {
            return Err(object_store::Error::NotFound {
                path: key,
                source: "absent".into(),
            });
        };
        let body = match options.head {
            true => None,
            false => self.bodies.lock().unwrap().get(&key).cloned(),
        };
        let range = 0..body.as_ref().map_or(0, |body| body.len() as u64);
        let payload = match body {
            Some(body) => futures::stream::once(async move { Ok(body) }).boxed(),
            None => futures::stream::empty().boxed(),
        };
        Ok(object_store::GetResult {
            payload: object_store::GetResultPayload::Stream(payload),
            meta: ObjectMeta {
                location: path.clone(),
                last_modified: last_modified.unwrap_or(DateTime::UNIX_EPOCH),
                size,
                e_tag: None,
                version: None,
            },
            range,
            attributes: Default::default(),
            extensions: Default::default(),
        })
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        paths.boxed()
    }

    fn list(&self, _prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        futures::stream::empty().boxed()
    }

    async fn list_with_delimiter(
        &self,
        _prefix: Option<&Path>,
    ) -> object_store::Result<object_store::ListResult> {
        unimplemented!("MetaStore does not list")
    }

    async fn copy_opts(
        &self,
        _from: &Path,
        _to: &Path,
        _options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        unimplemented!("MetaStore is read-only")
    }
}

/// Answers a HEAD of any key with `head_size` bytes, and a GET with a
/// response advertising `get_size` bytes whose body is `frames`, one frame
/// at a time, counting the frames a reader takes: for the caps of the
/// whole-object reads, a GET and a HEAD that disagree, and a GET whose
/// advertised size and body disagree.
#[derive(Debug, Default)]
pub(crate) struct Advertising {
    pub head_size: u64,
    pub get_size: u64,
    pub frames: Vec<&'static [u8]>,
    /// Body frames handed to a reader.
    pub frames_read: Arc<AtomicUsize>,
}

impl std::fmt::Display for Advertising {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Advertising")
    }
}

#[async_trait::async_trait]
impl ObjectStore for Advertising {
    async fn put_opts(
        &self,
        _path: &Path,
        _payload: PutPayload,
        _options: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        unimplemented!("Advertising is read-only")
    }

    async fn put_multipart_opts(
        &self,
        _path: &Path,
        _options: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        unimplemented!("Advertising is read-only")
    }

    async fn get_opts(
        &self,
        path: &Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        let (size, payload) = match options.head {
            true => (self.head_size, futures::stream::empty().boxed()),
            false => {
                let read = self.frames_read.clone();
                let frames = self.frames.clone().into_iter().map(move |frame| {
                    read.fetch_add(1, Ordering::SeqCst);
                    Ok(bytes::Bytes::from_static(frame))
                });
                (self.get_size, futures::stream::iter(frames).boxed())
            }
        };
        Ok(object_store::GetResult {
            payload: object_store::GetResultPayload::Stream(payload),
            meta: ObjectMeta {
                location: path.clone(),
                last_modified: DateTime::UNIX_EPOCH,
                size,
                e_tag: None,
                version: None,
            },
            range: 0..size,
            attributes: Default::default(),
            extensions: Default::default(),
        })
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        paths.boxed()
    }

    fn list(&self, _prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        futures::stream::empty().boxed()
    }

    async fn list_with_delimiter(
        &self,
        _prefix: Option<&Path>,
    ) -> object_store::Result<object_store::ListResult> {
        unimplemented!("Advertising does not list")
    }

    async fn copy_opts(
        &self,
        _from: &Path,
        _to: &Path,
        _options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        unimplemented!("Advertising is read-only")
    }
}

/// An S3 store's retries in tests (#1355): three, a millisecond or two
/// apart, where [`crate::S3_RETRY`] waits seconds.
pub(crate) const QUICK_S3_RETRY: object_store::RetryConfig = object_store::RetryConfig {
    backoff: object_store::BackoffConfig {
        init_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(2),
        base: 2.0,
    },
    max_retries: 3,
    retry_timeout: Duration::from_secs(10),
};

/// The object a [`RangeServer`] serves.
#[derive(Debug)]
pub(crate) struct RangeObject {
    /// Where: `/object`, or `/bucket/object` for an S3 store's path-style
    /// request.
    pub path: String,
    pub body: Vec<u8>,
    pub last_modified: DateTime<Utc>,
    /// Answer a GET whatever its `If-Unmodified-Since`, as a server that
    /// does not implement it would.
    pub ignore_preconditions: bool,
    /// Answer every request for the object with this status line instead,
    /// such as `403 Forbidden`.
    pub status: Option<&'static str>,
    /// Answer the next requests for the object with these status lines,
    /// one each, such as `429 Too Many Requests`, then serve it again. A
    /// status line may carry header lines after it:
    /// `429 Too Many Requests\r\nRetry-After: 1`.
    pub fail_next: VecDeque<&'static str>,
    /// The head of the last request, lowercased.
    pub last_request: String,
}

/// A one-object HTTP/1.1 server on 127.0.0.1, for the range read tests:
/// HEAD and ranged GET (206) of the object, at `/object` unless the test
/// moves it, whatever the query string, a 412 when the object was modified
/// after a request's `If-Unmodified-Since`, a 416 for a range starting
/// past its end, and a 404 for any other path. One connection at a time,
/// each closed after its response.
pub(crate) struct RangeServer {
    pub url: String,
    pub object: Arc<Mutex<RangeObject>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl RangeServer {
    pub fn new(body: &[u8], last_modified: DateTime<Utc>) -> Self {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let object = Arc::new(Mutex::new(RangeObject {
            path: "/object".to_string(),
            body: body.to_vec(),
            last_modified,
            ignore_preconditions: false,
            status: None,
            fail_next: VecDeque::new(),
            last_request: String::new(),
        }));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (serving, stopping) = (object.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("accept: {e}"),
                };
                // macOS hands an accepted socket the listener's O_NONBLOCK.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                let response = respond(&mut serving.lock().unwrap(), &request);
                stream.write_all(&response).unwrap();
            }
        });
        Self {
            url,
            object,
            stop,
            worker: Some(worker),
        }
    }

    /// Replace the object.
    pub fn replace(&self, body: &[u8], last_modified: DateTime<Utc>) {
        let mut object = self.object.lock().unwrap();
        object.body = body.to_vec();
        object.last_modified = last_modified;
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

/// The response to one lowercased request head.
fn respond(object: &mut RangeObject, request: &str) -> Vec<u8> {
    const HTTP_DATE: &str = "%a, %d %b %Y %H:%M:%S GMT";
    object.last_request = request.to_string();
    let mut fields = request.split_whitespace();
    let (method, target) = (fields.next().unwrap(), fields.next().unwrap());
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let header = |name: &str| {
        request
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
    };
    let status =
        |code: &str| format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    if path != object.path {
        return status("404 Not Found").into_bytes();
    }
    if let Some(code) = object.fail_next.pop_front().or(object.status) {
        return status(code).into_bytes();
    }
    let unmodified_since =
        header("if-unmodified-since").and_then(|date| DateTime::parse_from_rfc2822(date).ok());
    if !object.ignore_preconditions
        && unmodified_since.is_some_and(|since| object.last_modified > since)
    {
        return status("412 Precondition Failed").into_bytes();
    }
    let modified = object.last_modified.format(HTTP_DATE);
    let total = object.body.len();
    let (code, range, extra) = match header("range").and_then(|r| r.strip_prefix("bytes=")) {
        Some(range) => {
            let (start, end) = range.split_once('-').unwrap();
            let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
            if start >= total {
                return format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .into_bytes();
            }
            let end = end.min(total - 1);
            (
                "206 Partial Content",
                start..end + 1,
                format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
            )
        }
        None => ("200 OK", 0..total, String::new()),
    };
    let body = if method == "head" {
        &[][..]
    } else {
        &object.body[range.clone()]
    };
    let mut response = format!(
        "HTTP/1.1 {code}\r\nContent-Length: {}\r\n{extra}Last-Modified: {modified}\r\n\
         Connection: close\r\n\r\n",
        range.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// A JSON log sink: the lines a JSON `fmt` subscriber writes, as the
/// server's `LOG_FORMAT=json` does, with the list of spans an event is in
/// as well as the current one.
#[derive(Clone, Default)]
pub(crate) struct JsonLog(Arc<Mutex<Vec<u8>>>);

/// Installs a global subscriber that enables nothing, once, so that a capture
/// keeps its lines whatever other tests do meanwhile (#1414).
///
/// tracing decides whether a span or an event is wanted once per callsite,
/// when a thread first reaches it. While the process has one subscriber it
/// asks only that thread's default, so a test with no subscriber reaching a
/// callsite first during a capture on another thread turns the callsite off
/// for the capture, until the next subscriber is created. With two it asks
/// them all, and no thread can turn off a callsite a live capture wants. This
/// subscriber is that second one for good, and its `OFF` hint keeps every
/// callsite unreached until the first capture's subscriber is in place.
fn install_second_subscriber() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::level_filters::LevelFilter::OFF)
                .finish(),
        )
        .expect("nothing else sets a global subscriber in these tests");
    });
}

impl JsonLog {
    /// A subscriber writing to this sink, at INFO and above.
    pub fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        install_second_subscriber();
        tracing_subscriber::fmt()
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(true)
            .with_writer(self.clone())
            .finish()
    }

    /// The lines written so far.
    pub fn lines(&self) -> Vec<serde_json::Value> {
        let bytes = self.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl std::io::Write for JsonLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for JsonLog {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}
