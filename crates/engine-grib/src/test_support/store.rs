//! Instrumented store shared by discovery and query tests.

use ds_storage::object_store::{self, memory::InMemory, path::Path, ObjectStore};
use futures::stream::{BoxStream, TryStreamExt};
use std::collections::{BTreeMap, HashSet};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};
use std::time::Duration;

#[derive(Debug, Default)]
pub struct Reads {
    pub attempts: BTreeMap<String, usize>,
    pub completed: Vec<String>,
    pub fail_once: HashSet<String>,
    /// Paths whose every GET fails as a bucket that kept answering
    /// `503 SlowDown` through object_store's retries does (#1355).
    pub throttled: HashSet<String>,
    /// Paths whose GETs wait and never go out, as at a host that holds its
    /// requests back (#1676).
    pub unsent: HashSet<String>,
    /// Paths whose GETs answer the object at another path, listed as they
    /// were: a body cut short under an unchanged listing.
    pub instead: BTreeMap<String, String>,
    pub ranges: Vec<(String, Option<object_store::GetRange>)>,
    /// The thread each instrumented GET ran on, in `ranges` order.
    pub threads: Vec<String>,
    /// The prefix of every LIST, in order.
    pub lists: Vec<String>,
}

#[derive(Debug)]
pub struct TestStore {
    pub inner: InMemory,
    pub reads: Mutex<Reads>,
    pub active: AtomicUsize,
    pub peak: AtomicUsize,
    pub heads: AtomicUsize,
    pub allow_heads: bool,
    pub delay: Duration,
    pub delays: BTreeMap<String, Duration>,
    pub suffix: &'static str,
    /// The bucket a throttled read reports its `SlowDown` to, as the last
    /// attempt's answer would through a store's transport (#1530).
    pub bucket: Option<ds_storage::test_util::ThrottledBucket>,
    /// The size LIST and HEAD state for a path, whatever its object holds.
    pub stated_sizes: BTreeMap<String, u64>,
    /// Every LIST fails, as during an outage of the store.
    pub fail_lists: bool,
}

impl Default for TestStore {
    fn default() -> Self {
        Self {
            inner: InMemory::new(),
            reads: Mutex::default(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            heads: AtomicUsize::new(0),
            allow_heads: false,
            delay: Duration::ZERO,
            delays: BTreeMap::new(),
            suffix: ".idx",
            bucket: None,
            stated_sizes: BTreeMap::new(),
            fail_lists: false,
        }
    }
}

struct InFlight<'a>(&'a AtomicUsize);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl std::fmt::Display for TestStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GRIB scan test store")
    }
}

#[async_trait::async_trait]
impl ObjectStore for TestStore {
    async fn get_opts(
        &self,
        path: &Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        if options.head {
            assert!(
                self.allow_heads,
                "scanning must not HEAD each index or data file"
            );
            self.heads.fetch_add(1, Ordering::SeqCst);
            let mut result = self.inner.get_opts(path, options).await?;
            if let Some(&size) = self.stated_sizes.get(path.as_ref()) {
                result.meta.size = size;
            }
            return Ok(result);
        }
        if !path.as_ref().ends_with(self.suffix) {
            return self.inner.get_opts(path, options).await;
        }
        if self.reads.lock().unwrap().unsent.contains(path.as_ref()) {
            return std::future::pending().await;
        }
        let fail = {
            let mut reads = self.reads.lock().unwrap();
            *reads.attempts.entry(path.to_string()).or_default() += 1;
            reads.ranges.push((path.to_string(), options.range.clone()));
            let thread = std::thread::current();
            reads
                .threads
                .push(thread.name().unwrap_or_default().to_owned());
            reads.fail_once.remove(path.as_ref())
        };
        let throttled = self.reads.lock().unwrap().throttled.contains(path.as_ref());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _active = InFlight(&self.active);
        self.peak.fetch_max(active, Ordering::SeqCst);
        // Suspend even for zero latency, exposing actual overlapping GETs.
        // Delay the first path further to force completion out of input order.
        for _ in 0..if path.as_ref() == "f000.idx" { 10 } else { 1 } {
            tokio::task::yield_now().await;
        }
        let delay = self
            .delays
            .get(path.as_ref())
            .copied()
            .unwrap_or(self.delay);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let result = if fail {
            Err(object_store::Error::Generic {
                store: "scan test",
                source: std::io::Error::other("transient index failure").into(),
            })
        } else if throttled {
            if let Some(bucket) = &self.bucket {
                bucket.slow_down();
            }
            // object_store's wording for the last answer, which ds-storage
            // reads the status from.
            Err(object_store::Error::Generic {
                store: "S3",
                source: "Server returned non-2xx status code: 503 Service Unavailable: \
                         <Error><Code>SlowDown</Code></Error>"
                    .into(),
            })
        } else {
            let instead = self
                .reads
                .lock()
                .unwrap()
                .instead
                .get(path.as_ref())
                .cloned();
            let path = instead.map_or_else(|| path.clone(), Path::from);
            self.inner.get_opts(&path, options).await
        };
        self.reads.lock().unwrap().completed.push(path.to_string());
        result
    }

    async fn put_opts(
        &self,
        path: &Path,
        payload: object_store::PutPayload,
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

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(paths)
    }

    fn list(
        &self,
        prefix: Option<&Path>,
    ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
        self.reads
            .lock()
            .unwrap()
            .lists
            .push(prefix.map(ToString::to_string).unwrap_or_default());
        if self.fail_lists {
            return Box::pin(futures::stream::once(async {
                Err(object_store::Error::Generic {
                    store: "scan test",
                    source: std::io::Error::other("the store is down").into(),
                })
            }));
        }
        let sizes = self.stated_sizes.clone();
        Box::pin(self.inner.list(prefix).map_ok(move |mut meta| {
            if let Some(&size) = sizes.get(meta.location.as_ref()) {
                meta.size = size;
            }
            meta
        }))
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

/// Copy each file below `dir` into `store`, keyed by its path below `dir`,
/// unless the store holds it as it is: an unchanged file keeps its version,
/// as in a bucket.
pub fn mirror(dir: &std::path::Path, store: &TestStore) {
    use object_store::ObjectStoreExt;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let key = Path::from(path.strip_prefix(dir).unwrap().to_str().unwrap());
            let bytes = std::fs::read(&path).unwrap();
            crate::runtime::run_fetches(async {
                let held = match store.inner.get(&key).await {
                    Ok(held) => Some(held.bytes().await?),
                    Err(_) => None,
                };
                if held.as_deref() != Some(&bytes[..]) {
                    store.inner.put(&key, bytes.into()).await?;
                }
                Ok::<_, object_store::Error>(())
            })
            .unwrap();
        }
    }
}

/// The prefixes `store` listed and the indexes it was asked for since the
/// last call: one poll's.
pub fn poll_reads(store: &TestStore) -> (Vec<String>, Vec<String>) {
    let mut reads = store.reads.lock().unwrap();
    let gets = std::mem::take(&mut reads.ranges)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    (std::mem::take(&mut reads.lists), gets)
}
