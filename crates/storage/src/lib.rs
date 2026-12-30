//! Shared storage abstraction for the data server.
//!
//! Provides a synchronous `DataStore` over the `object_store` crate,
//! supporting local filesystem, S3, Azure Blob, and HTTP backends.

mod admitted;
pub use admitted::Capped;
mod azure;
mod bucket;
pub mod discovery;
mod document;
mod error;
mod fallback;
mod gauge;
mod listing;
mod retryable;
#[cfg(test)]
mod test_store;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
mod throttle;
mod traced;

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use ds_core::error::DataServerError;
use ds_core::redact;
use object_store::path::Path as ObjectPath;
// `get` / `head` / `get_range` are convenience wrappers over `get_opts`, and
// object_store 0.14 moved them out of the `ObjectStore` trait itself into this
// extension trait (keeping `dyn ObjectStore` object-safe with fewer methods).
// They must be in scope even though we only ever hold an `Arc<dyn ObjectStore>`.
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt};
use throttle::Expired;

pub use azure::build_azure_store;
pub use bytes;
pub use error::{is_unavailable_status, StorageError};
pub use fallback::{failovers, forget_failovers, Failovers};
pub use gauge::HostRequests;
pub use listing::{
    forget_refused_listings, refused_listings, RefusedListings, MAX_LISTED_ENTRIES,
    MAX_PAGED_BYTES, MAX_PROPFIND_BYTES,
};
pub use object_store;
pub use retryable::{forget_retryable_responses, retryable_responses, RetryableResponses};
pub use throttle::throttled_answers;

/// Widen a byte range for `object_store`, which switched `get_range` from
/// `Range<usize>` to `Range<u64>` in 0.12 so 32-bit targets can still address
/// large objects. `DataStore`'s own signatures stay `Range<usize>` — every
/// caller computes offsets in `usize` from in-memory structures (COG tile
/// offsets, GRIB message extents), and the widening is lossless on every
/// platform this server builds for.
fn to_u64(range: Range<usize>) -> Range<u64> {
    range.start as u64..range.end as u64
}

/// A background batch of HEADs stops at this many refused in a row by a
/// host that is backing off ([`DataStore::head_many`]). Each was refused
/// through object_store's retries, over 20 s and more, so asking for the
/// rest would only keep the host refusing.
const MAX_REFUSED_PROBES: usize = 3;

/// Why a document could not be read.
enum DocumentError {
    Store(object_store::Error),
    Other(String),
}

impl From<DocumentError> for DataServerError {
    fn from(error: DocumentError) -> Self {
        match error {
            DocumentError::Store(e) => StorageError::from(e).into(),
            DocumentError::Other(why) => DataServerError::Storage(why),
        }
    }
}

/// How long one whole-object fetch may take overall, object_store's own
/// retries included. The caller picks it by where it runs (#1011).
///
/// object_store gives each attempt its own 30 s timeout (its `ClientOptions`
/// default, and what [`build_http_store`]'s client sets). When a body read
/// stalls, that timeout fails the attempt and object_store retries after a
/// short backoff, asking only for the bytes it is still missing. An overall
/// limit of 30 s fires at the same moment as the first attempt's timeout,
/// so the retry never runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchBudget {
    /// A request waits on the fetch: 30 s, or the request deadline when one
    /// is in scope. Every [`DataStore`] method without a budget argument
    /// uses this one.
    Request,
    /// A background fetch on the poll runtime, which nobody waits on:
    /// 120 s. That is room for the first attempt to stall until its 30 s
    /// timeout and for object_store's retry to finish, with margin for one
    /// more. A request deadline in scope still applies.
    Background,
}

impl FetchBudget {
    /// The overall limit when no request deadline is in scope.
    pub const fn timeout(self) -> std::time::Duration {
        match self {
            FetchBudget::Request => DataStore::REQUEST_TIMEOUT,
            FetchBudget::Background => DataStore::BACKGROUND_TIMEOUT,
        }
    }
}

/// Which version of an object a key names, as a HEAD or a GET reports it:
/// its size, its `Last-Modified` and its ETag where the store sends one.
/// With the key it is a file's identity (#1067): a file replaced under the
/// same key has another version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ObjectVersion {
    pub size: u64,
    /// `None` when the store sent no `Last-Modified`, which object_store
    /// reports as the Unix epoch.
    pub last_modified: Option<chrono::DateTime<chrono::Utc>>,
    pub e_tag: Option<String>,
}

impl ObjectVersion {
    /// A version known only by its size, for a caller that compares no
    /// modification time (engine-geotiff's local readiness check).
    pub fn sized(size: u64) -> Self {
        Self {
            size,
            last_modified: None,
            e_tag: None,
        }
    }

    /// Whether a response naming `other` can be this version. The sizes
    /// must be equal; `Last-Modified` and the ETag are compared when both
    /// sides carry one, since a header only one response sent is no
    /// evidence of a change.
    pub fn matches(&self, other: &ObjectVersion) -> bool {
        fn agree<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
        }
        self.size == other.size
            && agree(&self.last_modified, &other.last_modified)
            && agree(&self.e_tag, &other.e_tag)
    }
}

impl From<&ObjectMeta> for ObjectVersion {
    fn from(meta: &ObjectMeta) -> Self {
        Self {
            size: meta.size,
            last_modified: (meta.last_modified != chrono::DateTime::UNIX_EPOCH)
                .then_some(meta.last_modified),
            e_tag: meta.e_tag.clone(),
        }
    }
}

/// What [`DataStore::get_range_if_unmodified`] read.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum RangeRead {
    /// The bytes, from the expected version.
    Read(Bytes),
    /// The key no longer names the expected version: the store answered
    /// 412 Precondition Failed or 404, or its response named another size,
    /// `Last-Modified` or ETag. No bytes are returned.
    Changed,
}

/// Why a store refused a read in a way that no retry of the same read can
/// change (#1074). The `_or_refusal` reads ([`DataStore::get_range_or_refusal`],
/// [`DataStore::get_or_refusal`], [`DataStore::get_ranges_or_refusal`] and
/// their started forms, #1046) answer it as data, not as an error, so a
/// caller tells "the object is gone" or "these credentials may not read it"
/// from "this read failed" without matching error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeRefusal {
    /// 404: no object under the key.
    NotFound,
    /// 401 or 403: the store will not serve the key to these credentials.
    /// Often the credentials or a bucket policy, not this one object.
    Forbidden,
    /// 416, or a response naming a total size that ends before the range:
    /// the object is now shorter than the range, so it was truncated or
    /// replaced.
    Truncated,
}

impl std::fmt::Display for RangeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RangeRefusal::NotFound => "not found",
            RangeRefusal::Forbidden => "forbidden",
            RangeRefusal::Truncated => "shorter than the range",
        })
    }
}

/// What a read that answers a lasting refusal as data read: one range, the
/// whole object, or one buffer per range of several (#1074, #1046).
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ReadAnswer<T = Bytes> {
    /// The bytes read.
    Read(T),
    /// The store refused the read for good.
    Refused(RangeRefusal),
}

/// What [`DataStore::get_range_or_refusal`] read.
pub type RangeAnswer = ReadAnswer<Bytes>;

/// One document [`DataStore::get_documents_on`] gets: the object at `path`,
/// with `query` as its URL's query string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentRequest {
    pub path: ObjectPath,
    pub query: Option<String>,
}

/// What a server answers for a directory ([`DataStore::get_directories`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryPage {
    /// Its page, which need not be a listing.
    Page(Bytes),
    /// There is no such directory (404), or the server says so of one it
    /// does not list.
    Missing,
    /// The server does not show it: any other 4xx, or a redirect.
    Refused,
}

/// A document [`DataStore::get_documents_on`] read, and the version its
/// response named: `Last-Modified` and ETag, where the server sent them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedDocument {
    pub bytes: Bytes,
    pub last_modified: Option<chrono::DateTime<chrono::Utc>>,
    pub e_tag: Option<String>,
}

/// Synchronous wrapper around an `ObjectStore`.
///
/// Methods use `tokio::runtime::Handle::current().block_on()` to bridge
/// async `ObjectStore` operations into synchronous calls. This is safe
/// when called from a thread with access to a tokio runtime handle
/// (e.g., from `spawn_blocking` or during startup).
///
/// Every operation on a remote store runs inside a `storage` span naming
/// the source, the object key and, once [`Self::for_collection`] has named
/// it, the collection (#1233), so object_store's retry lines say where they
/// come from.
#[derive(Clone)]
pub struct DataStore {
    /// The store every operation goes through: for a remote store, its
    /// `base` inside the `storage` span ([`traced`]).
    inner: Arc<dyn ObjectStore>,
    /// `None` for a local or in-memory store, whose `inner` has no span.
    remote: Option<Arc<Remote>>,
    /// The two sources of a store with a fallback
    /// ([`DataStore::with_fallback`]): `inner` is this, and `remote` is
    /// `None`, each source having its own.
    sources: Option<Arc<fallback::Sources>>,
    bytes_read: Arc<AtomicU64>,
}

/// A remote store's store without the `storage` span, what the span
/// names, and the throttle of its host or S3 bucket.
struct Remote {
    /// [`DataStore::with_request_limit`] and [`DataStore::for_collection`]
    /// build on it, so a span never nests in another.
    base: Arc<dyn ObjectStore>,
    labels: traced::Labels,
    /// `None` for a store built elsewhere ([`DataStore::remote`]).
    throttle: Option<Arc<throttle::HostThrottle>>,
}

/// What a store's host, or an S3 store's bucket, has asked for with its
/// throttling answers ([`DataStore::back_off`], #1530): 429 Too Many
/// Requests from an HTTP host, `503 SlowDown` (or a 429) from a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostBackOff {
    /// The throttling answers the host has given, to every store on it,
    /// since the first was built: compare two readings to tell whether it
    /// throttled in between.
    pub throttled: u64,
    /// Whether its requests are paced or paused now: from a throttling
    /// answer until 30 s to 2 min of quiet have taken the pace off, and
    /// while a `Retry-After` lasts. Background work that can wait, such as
    /// a pre-warm, waits for this to clear.
    pub backing_off: bool,
}

impl DataStore {
    /// A store whose operations run in no span of their own: a local or
    /// in-memory one, which never retries.
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        Self::layered(store, None, None, Arc::new(AtomicU64::new(0)))
    }

    /// A store reading a remote `source`, an HTTP server or an S3 bucket:
    /// each operation runs inside a `storage` span with `store = source`.
    /// `source` is what a log line shows, `host[:port]` of a server or
    /// `host[:port]/bucket` of a bucket, so it must carry no credentials
    /// or query string. Every `build_*` function of this crate that makes
    /// a remote store labels it. A store built elsewhere has no host
    /// back-off of this crate's ([`Self::back_off`] is `None`).
    pub fn remote(store: Arc<dyn ObjectStore>, source: &str) -> Self {
        Self::remote_throttled(store, source, None)
    }

    /// [`Self::remote`] of a store whose requests go through `throttle`,
    /// its host's or its bucket's.
    fn remote_throttled(
        store: Arc<dyn ObjectStore>,
        source: &str,
        throttle: Option<Arc<throttle::HostThrottle>>,
    ) -> Self {
        let labels = traced::Labels {
            store: source.into(),
            collection: None,
            background: false,
        };
        Self::layered(store, Some(labels), throttle, Arc::new(AtomicU64::new(0)))
    }

    /// `base`, inside the span `labels` name when there are any, its host
    /// backing off through `throttle`.
    fn layered(
        base: Arc<dyn ObjectStore>,
        labels: Option<traced::Labels>,
        throttle: Option<Arc<throttle::HostThrottle>>,
        bytes_read: Arc<AtomicU64>,
    ) -> Self {
        let Some(labels) = labels else {
            return Self {
                inner: base,
                remote: None,
                sources: None,
                bytes_read,
            };
        };
        Self {
            inner: traced::layer(base.clone(), labels.clone()),
            remote: Some(Arc::new(Remote {
                base,
                labels,
                throttle,
            })),
            sources: None,
            bytes_read,
        }
    }

    /// This store, with `fallback` holding the same objects under the same
    /// keys (#1560): an operation this one cannot serve for now, since its
    /// host or bucket throttles or cannot be reached, goes to `fallback`.
    /// `fallback.rs` has the rules.
    ///
    /// Each source keeps its span, limits and back-off, and the methods
    /// that change a store ([`Self::for_collection`],
    /// [`Self::for_background`], [`Self::with_request_limit`]) change
    /// both. Not for reads that compare versions
    /// ([`Self::get_range_if_unmodified`]): the copies have their own.
    #[must_use]
    pub fn with_fallback(self, fallback: DataStore) -> DataStore {
        let bytes_read = self.bytes_read.clone();
        Self::paired(fallback::Sources::new(self, fallback), bytes_read)
    }

    fn paired(sources: fallback::Sources, bytes_read: Arc<AtomicU64>) -> Self {
        let sources = Arc::new(sources);
        Self {
            inner: sources.clone(),
            remote: None,
            sources: Some(sources),
            bytes_read,
        }
    }

    /// Whether this store has a fallback ([`Self::with_fallback`]). An
    /// object's modification time then depends on which source listed it.
    pub fn has_fallback(&self) -> bool {
        self.sources.is_some()
    }

    /// The throttle of this store's host or bucket, if it has one.
    fn throttle(&self) -> Option<&Arc<throttle::HostThrottle>> {
        self.remote.as_ref()?.throttle.as_ref()
    }

    /// What this store's host, or its S3 bucket, has asked for with its
    /// throttling answers, shared by every store on it (#1530): `None` for
    /// a local or in-memory store, or one built elsewhere. O(1): a counter
    /// and the host's back-off state, no I/O. A store with a fallback backs
    /// off while each of its sources does or cools down after an outage:
    /// until then one of them serves.
    pub fn back_off(&self) -> Option<HostBackOff> {
        if let Some(sources) = &self.sources {
            let (primary, fallback) = (sources.primary.back_off()?, sources.fallback.back_off()?);
            return Some(HostBackOff {
                throttled: primary.throttled + fallback.throttled,
                backing_off: [(&sources.primary, primary), (&sources.fallback, fallback)]
                    .iter()
                    .all(|(store, host)| {
                        host.backing_off || store.throttle().is_some_and(|host| host.cooling_down())
                    }),
            });
        }
        let throttle = self.throttle()?;
        Some(HostBackOff {
            throttled: throttle.answers(),
            backing_off: throttle.backing_off(),
        })
    }

    /// The store without the `storage` span.
    fn base(&self) -> &Arc<dyn ObjectStore> {
        self.remote
            .as_ref()
            .map_or(&self.inner, |remote| &remote.base)
    }

    /// This store, reading for collection `id`: the `storage` span of each
    /// of its operations names `collection = id`. The engine calls it once,
    /// where it builds its store.
    ///
    /// The span is rebuilt on the store under it, never nested in the one
    /// it had, so an operation has exactly one `storage` span. Everything
    /// else is kept: the store, its request limits, and its byte counter.
    /// Two collections calling it on stores [`build_http_store_limited`]
    /// built for one host still share that host's limit. A local or
    /// in-memory store has no span and is returned as it is.
    #[must_use]
    pub fn for_collection(self, id: &str) -> DataStore {
        if let Some(sources) = &self.sources {
            let sources = sources.map(|store| store.for_collection(id));
            return Self::paired(sources, self.bytes_read);
        }
        let Some(remote) = &self.remote else {
            return self;
        };
        let labels = traced::Labels {
            store: remote.labels.store.clone(),
            collection: Some(id.into()),
            background: remote.labels.background,
        };
        Self::layered(
            remote.base.clone(),
            Some(labels),
            remote.throttle.clone(),
            self.bytes_read.clone(),
        )
    }

    /// This store, its reads background work (#1530): polls, scans, ingest
    /// and pre-warms, which no request waits on. They may hold at most half
    /// of a throttling host's or bucket's request limit, so requests always
    /// have room; otherwise they wait their turn for permits and paced
    /// sends as any read does. That wait is limited apart from their
    /// [`FetchBudget`], which starts when a read is sent; one never sent
    /// is `Unavailable`. A read a request may wait on, such as a
    /// fill a request started and left to finish, is no background work,
    /// whatever its [`FetchBudget`]. The store, its limits, its collection
    /// and its byte counter are kept; a local or in-memory store, which no
    /// host limits, is returned as it is.
    #[must_use]
    pub fn for_background(self) -> DataStore {
        if let Some(sources) = &self.sources {
            let sources = sources.map(DataStore::for_background);
            return Self::paired(sources, self.bytes_read);
        }
        let Some(remote) = &self.remote else {
            return self;
        };
        let labels = traced::Labels {
            background: true,
            ..remote.labels.clone()
        };
        Self::layered(
            remote.base.clone(),
            Some(labels),
            remote.throttle.clone(),
            self.bytes_read.clone(),
        )
    }

    /// Whether `self` and `other` read through one store, whatever
    /// collection each names: the stores [`build_http_store_limited`]
    /// built for one host do, and so does a store and the result of
    /// [`Self::for_collection`] on it.
    pub fn same_store(&self, other: &DataStore) -> bool {
        if let (Some(ours), Some(theirs)) = (&self.sources, &other.sources) {
            return ours.primary.same_store(&theirs.primary)
                && ours.fallback.same_store(&theirs.fallback);
        }
        Arc::ptr_eq(self.base(), other.base())
    }

    /// Get the entire contents of an object, under [`FetchBudget::Request`].
    pub fn get(&self, path: &ObjectPath) -> Result<Bytes, DataServerError> {
        self.get_with_budget(path, FetchBudget::Request)
    }

    /// [`Self::get`] under an explicit `budget`. A poll-runtime caller
    /// downloading a whole object passes [`FetchBudget::Background`], so a
    /// stalled attempt is retried instead of failing the fetch.
    pub fn get_with_budget(
        &self,
        path: &ObjectPath,
        budget: FetchBudget,
    ) -> Result<Bytes, DataServerError> {
        let result = self.block_on_result(None, budget, Some(path), self.whole(path, None))?;
        self.bytes_read
            .fetch_add(result.len() as u64, Ordering::Relaxed);
        Ok(result)
    }

    /// The whole object at `path`, body included, in one buffer of the size
    /// its GET advertises, reserved fallibly: a GET advertising more than
    /// `max_bytes` is refused before any of its body is read, and a body
    /// running past what it advertised is refused before the buffer grows
    /// ([`admitted::collect_whole`]).
    async fn whole(
        &self,
        path: &ObjectPath,
        max_bytes: Option<u64>,
    ) -> Result<Bytes, DataServerError> {
        self.whole_capped(path, max_bytes).await?.into_bytes(path)
    }

    /// [`Self::whole`], an object over `max_bytes` told apart from a failed
    /// read.
    async fn whole_capped(
        &self,
        path: &ObjectPath,
        max_bytes: Option<u64>,
    ) -> Result<Capped, DataServerError> {
        let result = self
            .inner
            .get(path)
            .await
            .map_err(|e| DataServerError::from(StorageError::from(e)))?;
        admitted::collect_capped(path, result, max_bytes).await
    }

    /// Get a byte range from an object, under [`FetchBudget::Request`].
    pub fn get_range(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
    ) -> Result<Bytes, DataServerError> {
        self.get_range_with_budget(path, range, FetchBudget::Request)
    }

    /// [`Self::get_range`] under an explicit `budget`. A poll-runtime caller
    /// reading a header before an object is catalogued passes
    /// [`FetchBudget::Background`], so a stalled attempt is retried instead
    /// of leaving the object out until the next poll.
    pub fn get_range_with_budget(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
        budget: FetchBudget,
    ) -> Result<Bytes, DataServerError> {
        let result = self.block_on_with(
            None,
            budget,
            Some(path),
            self.inner.get_range(path, to_u64(range)),
        )?;
        self.bytes_read
            .fetch_add(result.len() as u64, Ordering::Relaxed);
        Ok(result)
    }

    /// Like [`Self::get_range`], but drives the fetch on an explicitly-provided
    /// runtime `Handle` (`handle.block_on`). Use this when calling from a thread
    /// that is **not** a Tokio worker and has no current handle — e.g. a `rayon`
    /// pool worker — so the I/O reuses the main runtime instead of `block_on`'s
    /// `try_current()` fallback that constructs a brand-new `Runtime` per call
    /// (#222). Must NOT be called from within an async task (a running future);
    /// a `spawn_blocking` thread or a rayon worker is fine (`handle.block_on`
    /// is valid there).
    pub fn get_range_on(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
        handle: &tokio::runtime::Handle,
    ) -> Result<Bytes, DataServerError> {
        self.get_range_on_with_budget(path, range, handle, FetchBudget::Request)
    }

    /// [`Self::get_range_on`] under an explicit `budget`. Ingest on the
    /// poll runtime passes [`FetchBudget::Background`]; a read a request
    /// waits on, directly or through a single-flight fill, keeps
    /// [`FetchBudget::Request`]. A request deadline in scope still applies.
    pub fn get_range_on_with_budget(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
        handle: &tokio::runtime::Handle,
        budget: FetchBudget,
    ) -> Result<Bytes, DataServerError> {
        let result = self.block_on_with(Some(handle), budget, Some(path), async {
            self.inner.get_range(path, to_u64(range)).await
        })?;
        self.bytes_read
            .fetch_add(result.len() as u64, Ordering::Relaxed);
        Ok(result)
    }

    /// Several byte `ranges` of one object, one buffer per range in input
    /// order, under [`FetchBudget::Request`]. Each range is a GET of its
    /// own, up to ten at once (object_store's `coalesce_ranges`), and only
    /// ranges that overlap or touch are merged: the caller decides which
    /// near ranges are worth one GET. object_store's own `get_ranges` would
    /// merge any within 1 MiB. A refusal no retry changes is
    /// [`ReadAnswer::Refused`], as in [`Self::get_or_refusal`]: a missing
    /// object, a key these credentials may not read, a range past the end
    /// that the store answers 416. Every other failure, the deadline
    /// included, is an `Err`. A range past the object's end may instead come
    /// back short, so a caller that needs the exact length checks it.
    pub fn get_ranges_or_refusal(
        &self,
        path: &ObjectPath,
        ranges: &[Range<usize>],
    ) -> Result<ReadAnswer<Vec<Bytes>>, DataServerError> {
        self.get_ranges_or_refusal_with(None, path, ranges)
    }

    /// [`Self::get_ranges_or_refusal`] driven on an explicitly-provided
    /// runtime `Handle`, as [`Self::get_or_refusal_on`] is to
    /// [`Self::get_or_refusal`].
    pub fn get_ranges_or_refusal_on(
        &self,
        path: &ObjectPath,
        ranges: &[Range<usize>],
        handle: &tokio::runtime::Handle,
    ) -> Result<ReadAnswer<Vec<Bytes>>, DataServerError> {
        self.get_ranges_or_refusal_with(Some(handle), path, ranges)
    }

    fn get_ranges_or_refusal_with(
        &self,
        handle: Option<&tokio::runtime::Handle>,
        path: &ObjectPath,
        ranges: &[Range<usize>],
    ) -> Result<ReadAnswer<Vec<Bytes>>, DataServerError> {
        let ranges: Vec<Range<u64>> = ranges.iter().cloned().map(to_u64).collect();
        let read = self.ranges_or_refusal(path, &ranges);
        self.block_on_with(handle, FetchBudget::Request, Some(path), read)
    }

    /// The byte `ranges` of the object at `path`, one buffer per range in
    /// input order, or the store's lasting refusal; counted in
    /// [`Self::bytes_read`]. Each range is a GET of its own, up to ten at
    /// once, and only ranges that overlap or touch are merged.
    async fn ranges_or_refusal(
        &self,
        path: &ObjectPath,
        ranges: &[Range<u64>],
    ) -> Result<ReadAnswer<Vec<Bytes>>, object_store::Error> {
        let fetch = |range| self.inner.get_range(path, range);
        let parts = match object_store::coalesce_ranges(ranges, fetch, 0).await {
            Ok(parts) => parts,
            Err(e) => return refusal_or(e),
        };
        let total: usize = parts.iter().map(Bytes::len).sum();
        self.bytes_read.fetch_add(total as u64, Ordering::Relaxed);
        Ok(ReadAnswer::Read(parts))
    }

    /// Like [`Self::get_range`], but a refusal that no retry can change is a
    /// [`RangeAnswer::Refused`] rather than an error (#1074): a missing
    /// object (404), a key these credentials may not read (401/403), and a
    /// range past the object's end (416, or a response whose total size
    /// ends before the range, which object_store would otherwise clamp into
    /// a short success). Every other failure, the deadline included, stays
    /// an `Err`. Under [`FetchBudget::Request`].
    pub fn get_range_or_refusal(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
    ) -> Result<RangeAnswer, DataServerError> {
        self.range_or_refusal(None, path, range)
    }

    /// [`Self::get_range_or_refusal`] driven on an explicitly-provided
    /// runtime `Handle`, as [`Self::get_range_on`] is to [`Self::get_range`].
    pub fn get_range_or_refusal_on(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
        handle: &tokio::runtime::Handle,
    ) -> Result<RangeAnswer, DataServerError> {
        self.range_or_refusal(Some(handle), path, range)
    }

    fn range_or_refusal(
        &self,
        handle: Option<&tokio::runtime::Handle>,
        path: &ObjectPath,
        range: Range<usize>,
    ) -> Result<RangeAnswer, DataServerError> {
        let end = range.end as u64;
        let options = object_store::GetOptions::new().with_range(Some(to_u64(range)));
        let answer = self.block_on_result(handle, FetchBudget::Request, Some(path), async {
            let storage = |e| DataServerError::from(StorageError::from(e));
            let result = match self.inner.get_opts(path, options).await {
                Ok(result) => result,
                Err(e) => {
                    return match error::range_refusal(&e) {
                        Some(refusal) => Ok(RangeAnswer::Refused(refusal)),
                        None => Err(storage(e)),
                    }
                }
            };
            if result.meta.size < end {
                return Ok(RangeAnswer::Refused(RangeRefusal::Truncated));
            }
            Ok(RangeAnswer::Read(result.bytes().await.map_err(storage)?))
        })?;
        if let RangeAnswer::Read(bytes) = &answer {
            self.bytes_read
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(answer)
    }

    /// Read `range` of `path` only if the key still names `version`.
    ///
    /// The GET carries `If-Unmodified-Since` with the version's
    /// `Last-Modified` and, for a strong ETag, `If-Match`, so a store that
    /// honours them answers 412 for a replaced object. The response's own
    /// size (the total from `Content-Range`), `Last-Modified` and ETag are
    /// then compared with `version` ([`ObjectVersion::matches`]), which
    /// catches a store that ignores the preconditions and a replacement
    /// within the same second. Either way, and on a 404, the answer is
    /// [`RangeRead::Changed`] rather than an error, so the caller can drop
    /// what it holds for that version and re-ingest the file. Any other
    /// failure is an `Err`.
    ///
    /// Same runtime rules as [`Self::get_range_with_budget`];
    /// [`Self::get_range_if_unmodified_on`] drives it on a supplied handle.
    pub fn get_range_if_unmodified(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
        version: &ObjectVersion,
        budget: FetchBudget,
    ) -> Result<RangeRead, DataServerError> {
        self.range_if_unmodified(None, path, range, version, budget)
    }

    /// [`Self::get_range_if_unmodified`] driven on an explicitly-provided
    /// runtime `Handle`, as [`Self::get_range_on`] is to
    /// [`Self::get_range`].
    pub fn get_range_if_unmodified_on(
        &self,
        path: &ObjectPath,
        range: Range<usize>,
        version: &ObjectVersion,
        handle: &tokio::runtime::Handle,
        budget: FetchBudget,
    ) -> Result<RangeRead, DataServerError> {
        self.range_if_unmodified(Some(handle), path, range, version, budget)
    }

    fn range_if_unmodified(
        &self,
        handle: Option<&tokio::runtime::Handle>,
        path: &ObjectPath,
        range: Range<usize>,
        version: &ObjectVersion,
        budget: FetchBudget,
    ) -> Result<RangeRead, DataServerError> {
        let options = object_store::GetOptions {
            range: Some(object_store::GetRange::Bounded(to_u64(range))),
            if_unmodified_since: version.last_modified,
            // `If-Match` compares strongly: a weak ETag would never match.
            if_match: version.e_tag.clone().filter(|tag| !tag.starts_with("W/")),
            ..Default::default()
        };
        let read = self.block_on_result(handle, budget, Some(path), async {
            let storage = |e| DataServerError::from(StorageError::from(e));
            let result = match self.inner.get_opts(path, options).await {
                Ok(result) => result,
                Err(
                    object_store::Error::Precondition { .. } | object_store::Error::NotFound { .. },
                ) => return Ok(RangeRead::Changed),
                Err(e) => return Err(storage(e)),
            };
            if !version.matches(&ObjectVersion::from(&result.meta)) {
                return Ok(RangeRead::Changed);
            }
            Ok(RangeRead::Read(result.bytes().await.map_err(storage)?))
        })?;
        if let RangeRead::Read(bytes) = &read {
            self.bytes_read
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(read)
    }

    /// Like [`Self::get`], but drives the fetch on an explicitly-provided
    /// runtime `Handle` (`handle.block_on`) instead of selecting an ambient
    /// handle. Prefer this for blocking-pool or foreign workers when the I/O
    /// runtime is supplied by their caller. `block_in_place` does not inherently
    /// panic on `spawn_blocking`; it runs the closure directly there.
    /// Must NOT be called from within a running
    /// future on a request worker (an async execution context — `handle.block_on`
    /// panics there); use [`Self::get`] for that.
    pub fn get_on(
        &self,
        path: &ObjectPath,
        handle: &tokio::runtime::Handle,
    ) -> Result<Bytes, DataServerError> {
        let result = self.block_on_result(
            Some(handle),
            FetchBudget::Request,
            Some(path),
            self.whole(path, None),
        )?;
        self.bytes_read
            .fetch_add(result.len() as u64, Ordering::Relaxed);
        Ok(result)
    }

    /// Return total bytes read from this store since creation.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    /// List objects under a prefix. A remote listing over a ceiling
    /// ([`MAX_LISTED_ENTRIES`], [`MAX_PROPFIND_BYTES`],
    /// [`MAX_PAGED_BYTES`]) is an error, never cut short, and logs its own
    /// WARN once (#1613, `listing.rs`).
    pub fn list(&self, prefix: &ObjectPath) -> Result<Vec<ObjectMeta>, DataServerError> {
        self.block_on(prefix, self.listed(prefix))
    }

    /// Every object under `prefix`, a remote store's within the ceilings.
    async fn listed(&self, prefix: &ObjectPath) -> object_store::Result<Vec<ObjectMeta>> {
        match &self.remote {
            Some(remote) => listing::list(&self.inner, &remote.labels, prefix).await,
            // Local, or two sources, which hold each its own to them.
            None => {
                use futures::TryStreamExt;
                self.inner.list(Some(prefix)).try_collect().await
            }
        }
    }

    /// One level under `prefix`, a remote store's within the ceilings.
    async fn listed_dir(
        &self,
        prefix: &ObjectPath,
    ) -> object_store::Result<object_store::ListResult> {
        match &self.remote {
            Some(remote) => listing::list_dir(&self.inner, &remote.labels, prefix).await,
            None => self.inner.list_with_delimiter(Some(prefix)).await,
        }
    }

    /// Get object metadata (size, last modified, etc.).
    #[allow(clippy::needless_question_mark)]
    pub fn head(&self, path: &ObjectPath) -> Result<ObjectMeta, DataServerError> {
        self.block_on(path, async { Ok(self.inner.head(path).await?) })
    }

    /// Like [`Self::head`], but a refusal that no retry can change is a
    /// [`ReadAnswer::Refused`] rather than an error, as
    /// [`Self::get_or_refusal`] answers one: a missing object (404) is
    /// `NotFound`, a key these credentials may not read (401/403)
    /// `Forbidden`. Every other failure stays an `Err`, an `Unavailable`
    /// store included, so a caller tells "the object is gone" from "this
    /// read failed" without matching error strings (#1496). Under
    /// [`FetchBudget::Request`].
    pub fn head_or_refusal(
        &self,
        path: &ObjectPath,
    ) -> Result<ReadAnswer<ObjectMeta>, DataServerError> {
        self.block_on(path, async {
            match self.inner.head(path).await {
                Ok(meta) => Ok(ReadAnswer::Read(meta)),
                Err(e) => refusal_or(e),
            }
        })
    }

    /// Like [`Self::get`], but a **missing** object (`NotFound` / HTTP 404)
    /// maps to `Ok(None)` rather than an error. Zarr stores treat an absent key
    /// (an unwritten chunk, an optional metadata file) as "use the fill value"
    /// / "not present", so the engine needs this distinction.
    pub fn get_opt(&self, path: &ObjectPath) -> Result<Option<Bytes>, DataServerError> {
        self.block_on_result(None, FetchBudget::Request, Some(path), async {
            let bytes = match self.inner.get(path).await {
                Ok(res) => admitted::collect_whole(path, res, None).await?,
                Err(object_store::Error::NotFound { .. }) => return Ok(None),
                Err(e) => return Err(StorageError::from(e).into()),
            };
            self.bytes_read
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            Ok(Some(bytes))
        })
    }

    /// Like [`Self::get`], but a refusal that no retry of the read can
    /// change is a [`ReadAnswer::Refused`] rather than an error (#1046), as
    /// [`Self::get_range_or_refusal`] answers one for a range: a missing
    /// object (404) and a key these credentials may not read (401/403). S3
    /// answers 403 for a missing key when the caller may not list the
    /// bucket. Every other failure (deadline, network, 5xx) stays an `Err`,
    /// so a caller tells "the object is gone" or "it is not ours to read"
    /// from "this read failed" without matching error strings. Under
    /// [`FetchBudget::Request`].
    ///
    /// With `max_bytes`, an object whose GET advertises more is an `Err`
    /// before any of its body is read, as in [`Self::get_many`]: the cap
    /// holds whatever an earlier HEAD or listing said.
    pub fn get_or_refusal(
        &self,
        path: &ObjectPath,
        max_bytes: Option<u64>,
    ) -> Result<ReadAnswer, DataServerError> {
        self.block_on_result(
            None,
            FetchBudget::Request,
            Some(path),
            self.whole_or_refusal(path, max_bytes),
        )
    }

    /// [`Self::get_or_refusal`] driven on an explicitly-provided runtime
    /// `Handle`, as [`Self::get_on`] is to [`Self::get`].
    pub fn get_or_refusal_on(
        &self,
        path: &ObjectPath,
        max_bytes: Option<u64>,
        handle: &tokio::runtime::Handle,
    ) -> Result<ReadAnswer, DataServerError> {
        self.block_on_result(
            Some(handle),
            FetchBudget::Request,
            Some(path),
            self.whole_or_refusal(path, max_bytes),
        )
    }

    /// The whole object at `path`, read as [`Self::whole`] reads it, or the
    /// store's lasting refusal; counted in [`Self::bytes_read`].
    async fn whole_or_refusal(
        &self,
        path: &ObjectPath,
        max_bytes: Option<u64>,
    ) -> Result<ReadAnswer, DataServerError> {
        let bytes = match self.inner.get(path).await {
            Ok(res) => admitted::collect_whole(path, res, max_bytes).await?,
            Err(e) => {
                return refusal_or(e).map_err(|e| DataServerError::from(StorageError::from(e)))
            }
        };
        self.bytes_read
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(ReadAnswer::Read(bytes))
    }

    /// Start [`Self::get_or_refusal`] of `path` as a task on `handle`'s
    /// runtime and return at once; [`PendingGet::wait`] collects it. Reads started before
    /// the first is collected run concurrently, so synchronous code walking
    /// many objects can start the next few while it works on the current
    /// one, instead of paying one round trip per object in turn (root
    /// CLAUDE.md Critical Rule 9, #999). The caller bounds how many it
    /// starts, and with them how many objects it holds.
    ///
    /// Several threads can wait for one read (#1127): share the
    /// [`PendingGet`] behind an `Arc`, and the read runs until it finishes
    /// or the last holder drops it. So the read is limited by
    /// [`FetchBudget::Request`] alone, and each [`PendingGet::wait`] by the
    /// request deadline in scope on the waiting thread: one request's
    /// deadline ends its own wait, never the read another request waits on.
    /// A deadline that has already passed when the read is asked for fails
    /// it without sending it.
    ///
    /// `handle` must be a multi-thread runtime: a current-thread runtime
    /// runs the task only while something drives it, so the reads would not
    /// progress while the caller works.
    ///
    /// `max_bytes` caps the object as in [`Self::get_or_refusal`].
    pub fn start_get_or_refusal(
        &self,
        path: &ObjectPath,
        max_bytes: Option<u64>,
        handle: &tokio::runtime::Handle,
    ) -> PendingGet {
        self.start(path, handle, move |store, object| async move {
            store.whole_or_refusal(&object, max_bytes).await
        })
    }

    /// Start [`Self::get_ranges_or_refusal`] of `path` as a task on
    /// `handle`'s runtime and return at once, as
    /// [`Self::start_get_or_refusal`] starts a whole-object read (#1261): a
    /// walk over many objects reads the next ones' byte ranges while it
    /// works on the current one. Each range is a GET of its own, up to ten
    /// at once, and only ranges that overlap or touch are merged.
    /// [`PendingGet::wait`] returns one buffer per range, in input order, or
    /// the store's lasting refusal; the read's limits, its sharing and its
    /// abort on the last drop are those of [`Self::start_get_or_refusal`].
    pub fn start_get_ranges_or_refusal(
        &self,
        path: &ObjectPath,
        ranges: &[Range<usize>],
        handle: &tokio::runtime::Handle,
    ) -> PendingGet<Vec<Bytes>> {
        let ranges: Vec<Range<u64>> = ranges.iter().cloned().map(to_u64).collect();
        self.start(path, handle, |store, object| async move {
            store
                .ranges_or_refusal(&object, &ranges)
                .await
                .map_err(|e| DataServerError::from(StorageError::from(e)))
        })
    }

    /// Run `read` of `path` as a task on `handle`'s runtime under
    /// [`FetchBudget::Request`], unless the request deadline has passed.
    fn start<T, F>(
        &self,
        path: &ObjectPath,
        handle: &tokio::runtime::Handle,
        read: impl FnOnce(DataStore, ObjectPath) -> F,
    ) -> PendingGet<T>
    where
        T: Clone + Send + Sync + 'static,
        F: std::future::Future<Output = Result<ReadAnswer<T>, DataServerError>> + Send + 'static,
    {
        use futures::FutureExt;
        debug_assert_eq!(
            handle.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread,
            "a started read needs a multi-thread runtime"
        );
        if ds_core::deadline::check().is_err() {
            return PendingGet {
                path: path.clone(),
                read: PendingRead::Expired,
            };
        }
        let read = read(self.clone(), path.clone());
        let object = path.clone();
        let task = handle
            .spawn(async move { within(FetchBudget::Request, None, Some(&object), read).await });
        let abort = task.abort_handle();
        let result = async move {
            match task.await {
                Ok(Ok(read)) => Ok(read),
                Ok(Err(DataServerError::Storage(e))) => Err(e),
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(format!("read task failed: {e}")),
            }
        };
        PendingGet {
            path: path.clone(),
            read: PendingRead::Running {
                result: result.boxed().shared(),
                abort,
            },
        }
    }

    /// One-level (delimiter) listing under `prefix`, returning `(objects,
    /// common_prefixes)` — the immediate child objects and the immediate child
    /// "directories". Used for Zarr group/child discovery, which only needs the
    /// next path segment, not a recursive walk of every chunk key. Under the
    /// ceilings of [`Self::list`].
    pub fn list_dir(
        &self,
        prefix: &ObjectPath,
    ) -> Result<(Vec<ObjectMeta>, Vec<ObjectPath>), DataServerError> {
        self.block_on(prefix, async {
            let res = self.listed_dir(prefix).await?;
            Ok((res.objects, res.common_prefixes))
        })
    }

    /// Fetch many objects concurrently, returning one result per input
    /// path **in input order**. A per-object failure (missing, oversized,
    /// network) is carried in that slot's `Err` and does not sink the
    /// batch; the outer `Err` is reserved for a runtime-bridge failure.
    ///
    /// `concurrency` bounds in-flight requests (`buffer_unordered`), which
    /// also bounds peak memory to ~`concurrency × object size` — so call
    /// this with a bounded batch (a chunk), not thousands of paths at once.
    /// When `max_bytes` is set, it caps each object's GET itself: one that
    /// advertises more is that slot's `Err` before any of its body is read,
    /// so an object that grew past the cap since it was listed, or whose
    /// GET and HEAD disagree, isn't pulled into memory. Every body is read
    /// as [`Self::get`] reads it, into a buffer of its advertised size
    /// reserved fallibly and never grown past it.
    ///
    /// Drives the whole batch on ONE bridge call, so — like every other
    /// [`DataStore`] method — it is safe at startup and on a multi-thread
    /// runtime worker (`block_in_place`). On a `spawn_blocking` worker the
    /// bridge runs directly using its attached runtime. Foreign threads without
    /// a handle create a temporary runtime; parallel callers should instead
    /// drive async storage with a supplied handle. Current-thread async tasks
    /// and `LocalSet` are unsupported.
    ///
    /// Each object gets [`FetchBudget::Request`]'s 30 s;
    /// [`Self::get_many_with_budget`] picks another budget.
    #[allow(clippy::type_complexity)]
    pub fn get_many(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
        max_bytes: Option<u64>,
    ) -> Result<Vec<Result<Bytes, DataServerError>>, DataServerError> {
        self.get_many_with_budget(paths, concurrency, max_bytes, FetchBudget::Request)
    }

    /// [`Self::get_many`] with `budget`'s timeout on each object. A
    /// poll-runtime caller downloading whole objects passes
    /// [`FetchBudget::Background`], so a stalled attempt is retried instead
    /// of failing its slot. The request deadline does not apply here, as
    /// in [`Self::get_many`].
    #[allow(clippy::type_complexity)]
    pub fn get_many_with_budget(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
        max_bytes: Option<u64>,
        budget: FetchBudget,
    ) -> Result<Vec<Result<Bytes, DataServerError>>, DataServerError> {
        let results = self.get_many_capped(paths, concurrency, max_bytes, budget)?;
        Ok(paths
            .iter()
            .zip(results)
            .map(|(path, result)| result?.into_bytes(path))
            .collect())
    }

    /// [`Self::get_many_with_budget`], with an object over `max_bytes`
    /// answered as [`Capped::Over`] instead of an `Err`: a caller that
    /// remembers such a file tells it from a read worth another try without
    /// matching error strings.
    #[allow(clippy::type_complexity)]
    pub fn get_many_capped(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
        max_bytes: Option<u64>,
        budget: FetchBudget,
    ) -> Result<Vec<Result<Capped, DataServerError>>, DataServerError> {
        // Drive the batch with NO overall timeout — the budget applies PER
        // object. A whole-batch cap would fail the entire chunk once the
        // combined transfer exceeds it (e.g. a dozen multi-MB volumes on a
        // constrained link), losing every object instead of the one that
        // actually stalled.
        let results =
            self.block_on_untimed(self.fetch_many(paths, concurrency, max_bytes, budget))?;
        let total: u64 = results
            .iter()
            .map(|r| match r {
                Ok(Capped::Read(bytes)) => bytes.len() as u64,
                _ => 0,
            })
            .sum();
        self.bytes_read.fetch_add(total, Ordering::Relaxed);
        Ok(results)
    }

    /// The batch [`Self::get_many_capped`] drives: one result per
    /// path, in input order, each object limited to `budget`.
    async fn fetch_many(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
        max_bytes: Option<u64>,
        budget: FetchBudget,
    ) -> Vec<Result<Capped, DataServerError>> {
        use futures::StreamExt;

        let conc = concurrency.max(1);
        let apart = self.queues_apart(ds_core::deadline::current());
        let mut results: Vec<(usize, Result<Capped, DataServerError>)> =
            futures::stream::iter(paths.iter().enumerate().map(|(i, p)| async move {
                let fetch = self.whole_capped(p, max_bytes);
                let r = match timed(budget.timeout(), apart, fetch).await {
                    Ok(r) => r,
                    Err(Expired::Unsent) => Err(unsent(Some(p))),
                    Err(Expired::Budget) => Err(DataServerError::Storage(format!(
                        "fetch of `{p}` timed out after {}s",
                        budget.timeout().as_secs()
                    ))),
                };
                (i, r)
            }))
            .buffer_unordered(conc)
            .collect()
            .await;
        results.sort_by_key(|(i, _)| *i);
        results.into_iter().map(|(_, r)| r).collect()
    }

    /// Read one byte range of each of many objects, at most `concurrency`
    /// in flight, returning one slot per read **in input order** (#1042).
    /// Each read is limited to the request deadline when one is in scope,
    /// else to `budget`; a failed read is its slot's `Err` and does not
    /// sink the batch.
    ///
    /// The batch ends at `until`. A read that has not finished by then is
    /// `None`: no read starts after it, and one still in flight is dropped.
    /// A poll that reads the headers of a backlog keeps what arrived within
    /// its time and leaves the rest to the next poll, so order `reads` by
    /// priority. The outer `Err` is a runtime-bridge failure or an expired
    /// request deadline.
    ///
    /// Drives the whole batch on ONE bridge call, with the thread-context
    /// rules of [`Self::get_many`]: call it from the poll runtime, never
    /// from a rayon worker. Every range is held until the batch returns, so
    /// call it with a bounded batch.
    #[allow(clippy::type_complexity)]
    pub fn get_range_many(
        &self,
        reads: &[(ObjectPath, Range<usize>)],
        concurrency: usize,
        budget: FetchBudget,
        until: std::time::Instant,
    ) -> Result<Vec<Option<Result<Bytes, DataServerError>>>, DataServerError> {
        let deadline = ds_core::deadline::current();
        ds_core::deadline::check()?;
        let results =
            self.block_on_untimed(self.read_ranges(reads, concurrency, budget, deadline, until))?;
        let total: u64 = results
            .iter()
            .filter_map(|r| r.as_ref()?.as_ref().ok())
            .map(|b| b.len() as u64)
            .sum();
        self.bytes_read.fetch_add(total, Ordering::Relaxed);
        Ok(results)
    }

    /// The batch [`Self::get_range_many`] drives: one slot per read, in
    /// input order, `None` for a read `until` cut off or never started.
    async fn read_ranges(
        &self,
        reads: &[(ObjectPath, Range<usize>)],
        concurrency: usize,
        budget: FetchBudget,
        deadline: Option<std::time::Instant>,
        until: std::time::Instant,
    ) -> Vec<Option<Result<Bytes, DataServerError>>> {
        use futures::StreamExt;

        // The runtime's clock, so a test with paused time moves it too.
        let until = tokio::time::Instant::from_std(until);
        let mut results: Vec<(usize, Option<Result<Bytes, DataServerError>>)> =
            futures::stream::iter(
                reads
                    .iter()
                    .enumerate()
                    .map(|(i, (path, range))| async move {
                        if tokio::time::Instant::now() >= until {
                            return (i, None);
                        }
                        let read = self.within(budget, deadline, Some(path), async {
                            self.inner
                                .get_range(path, to_u64(range.clone()))
                                .await
                                .map_err(|e| DataServerError::from(StorageError::from(e)))
                        });
                        (i, tokio::time::timeout_at(until, read).await.ok())
                    }),
            )
            .buffer_unordered(concurrency.max(1))
            .collect()
            .await;
        results.sort_by_key(|(i, _)| *i);
        results.into_iter().map(|(_, r)| r).collect()
    }

    /// Get whole documents, one result per path **in input order**, at
    /// most `concurrency` in flight on one storage-bridge call: generated
    /// files such as THREDDS catalogs (#1170). Unlike [`Self::get_many`],
    /// an HTTP response without `Content-Length` (a chunked body) is read,
    /// by the store's own transport and under all its layers: its request
    /// limit and share, its host's `Retry-After` and 429 back-off, its
    /// `storage` span, no redirect, no decompression (`document.rs`). Each
    /// document is at most `max_bytes`, which fails it as soon as its
    /// declared length or its body read so far passes it, and is limited
    /// to the request deadline when one is in scope, else to `budget`. A
    /// 429, a 5xx or a failed connection is retried twice, as object_store
    /// retries; a 429 without `Retry-After` after the host's retry delay
    /// (#1290). Any other store answers a plain GET, capped as it streams.
    /// The outer `Err` is a runtime-bridge failure or an expired deadline.
    #[allow(clippy::type_complexity)]
    pub fn get_documents(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
        max_bytes: u64,
        budget: FetchBudget,
    ) -> Result<Vec<Result<Bytes, DataServerError>>, DataServerError> {
        let requests: Vec<DocumentRequest> = paths
            .iter()
            .map(|path| DocumentRequest {
                path: path.clone(),
                query: None,
            })
            .collect();
        self.get_query_documents(&requests, concurrency, max_bytes, budget)
    }

    /// [`Self::get_documents`] of `requests`, each with its own query
    /// string (#1613): one batch of the documents a feed links to by URLs
    /// that differ in their query. A missing document (404) is an error, as
    /// there; see [`Self::get_documents_on`] for the stores that send one.
    #[allow(clippy::type_complexity)]
    pub fn get_query_documents(
        &self,
        requests: &[DocumentRequest],
        concurrency: usize,
        max_bytes: u64,
        budget: FetchBudget,
    ) -> Result<Vec<Result<Bytes, DataServerError>>, DataServerError> {
        let documents = self.documents(None, requests, concurrency, max_bytes, budget)?;
        Ok(documents
            .into_iter()
            .zip(requests)
            .map(|(document, request)| match document {
                Ok(Some(document)) => Ok(document.bytes),
                Ok(None) => Err(StorageError::NotFound(request.path.to_string()).into()),
                Err(e) => Err(e),
            })
            .collect())
    }

    /// [`Self::get_documents`] of `requests`, each with its own query
    /// string, such as an OPeNDAP constraint expression (#1264), driven on
    /// `handle` as [`Self::get_range_on`] is, each with the version its
    /// response named. A missing document (404) is `Ok(None)`. A query is
    /// sent by the HTTP stores this crate builds; any other store fails a
    /// request carrying one, never answering the object without it.
    #[allow(clippy::type_complexity)]
    pub fn get_documents_on(
        &self,
        requests: &[DocumentRequest],
        concurrency: usize,
        max_bytes: u64,
        handle: &tokio::runtime::Handle,
        budget: FetchBudget,
    ) -> Result<Vec<Result<Option<FetchedDocument>, DataServerError>>, DataServerError> {
        self.documents(Some(handle), requests, concurrency, max_bytes, budget)
    }

    /// The documents of [`Self::get_documents_on`], on `handle` or the
    /// ambient runtime.
    #[allow(clippy::type_complexity)]
    fn documents(
        &self,
        handle: Option<&tokio::runtime::Handle>,
        requests: &[DocumentRequest],
        concurrency: usize,
        max_bytes: u64,
        budget: FetchBudget,
    ) -> Result<Vec<Result<Option<FetchedDocument>, DataServerError>>, DataServerError> {
        use futures::StreamExt;

        let deadline = ds_core::deadline::current();
        ds_core::deadline::check()?;
        let gets =
            futures::stream::iter(requests.iter().enumerate().map(|(i, request)| async move {
                (
                    i,
                    self.within(
                        budget,
                        deadline,
                        Some(&request.path),
                        self.document(request, max_bytes),
                    )
                    .await,
                )
            }))
            .buffer_unordered(concurrency.max(1))
            .collect::<Vec<_>>();
        let mut results = match handle {
            Some(handle) => handle.block_on(gets),
            None => self.block_on_untimed(gets)?,
        };
        results.sort_by_key(|(i, _)| *i);
        let total: u64 = results
            .iter()
            .filter_map(|(_, r)| r.as_ref().ok()?.as_ref())
            .map(|document| document.bytes.len() as u64)
            .sum();
        self.bytes_read.fetch_add(total, Ordering::Relaxed);
        Ok(results.into_iter().map(|(_, r)| r).collect())
    }

    /// The page an HTTP server answers for each of the directories `paths`,
    /// asked for with the closing `/` a key cannot carry, in input order:
    /// a server's automatic index, which [`discovery::autoindex`] reads. As
    /// [`Self::get_documents`] otherwise.
    #[allow(clippy::type_complexity)]
    pub fn get_directories(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
        max_bytes: u64,
        budget: FetchBudget,
    ) -> Result<Vec<Result<DirectoryPage, DataServerError>>, DataServerError> {
        use futures::StreamExt;

        let deadline = ds_core::deadline::current();
        ds_core::deadline::check()?;
        let gets = futures::stream::iter(paths.iter().map(|path| {
            let page = async move {
                match self.stored_document(path, None, true, max_bytes).await {
                    Ok(Some(document)) => Ok(DirectoryPage::Page(document.bytes)),
                    Ok(None) => Ok(DirectoryPage::Missing),
                    Err(DocumentError::Store(e)) if error::will_not_show(&e) => {
                        Ok(DirectoryPage::Refused)
                    }
                    Err(e) => Err(e.into()),
                }
            };
            self.within(budget, deadline, Some(path), page)
        }))
        .buffered(concurrency.max(1))
        .collect::<Vec<_>>();
        let pages = self.block_on_untimed(gets)?;
        let total: u64 = pages
            .iter()
            .filter_map(|page| match page {
                Ok(DirectoryPage::Page(bytes)) => Some(bytes.len() as u64),
                _ => None,
            })
            .sum();
        self.bytes_read.fetch_add(total, Ordering::Relaxed);
        Ok(pages)
    }

    /// One document of [`Self::documents`]; `None` when it is missing.
    async fn document(
        &self,
        request: &DocumentRequest,
        max_bytes: u64,
    ) -> Result<Option<FetchedDocument>, DataServerError> {
        let query = request.query.clone();
        self.stored_document(&request.path, query, false, max_bytes)
            .await
            .map_err(DataServerError::from)
    }

    /// The document at `path`, or the page of that directory; `None` when it
    /// is missing.
    async fn stored_document(
        &self,
        path: &ObjectPath,
        query: Option<String>,
        directory: bool,
        max_bytes: u64,
    ) -> Result<Option<FetchedDocument>, DocumentError> {
        use futures::StreamExt;

        let asks = query.is_some();
        let mut extensions = object_store::Extensions::new();
        extensions.insert(document::Document {
            max_bytes,
            query,
            directory,
        });
        let options = object_store::GetOptions {
            extensions,
            ..Default::default()
        };
        let result = match self.inner.get_opts(path, options).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(DocumentError::Store(e)),
        };
        if asks && result.extensions.get::<document::Sent>().is_none() {
            return Err(DocumentError::Other(format!(
                "document `{path}`: this store cannot send a query string"
            )));
        }
        let over = |bytes: u64| {
            DocumentError::Other(format!(
                "document `{path}` is {bytes} bytes or more, over the {max_bytes}-byte limit"
            ))
        };
        if result.meta.size > max_bytes {
            return Err(over(result.meta.size));
        }
        let version = ObjectVersion::from(&result.meta);
        let mut stream = result.into_stream();
        let mut read = bytes::BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(DocumentError::Store)?;
            if (read.len() + chunk.len()) as u64 > max_bytes {
                return Err(over((read.len() + chunk.len()) as u64));
            }
            read.extend_from_slice(&chunk);
        }
        Ok(Some(FetchedDocument {
            bytes: read.freeze(),
            last_modified: version.last_modified,
            e_tag: version.e_tag,
        }))
    }

    /// Probe many object keys concurrently with `head`, returning one
    /// result per input path **in input order**. A **missing** object
    /// (`NotFound` / HTTP 404) maps to `Ok(None)` — "absent", not an
    /// error — so a caller probing candidate keys can keep the ones that
    /// exist; any other failure (timeout, 403, network) is the slot's
    /// `Err`. The outer `Err` is reserved for a runtime-bridge failure.
    ///
    /// This is the listing-free discovery primitive for HTTP stores that
    /// don't support `list` (a plain Apache/nginx autoindex answers a
    /// direct `HEAD` but not WebDAV `PROPFIND`). Same concurrency,
    /// per-object 30s timeout, and thread-context rules as
    /// [`Self::get_many`].
    ///
    /// A background store ([`Self::for_background`]) stops the batch once
    /// its host, backing off, has refused three keys in a row through all
    /// their retries or 30 s: the keys left are `Unavailable`, unasked, for
    /// the caller to ask about on its next poll, so order `paths` by
    /// priority.
    #[allow(clippy::type_complexity)]
    pub fn head_many(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
    ) -> Result<Vec<Result<Option<ObjectMeta>, DataServerError>>, DataServerError> {
        self.block_on_untimed(self.probe_many(paths, concurrency))
    }

    /// The batch [`Self::head_many`] drives: one answer per path, in input
    /// order.
    async fn probe_many(
        &self,
        paths: &[ObjectPath],
        concurrency: usize,
    ) -> Vec<Result<Option<ObjectMeta>, DataServerError>> {
        use futures::StreamExt;

        let apart = self.queues_apart(ds_core::deadline::current());
        let probes = futures::stream::iter(paths.iter().enumerate().map(|(i, p)| async move {
            let r = match timed(Self::REQUEST_TIMEOUT, apart, self.inner.head(p)).await {
                Ok(Ok(meta)) => Ok(Some(meta)),
                // A 404 is the expected answer for a candidate key that
                // doesn't exist — not a failure.
                Ok(Err(object_store::Error::NotFound { .. })) => Ok(None),
                Ok(Err(e)) => Err(DataServerError::from(StorageError::from(e))),
                Err(Expired::Unsent) => Err(unsent(Some(p))),
                Err(Expired::Budget) => {
                    let e = DataServerError::Storage(format!(
                        "head of `{p}` timed out after {}s",
                        Self::REQUEST_TIMEOUT.as_secs()
                    ));
                    return (i, Err(e), true);
                }
            };
            let refused = matches!(r, Err(DataServerError::Unavailable(_)));
            (i, r, refused)
        }))
        .buffer_unordered(concurrency.max(1));
        tokio::pin!(probes);
        let mut answers: Vec<Option<_>> = paths.iter().map(|_| None).collect();
        let mut in_a_row = 0;
        while let Some((i, answer, refused)) = probes.next().await {
            answers[i] = Some(answer);
            in_a_row = if refused { in_a_row + 1 } else { 0 };
            if in_a_row >= MAX_REFUSED_PROBES
                && self.is_background()
                && self.back_off().is_some_and(|host| host.backing_off)
            {
                break;
            }
        }
        answers
            .into_iter()
            .map(|answer| {
                answer.unwrap_or_else(|| {
                    Err(DataServerError::Unavailable(format!(
                        "not asked: the host is backing off and refused {MAX_REFUSED_PROBES} \
                         requests in a row"
                    )))
                })
            })
            .collect()
    }

    /// [`Self::list`] many prefixes concurrently, returning one result per
    /// prefix **in input order**. A prefix that fails to list (a missing
    /// partition on an HTTP store, a timeout) carries its error in its slot
    /// and does not sink the batch. The outer `Err` is reserved for a
    /// runtime-bridge failure or an already-expired request deadline.
    ///
    /// `concurrency` bounds the LISTs in flight (`buffer_unordered`). Each
    /// LIST gets the budget [`Self::list`] has: the request deadline when
    /// one is set, else 30 s of its own, so a long batch is never failed by
    /// a batch-wide cap, and [`Self::list`]'s ceilings.
    ///
    /// Drives the whole batch on ONE bridge call, with the same
    /// thread-context rules as [`Self::get_many`]. Catalog scans list their
    /// date-expanded prefixes through this, via
    /// [`discovery::list_prefixes`], instead of one blocking `list` after
    /// another (Critical Rule 9).
    #[allow(clippy::type_complexity)]
    pub fn list_many(
        &self,
        prefixes: &[ObjectPath],
        concurrency: usize,
    ) -> Result<Vec<Result<Vec<ObjectMeta>, DataServerError>>, DataServerError> {
        use futures::StreamExt;

        let conc = concurrency.max(1);
        let deadline = ds_core::deadline::current();
        ds_core::deadline::check()?;
        let apart = self.queues_apart(deadline);
        let ordered: Vec<(usize, Result<Vec<ObjectMeta>, DataServerError>)> = self
            .block_on_untimed(async {
                let mut results: Vec<(usize, Result<Vec<ObjectMeta>, DataServerError>)> =
                    futures::stream::iter(prefixes.iter().enumerate().map(|(i, p)| async move {
                        let budget = deadline.map_or(Self::REQUEST_TIMEOUT, |deadline| {
                            deadline.saturating_duration_since(std::time::Instant::now())
                        });
                        let r = match timed(budget, apart, self.listed(p)).await {
                            Ok(r) => r.map_err(|e| DataServerError::from(StorageError::from(e))),
                            Err(_) if deadline.is_some() => Err(DataServerError::DeadlineExceeded),
                            Err(Expired::Unsent) => Err(unsent(Some(p))),
                            Err(Expired::Budget) => Err(DataServerError::Storage(format!(
                                "Request for `{p}` timed out after {}s",
                                Self::REQUEST_TIMEOUT.as_secs()
                            ))),
                        };
                        (i, r)
                    }))
                    .buffer_unordered(conc)
                    .collect()
                    .await;
                results.sort_by_key(|(i, _)| *i);
                results
            })?;

        Ok(ordered.into_iter().map(|(_, r)| r).collect())
    }

    /// object_store's timeout on each attempt: its `ClientOptions` default,
    /// and what [`build_http_store`]'s client sets. A retry gets a fresh one.
    const ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// [`FetchBudget::Request`]: the overall limit on a storage operation a
    /// request waits on (30 seconds).
    const REQUEST_TIMEOUT: std::time::Duration = Self::ATTEMPT_TIMEOUT;

    /// [`FetchBudget::Background`]: four attempts' worth, so a first attempt
    /// that stalls until its timeout leaves room for object_store's retry
    /// (after a backoff that starts at 0.1 s, 0.5 s on S3) and for one
    /// more.
    pub const BACKGROUND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    /// Bridge async to sync. Uses `block_in_place` when inside a tokio runtime
    /// (releases a multi-threaded scheduler worker), or creates a
    /// temporary runtime otherwise (for use in non-async contexts like startup).
    /// All operations are subject to [`FetchBudget::Request`]'s 30-second
    /// timeout to prevent hung connections.
    fn block_on<F, T>(&self, object: &ObjectPath, future: F) -> Result<T, DataServerError>
    where
        F: std::future::Future<Output = Result<T, object_store::Error>>,
    {
        self.block_on_with(None, FetchBudget::Request, Some(object), future)
    }

    /// Drive `future` to completion on the appropriate runtime — like
    /// [`Self::block_on`] but with **no** overall timeout and an
    /// unconstrained output type. For batch helpers (e.g. [`Self::get_many`])
    /// whose total wall-time legitimately exceeds a single request's budget
    /// and which apply their own per-item timeouts; a batch-wide cap would
    /// wrongly fail the whole batch. Same thread-context rules as
    /// [`Self::block_on_with`] with `None`: a multi-threaded async worker yields
    /// via `block_in_place`, a blocking-pool worker runs directly, and a foreign
    /// thread without a handle creates a temporary runtime. Current-thread
    /// async tasks and `LocalSet` are unsupported.
    fn block_on_untimed<F, T>(&self, future: F) -> Result<T, DataServerError>
    where
        F: std::future::Future<Output = T>,
    {
        block_on_ambient(future)
    }

    /// Core sync→async bridge. With an explicit `handle` (caller is on a
    /// non-Tokio thread such as a rayon worker) it drives the future on that
    /// runtime via `handle.block_on`, without ambient runtime lookup or per-call
    /// `Runtime::new`. With `None` it uses `block_in_place` around the ambient
    /// handle: this yields an async worker or runs directly on a blocking-pool
    /// worker. With no handle it creates a temporary runtime (tests / CLI).
    /// The future is limited to the request deadline in scope, else to
    /// `budget` ([`within`]), whose timeout names `object`.
    fn block_on_with<F, T>(
        &self,
        handle: Option<&tokio::runtime::Handle>,
        budget: FetchBudget,
        object: Option<&ObjectPath>,
        future: F,
    ) -> Result<T, DataServerError>
    where
        F: std::future::Future<Output = Result<T, object_store::Error>>,
    {
        self.block_on_result(handle, budget, object, async {
            future
                .await
                .map_err(|e| DataServerError::from(StorageError::from(e)))
        })
    }

    fn block_on_result<F, T>(
        &self,
        handle: Option<&tokio::runtime::Handle>,
        budget: FetchBudget,
        object: Option<&ObjectPath>,
        future: F,
    ) -> Result<T, DataServerError>
    where
        F: std::future::Future<Output = Result<T, DataServerError>>,
    {
        let deadline = ds_core::deadline::current();
        ds_core::deadline::check()?;
        let timed = self.within(budget, deadline, object, future);
        match handle {
            Some(h) => h.block_on(timed),
            None => self.block_on_untimed(timed)?,
        }
    }

    /// Whether this store's reads are background work
    /// ([`Self::for_background`]).
    fn is_background(&self) -> bool {
        match &self.sources {
            Some(sources) => sources.primary.is_background(),
            None => self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.labels.background),
        }
    }

    /// Whether the time a read waits to be sent is kept apart from its
    /// budget (`throttle/queue.rs`): background work on a host or bucket
    /// that can back off, without a request `deadline`.
    fn queues_apart(&self, deadline: Option<std::time::Instant>) -> bool {
        deadline.is_none() && self.is_background() && self.back_off().is_some()
    }

    /// [`within`], a background read's budget starting when it is sent.
    async fn within<F, T>(
        &self,
        budget: FetchBudget,
        deadline: Option<std::time::Instant>,
        object: Option<&ObjectPath>,
        future: F,
    ) -> Result<T, DataServerError>
    where
        F: std::future::Future<Output = Result<T, DataServerError>>,
    {
        if !self.queues_apart(deadline) {
            return within(budget, deadline, object, future).await;
        }
        match throttle::from_first_send(budget.timeout(), future).await {
            Ok(result) => result,
            Err(Expired::Unsent) => Err(unsent(object)),
            Err(Expired::Budget) => Err(timed_out(budget, object)),
        }
    }

    /// Get the underlying async ObjectStore for use in async contexts
    /// (e.g., the catalog poll loop). A remote store's operations still run
    /// inside its `storage` span.
    pub fn inner(&self) -> &Arc<dyn ObjectStore> {
        &self.inner
    }

    /// This store with at most `max_requests` (at least 1) of its
    /// operations in flight at once, through object_store's `LimitStore`.
    ///
    /// Clones of the result share the limit, and it stacks on any limit
    /// this store already has: a share of 2 for background traffic within
    /// a host's limit of 8 is `host_store.with_request_limit(2)`. A GET
    /// holds its permit until its body has been read. The wait for a permit
    /// counts against the operation's budget and the request deadline, like
    /// the request itself, but for background work
    /// ([`Self::for_background`]). The byte counter and the `storage` span's labels
    /// are this store's.
    pub fn with_request_limit(&self, max_requests: usize) -> DataStore {
        if let Some(sources) = &self.sources {
            let sources = sources.map(|store| store.with_request_limit(max_requests));
            return Self::paired(sources, self.bytes_read.clone());
        }
        let base = Arc::new(object_store::limit::LimitStore::new(
            self.base().clone(),
            max_requests.max(1),
        ));
        let labels = self.remote.as_ref().map(|remote| remote.labels.clone());
        Self::layered(
            base,
            labels,
            self.throttle().cloned(),
            self.bytes_read.clone(),
        )
    }
}

impl std::fmt::Debug for DataStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataStore").finish()
    }
}

/// `future`, limited to the request `deadline` when one is in scope (an
/// expiry is [`DataServerError::DeadlineExceeded`]), else to `budget`. A
/// timeout names `object`, the key or prefix the operation reads, so its
/// log line can be tied to a collection (#1055).
async fn within<F, T>(
    budget: FetchBudget,
    deadline: Option<std::time::Instant>,
    object: Option<&ObjectPath>,
    future: F,
) -> Result<T, DataServerError>
where
    F: std::future::Future<Output = Result<T, DataServerError>>,
{
    let end = match deadline {
        Some(deadline) => deadline.into(),
        None => tokio::time::Instant::now() + budget.timeout(),
    };
    match tokio::time::timeout_at(end, future).await {
        Ok(result) => result,
        Err(_) if deadline.is_some() => Err(DataServerError::DeadlineExceeded),
        Err(_) => Err(timed_out(budget, object)),
    }
}

/// A read of `object` that did not end within `budget`.
fn timed_out(budget: FetchBudget, object: Option<&ObjectPath>) -> DataServerError {
    let secs = budget.timeout().as_secs();
    DataServerError::Storage(match object {
        Some(object) => format!("Request for `{object}` timed out after {secs}s"),
        None => format!("Request timed out after {secs}s"),
    })
}

/// A background read of `object` that was never sent: its host is holding
/// requests back, which is no failure of the object's.
fn unsent(object: Option<&ObjectPath>) -> DataServerError {
    let object = object.map_or(String::new(), |object| format!(" for `{object}`"));
    DataServerError::Unavailable(format!(
        "Request{object} not sent: it waited {}s for its turn at a host that is backing off \
         or at its request limit",
        throttle::QUEUE_LIMIT.as_secs()
    ))
}

/// `future`, limited to `budget`: from now, or, when its wait to be sent is
/// kept `apart` ([`DataStore::queues_apart`]), from its first request on.
async fn timed<F: std::future::Future>(
    budget: std::time::Duration,
    apart: bool,
    future: F,
) -> Result<F::Output, Expired> {
    if apart {
        return throttle::from_first_send(budget, future).await;
    }
    tokio::time::timeout(budget, future)
        .await
        .map_err(|_| Expired::Budget)
}

/// A failed read of an `_or_refusal` method: a refusal no retry of the read
/// can change ([`error::range_refusal`]) as data, any other failure as the
/// error it is.
fn refusal_or<T>(e: object_store::Error) -> Result<ReadAnswer<T>, object_store::Error> {
    match error::range_refusal(&e) {
        Some(refusal) => Ok(ReadAnswer::Refused(refusal)),
        None => Err(e),
    }
}

/// Drive `future` to completion from synchronous code on the ambient
/// runtime: a multi-threaded async worker yields via `block_in_place`, a
/// blocking-pool worker runs it directly, and a foreign thread without a
/// runtime creates a temporary one. Current-thread async tasks and
/// `LocalSet` are unsupported.
fn block_on_ambient<F: std::future::Future>(future: F) -> Result<F::Output, DataServerError> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Ok(tokio::task::block_in_place(|| handle.block_on(future))),
        Err(_) => {
            let rt = tokio::runtime::Runtime::new()
                .map_err(|e| DataServerError::Storage(format!("Cannot create runtime: {e}")))?;
            Ok(rt.block_on(future))
        }
    }
}

/// A read running on a runtime ahead of the synchronous code that needs its
/// bytes: a whole object (`T = Bytes`) from
/// [`DataStore::start_get_or_refusal`], or byte ranges (`T = Vec<Bytes>`)
/// from [`DataStore::start_get_ranges_or_refusal`]. Collect it with
/// [`Self::wait`], from as many threads as hold it (#1127); dropping it
/// aborts the read, so its last holder going away unread stops it.
#[must_use = "dropping a PendingGet aborts its read"]
pub struct PendingGet<T = Bytes> {
    path: ObjectPath,
    read: PendingRead<T>,
}

/// What a started read ends with, cloned to each waiter: the bytes or the
/// store's lasting refusal, or the failure's message. Every failure of the
/// read itself is a [`DataServerError::Storage`], which is not `Clone`.
type ReadOutcome<T> = Result<ReadAnswer<T>, String>;

enum PendingRead<T> {
    /// The request deadline had passed when the read was asked for, so it
    /// was never sent.
    Expired,
    Running {
        /// The task's outcome, which every waiter polls.
        result: futures::future::Shared<futures::future::BoxFuture<'static, ReadOutcome<T>>>,
        abort: tokio::task::AbortHandle,
    },
}

impl<T: Clone> PendingGet<T> {
    /// Wait for the read and return what [`DataStore::get_or_refusal`] (or
    /// [`DataStore::get_ranges_or_refusal`]) would have: the bytes or the
    /// store's lasting refusal, and `Err` for every other failure. The wait
    /// is limited by the request deadline in scope on this thread,
    /// `DeadlineExceeded` when it passes; the read goes on for any other
    /// holder.
    ///
    /// `handle` picks the bridge by the caller's context, as
    /// [`DataStore::get_or_refusal_on`] and [`DataStore::get_or_refusal`]
    /// do: `Some` drives the wait with `handle.block_on`, for a
    /// `spawn_blocking` worker or a foreign thread; `None` uses
    /// `block_in_place` around the ambient runtime, for a multi-thread
    /// runtime worker.
    pub fn wait(
        &self,
        handle: Option<&tokio::runtime::Handle>,
    ) -> Result<ReadAnswer<T>, DataServerError> {
        let result = match &self.read {
            PendingRead::Expired => return Err(DataServerError::DeadlineExceeded),
            PendingRead::Running { result, .. } => result.clone(),
        };
        let deadline = ds_core::deadline::current();
        let waited = async move {
            match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline.into(), result)
                    .await
                    .map_err(|_| DataServerError::DeadlineExceeded),
                None => Ok(result.await),
            }
        };
        let outcome = match handle {
            Some(handle) => handle.block_on(waited),
            None => block_on_ambient(waited)?,
        }?;
        outcome.map_err(DataServerError::Storage)
    }

    /// Whether the read is known to have failed: it ended with an error a
    /// waiter has seen, or it was never sent. A caller that wants the object
    /// starts another read rather than waiting for this one. A read the
    /// store refused has not failed: the refusal is its answer.
    pub fn failed(&self) -> bool {
        match &self.read {
            PendingRead::Expired => true,
            PendingRead::Running { result, .. } => matches!(result.peek(), Some(Err(_))),
        }
    }
}

impl<T> Drop for PendingGet<T> {
    fn drop(&mut self) {
        if let PendingRead::Running { abort, .. } = &self.read {
            abort.abort();
        }
    }
}

impl<T> std::fmt::Debug for PendingGet<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingGet")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Case-insensitively test whether `path` begins with a URL `scheme`
/// prefix (e.g. `"http://"`, `"s3://"`).
///
/// Per RFC 3986 §3.1 URL schemes are case-insensitive (`HTTP://` and
/// `http://` are the same scheme), but the remainder of a URL is not —
/// so only the prefix is folded. The comparison is byte-wise so a
/// non-ASCII `path` can't trip a UTF-8 boundary panic.
pub fn has_scheme(path: &str, scheme: &str) -> bool {
    let scheme = scheme.as_bytes();
    let bytes = path.as_bytes();
    bytes.len() >= scheme.len() && bytes[..scheme.len()].eq_ignore_ascii_case(scheme)
}

/// Case-insensitively strip a URL `scheme` prefix, returning the
/// remainder, or `None` when `path` doesn't start with `scheme`.
/// `scheme` is ASCII, so the matched prefix length is a valid UTF-8
/// boundary to slice at.
fn strip_scheme<'a>(path: &'a str, scheme: &str) -> Option<&'a str> {
    has_scheme(path, scheme).then(|| &path[scheme.len()..])
}

/// Build a `DataStore` from a data path string.
///
/// Auto-detects the backend from the path prefix (schemes are matched
/// case-insensitively, per [`has_scheme`]):
/// - `s3://bucket/prefix/` → Amazon S3 (credentials from AWS standard chain)
/// - `https://...` or `http://...` → HTTP object store
/// - Anything else → Local filesystem
///
/// Returns the store and the base path within that store.
pub fn build_store(data_path: &str) -> Result<(DataStore, ObjectPath), DataServerError> {
    if has_scheme(data_path, "s3://") {
        build_s3_store(data_path)
    } else if is_s3_http_url(data_path) {
        build_s3_from_http_url(data_path)
    } else if has_scheme(data_path, "http://") || has_scheme(data_path, "https://") {
        build_http_store(data_path)
    } else {
        build_local_store(data_path)
    }
}

/// How every S3 store this crate builds retries what object_store retries
/// (a 5xx, 429 Too Many Requests, 408, or a transport error, #1355).
///
/// A public bucket answers `503 SlowDown` to a large share of GETs while a
/// few are in flight (#1336), and refuses every GET for minutes after a
/// model run is published (#1530). object_store retries each request on
/// its own: the back-off starts at 0.5 s, doubling with jitter up to 4 s,
/// the same for every retryable answer (its retry policy has no per-status
/// setting). 6 retries, 7 attempts, span 6 s at the median and 11 s at the
/// 95th percentile, room for a 500, a 502 or 504 or a dropped connection
/// to pass, where the 10 of 0.5–4 s took 13 s and 24 s. Against a bucket
/// that throttles (`bucket.rs`) a retry also waits 2 s from the refusal
/// and its turn under the bucket's pace: 9 s and 12 s, which leaves a
/// request's 30 s budget room for the pace's turns, so a read that outlasts
/// the retries is [`StorageError::Unavailable`], each API's 503 with
/// `Retry-After`, rather than a timeout.
///
/// `retry_timeout` is the background fetch budget: no fetch waits longer,
/// and a first attempt that stalls until its 30 s timeout still leaves room
/// for the retries (#1011). HTTP stores keep object_store's default, under
/// their host's throttle (`throttle.rs`).
pub(crate) const S3_RETRY: object_store::RetryConfig = object_store::RetryConfig {
    backoff: object_store::BackoffConfig {
        init_backoff: std::time::Duration::from_millis(500),
        max_backoff: std::time::Duration::from_secs(4),
        base: 2.0,
    },
    max_retries: 6,
    retry_timeout: FetchBudget::Background.timeout(),
};

/// Build a `DataStore` from explicit S3 endpoint and bucket.
///
/// Use this when endpoint and bucket are configured separately (not parsed
/// from a URL). The returned store has no prefix — callers supply the prefix
/// at query time.
///
/// Skips request signing (for public buckets). Add credential support later
/// if needed.
///
/// Like every S3 store this crate builds, it is one of its bucket's
/// (`bucket.rs`, #1530): every store on the bucket shares one request
/// limit, and a `503 SlowDown` backs the bucket off as a 429 backs off an
/// HTTP host ([`build_http_store_limited`]).
pub fn build_s3_store_from_parts(
    endpoint: &str,
    bucket: &str,
) -> Result<DataStore, DataServerError> {
    s3_store_from_parts(endpoint, bucket, S3_RETRY)
}

/// [`build_s3_store_from_parts`] retrying as `retry` says: [`S3_RETRY`], or
/// a short back-off in tests.
fn s3_store_from_parts(
    endpoint: &str,
    bucket: &str,
    retry: object_store::RetryConfig,
) -> Result<DataStore, DataServerError> {
    let allow_http = has_scheme(endpoint, "http://");
    let builder = object_store::aws::AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_region("auto")
        .with_endpoint(endpoint)
        .with_allow_http(allow_http)
        .with_skip_signature(true)
        .with_retry(retry);
    let source = traced::s3_label(Some(endpoint), None, bucket);
    let path = bucket::endpoint_path(Some(endpoint));
    let store = bucket::store(&source, throttle::Kind::bucket(bucket, &path), |throttle| {
        let store = builder
            .with_http_connector(bucket::Connector(throttle.clone()))
            .build()
            .map_err(|e| {
                DataServerError::Storage(format!(
                    "Cannot create S3 store for endpoint={} bucket={bucket}: {}",
                    redact::url(endpoint),
                    redact::text(&e.to_string())
                ))
            })?;
        Ok(Arc::new(store))
    })?;
    tracing::info!(
        "S3 store: endpoint={}, bucket={bucket}",
        redact::url(endpoint)
    );
    Ok(store)
}

/// Detect S3-style HTTP URLs like https://s3-eu-west-1.amazonaws.com/bucket/...
/// or https://bucket.s3.region.amazonaws.com/... Every AWS or CloudFerro
/// host is taken as one, and [`S3Url::parse`] rejects the forms it cannot
/// place: never a plain HTTP store, nor a guessed endpoint.
fn is_s3_http_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    // Query-bearing links (including pre-signed object URLs) must preserve
    // their exact HTTP query rather than becoming S3 prefix discovery.
    if !matches!(url.scheme(), "http" | "https") || url.query().is_some() {
        return false;
    }
    url.host_str()
        .is_some_and(|host| host.ends_with(".amazonaws.com") || host.ends_with(".cloudferro.com"))
}

fn build_local_store(data_path: &str) -> Result<(DataStore, ObjectPath), DataServerError> {
    let abs_path = std::path::Path::new(data_path)
        .canonicalize()
        .map_err(|e| {
            DataServerError::Storage(format!(
                "Cannot resolve path {}: {e}",
                redact::url(data_path)
            ))
        })?;

    let store = object_store::local::LocalFileSystem::new_with_prefix(&abs_path).map_err(|e| {
        DataServerError::Storage(format!(
            "Cannot create local store at {}: {e}",
            redact::url(data_path)
        ))
    })?;

    Ok((DataStore::new(Arc::new(store)), ObjectPath::from("")))
}

fn build_s3_store(data_path: &str) -> Result<(DataStore, ObjectPath), DataServerError> {
    use object_store::aws::AmazonS3ConfigKey;
    // Parse s3://bucket/prefix/path/ (scheme matched case-insensitively).
    let without_scheme = strip_scheme(data_path, "s3://")
        .ok_or_else(|| DataServerError::Storage("Expected s3:// prefix".into()))?;

    let (bucket, prefix) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx + 1..]),
        None => (without_scheme, ""),
    };

    let builder = object_store::aws::AmazonS3Builder::from_env()
        .with_bucket_name(bucket)
        .with_retry(S3_RETRY);
    // The endpoint and region object_store will use (`AWS_ENDPOINT_URL_S3`
    // over `AWS_ENDPOINT`), for the span's label and the bucket's back-off.
    let config = |key| builder.get_config_value(&key);
    let endpoint =
        config(AmazonS3ConfigKey::S3Endpoint).or_else(|| config(AmazonS3ConfigKey::Endpoint));
    let source = traced::s3_label(
        endpoint.as_deref(),
        config(AmazonS3ConfigKey::Region).as_deref(),
        bucket,
    );
    let path = bucket::endpoint_path(endpoint.as_deref());
    let store = bucket::store(&source, throttle::Kind::bucket(bucket, &path), |throttle| {
        let store = builder
            .with_http_connector(bucket::Connector(throttle.clone()))
            .build()
            .map_err(|e| {
                DataServerError::Storage(format!(
                    "Cannot create S3 store for bucket '{bucket}': {}",
                    redact::text(&e.to_string())
                ))
            })?;
        Ok(Arc::new(store))
    })?;

    let prefix_path = ObjectPath::from(prefix.trim_end_matches('/'));
    Ok((store, prefix_path))
}

/// Where an S3 HTTP URL points: what [`build_s3_from_http_url`] gives the
/// store builder.
#[derive(Debug, PartialEq, Eq)]
struct S3Url {
    /// `scheme://host` the requests go to, holding the bucket when
    /// `virtual_hosted`.
    endpoint: String,
    /// The bucket is named by the endpoint's host, else by the request path.
    virtual_hosted: bool,
    bucket: String,
    prefix: String,
    region: String,
}

impl S3Url {
    /// Place an AWS or CloudFerro URL by its host, path-style
    /// (`s3.region.amazonaws.com/bucket/prefix`) or virtual-hosted
    /// (`bucket.s3.region.amazonaws.com/prefix`). A regional virtual host
    /// is read path-style on its endpoint, whose certificate also covers a
    /// bucket name with dots.
    ///
    /// A virtual host on AWS's global endpoint
    /// (`bucket.s3.amazonaws.com`) stays one: the URL does not say where the
    /// bucket is, and AWS routes that host to the bucket's region by DNS,
    /// where `s3.amazonaws.com/bucket` answers a 301 for every region but
    /// us-east-1. Only an `https` bucket name with dots, which AWS's
    /// wildcard certificate does not match, goes path-style. The region
    /// is only for signing, and these requests are unsigned.
    ///
    /// CloudFerro documents both forms, `s3.waw3-1.cloudferro.com` and
    /// `%(bucket)s.s3.fra1-3.cloudferro.com`.
    fn parse(data_path: &str) -> Result<Self, DataServerError> {
        let url = url::Url::parse(data_path).map_err(|e| {
            DataServerError::Config(format!("Invalid URL {}: {e}", redact::url(data_path)))
        })?;
        let scheme = url.scheme();
        let host = url.host_str().unwrap_or("");
        let path = url.path().trim_start_matches('/');
        let unplaced = |why: &str| {
            DataServerError::Config(format!(
                "Cannot read an S3 bucket from the URL host '{host}': {why}; use \
                 https://s3.<region>.amazonaws.com/<bucket>/<prefix>, or the same \
                 path-style form on another provider's endpoint"
            ))
        };

        // The bucket the host names, the host without it, and the region.
        let (bucket, service, region) = if let Some(name) = host.strip_suffix(".amazonaws.com") {
            let (bucket, service, region) = split_aws_host(name)
                .ok_or_else(|| unplaced("not an S3 endpoint this server knows"))?;
            (bucket, format!("{service}.amazonaws.com"), region)
        } else if let Some(name) = host.strip_suffix(".cloudferro.com") {
            // The last `.s3.`: a bucket name may hold one itself.
            match name.rsplit_once(".s3.") {
                Some((bucket, region)) => {
                    (Some(bucket), format!("s3.{region}.cloudferro.com"), "auto")
                }
                None => (None, host.to_string(), "auto"),
            }
        } else {
            return Err(unplaced("neither an AWS nor a CloudFerro host"));
        };

        let (bucket, prefix, from_host) = match bucket {
            Some(bucket) => (bucket, path, true),
            None => {
                let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
                (bucket, prefix, false)
            }
        };
        if bucket.is_empty() {
            return Err(unplaced("neither the host nor the path names a bucket"));
        }
        let virtual_hosted = from_host
            && service == "s3.amazonaws.com"
            && !(scheme == "https" && bucket.contains('.'));
        Ok(Self {
            endpoint: if virtual_hosted {
                format!("{scheme}://{bucket}.{service}")
            } else {
                format!("{scheme}://{service}")
            },
            virtual_hosted,
            bucket: bucket.to_string(),
            prefix: prefix.trim_end_matches('/').to_string(),
            region: region.to_string(),
        })
    }
}

/// An AWS host without its `.amazonaws.com` as the bucket it names, if any,
/// the S3 endpoint after it and that endpoint's region. The endpoint alone
/// first: `s3.dualstack.eu-west-1` is one, while `s3-data.s3.eu-west-1` is
/// a bucket on one. `None` when no S3 endpoint ends the host.
fn split_aws_host(name: &str) -> Option<(Option<&str>, &str, &str)> {
    if let Some(region) = aws_service_region(name) {
        return Some((None, name, region));
    }
    name.match_indices('.').find_map(|(dot, _)| {
        let service = &name[dot + 1..];
        aws_service_region(service).map(|region| (Some(&name[..dot]), service, region))
    })
}

/// The region of an S3 endpoint that takes path-style requests, without its
/// `.amazonaws.com`: `s3` (global) and `s3-external-1`, both us-east-1's,
/// `s3.region`, the legacy `s3-region`, dual-stack and FIPS. `None` for
/// any other, S3's website, acceleration and access point hosts among them.
fn aws_service_region(service: &str) -> Option<&str> {
    if matches!(service, "s3" | "s3-external-1") {
        return Some("us-east-1");
    }
    let region = [
        "s3.dualstack.",
        "s3-fips.dualstack.",
        "s3-fips.",
        "s3.",
        "s3-",
    ]
    .into_iter()
    .find_map(|prefix| service.strip_prefix(prefix))?;
    is_aws_region(region).then_some(region)
}

/// Whether `name` is written as an AWS region code: `eu-west-1`,
/// `us-gov-east-1`.
fn is_aws_region(name: &str) -> bool {
    let parts: Vec<&str> = name.split('-').collect();
    let [area, places @ .., number] = parts.as_slice() else {
        return false;
    };
    let letters = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase());
    area.len() == 2
        && letters(area)
        && !places.is_empty()
        && places.iter().all(|place| letters(place))
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// Build the unsigned S3 store an S3 HTTP URL names ([`S3Url::parse`]), and
/// its prefix.
fn build_s3_from_http_url(data_path: &str) -> Result<(DataStore, ObjectPath), DataServerError> {
    let S3Url {
        endpoint,
        virtual_hosted,
        bucket,
        prefix,
        region,
    } = S3Url::parse(data_path)?;

    tracing::info!(
        "S3 store: endpoint={}, bucket={}, prefix={}, region={}",
        endpoint,
        bucket,
        prefix,
        region
    );

    // For public buckets, skip signing
    let builder = object_store::aws::AmazonS3Builder::new()
        .with_bucket_name(&bucket)
        .with_region(&region)
        .with_endpoint(&endpoint)
        .with_virtual_hosted_style_request(virtual_hosted)
        .with_allow_http(has_scheme(&endpoint, "http://"))
        .with_skip_signature(true)
        .with_retry(S3_RETRY);
    let source = traced::s3_label(Some(&endpoint), None, &bucket);
    let store = bucket::store(&source, throttle::Kind::bucket(&bucket, ""), |throttle| {
        let store = builder
            .with_http_connector(bucket::Connector(throttle.clone()))
            .build()
            .map_err(|e| DataServerError::Storage(format!("Cannot create S3 store: {e}")))?;
        Ok(Arc::new(store))
    })?;

    let prefix_path = ObjectPath::from(prefix);
    Ok((store, prefix_path))
}

/// The generic HTTP backend must not follow an operator-trusted URL to an
/// unvalidated host. object_store's default connector follows redirects;
/// its injectable connector lets us enforce the policy for every operation,
/// and send every request through its host's throttle (#1235). `S` is the
/// transport: the no-redirect `reqwest::Client` [`http_object_store`]
/// builds, or a scripted one in tests.
#[derive(Debug)]
struct NoRedirectConnector<S>(throttle::Throttled<S>);

impl<S: object_store::client::HttpService + Clone> object_store::client::HttpConnector
    for NoRedirectConnector<S>
{
    fn connect(
        &self,
        _options: &object_store::ClientOptions,
    ) -> object_store::Result<object_store::client::HttpClient> {
        Ok(object_store::client::HttpClient::new(self.0.clone()))
    }
}

/// Build a no-redirect HTTP object store without S3 URL auto-detection.
/// Use for feeds and allowlisted document URLs, including S3-hosted objects.
/// The source query string is preserved on each request.
///
/// It has no request limit, but it honours its host's `Retry-After` and
/// pace with every other store on the host ([`build_http_store_limited`]).
pub fn build_http_store(data_path: &str) -> Result<(DataStore, ObjectPath), DataServerError> {
    http_store(data_path, http_object_store)
}

/// [`build_http_store`] on the store `connect` makes for the base URL:
/// [`http_object_store`], or one on a scripted transport in tests.
fn http_store(
    data_path: &str,
    connect: impl Fn(&url::Url) -> Result<Arc<dyn ObjectStore>, DataServerError>,
) -> Result<(DataStore, ObjectPath), DataServerError> {
    let (base_url, path) = http_base(data_path)?;
    let store = connect(&base_url)?;
    let throttle = Some(throttle::for_url(&base_url));
    Ok((
        DataStore::remote_throttled(store, &http_label(&base_url), throttle),
        path,
    ))
}

/// A host store [`build_http_store_limited`] built: its configured limit,
/// the limited store, its adaptive limit, its host's throttle, and its
/// request counters.
#[derive(Clone)]
struct HostStore {
    limit: usize,
    adaptive: Arc<throttle::AdaptiveLimit>,
    throttle: Arc<throttle::HostThrottle>,
    store: Arc<dyn ObjectStore>,
    gauges: Arc<gauge::HostGauges>,
}

/// The HTTP stores [`build_http_store_limited`] has built, by base URL.
static HOST_STORES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<String, HostStore>>,
> = std::sync::LazyLock::new(Default::default);

/// [`build_http_store`] with at most `max_requests` (at least 1) requests
/// in flight to the URL's host at once.
///
/// The limit is shared by every store built through this function for the
/// same scheme, host and port, whatever their paths, so collections reading
/// one server together stay under it. A URL's query string is part of its
/// base (every request carries it), so URLs that differ in it get limits
/// of their own. The first call for a base fixes its limit for the life of
/// the process: a later call naming another limit shares the first and
/// logs a WARN. [`host_requests`] reports the requests in flight and
/// waiting under each limit. A GET holds its permit until its body has
/// been read, and [`DataStore::with_request_limit`] stacks a share on it.
///
/// The limit adapts to a host that throttles (#1235): a 429 Too Many
/// Requests halves it, never below 1 and at most once a second, and each
/// 30 s without one adds one back, up to the configured limit. Requests in
/// flight when it is cut finish. A 429's `Retry-After` pauses new requests
/// to the host, from every store on it, for at most a minute; a 429 also
/// spaces the host's requests apart, from 0.25 s up to 2 s, until it is
/// quiet, and one without `Retry-After` is retried after 2 s (#1290,
/// `throttle.rs`).
pub fn build_http_store_limited(
    data_path: &str,
    max_requests: usize,
) -> Result<(DataStore, ObjectPath), DataServerError> {
    limited_http_store(data_path, max_requests, http_object_store)
}

/// [`build_http_store_limited`] on the store `connect` makes for a base
/// URL the first time it is named: [`http_object_store`], or one on a
/// scripted transport in tests.
fn limited_http_store(
    data_path: &str,
    max_requests: usize,
    connect: impl Fn(&url::Url) -> Result<Arc<dyn ObjectStore>, DataServerError>,
) -> Result<(DataStore, ObjectPath), DataServerError> {
    let (base_url, path) = http_base(data_path)?;
    let max_requests = max_requests.max(1);
    let mut hosts = HOST_STORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let host = match hosts.get(base_url.as_str()) {
        Some(host) => host.clone(),
        None => {
            let gauges = Arc::new(gauge::HostGauges::default());
            let counted: Arc<dyn ObjectStore> = Arc::new(gauge::Gauged {
                inner: connect(&base_url)?,
                count: gauges.in_flight.clone(),
            });
            let adaptive = Arc::new(throttle::AdaptiveLimit::new(
                http_label(&base_url),
                max_requests,
                &throttle::Kind::Http,
            ));
            let throttle = throttle::for_url(&base_url);
            throttle.add_limit(adaptive.clone());
            let limited: Arc<dyn ObjectStore> = Arc::new(throttle::Limited {
                inner: counted,
                limit: adaptive.clone(),
            });
            let host = HostStore {
                limit: max_requests,
                adaptive,
                throttle,
                store: Arc::new(gauge::Gauged {
                    inner: limited,
                    count: gauges.requested.clone(),
                }),
                gauges,
            };
            hosts.insert(base_url.to_string(), host.clone());
            host
        }
    };
    if host.limit != max_requests {
        tracing::warn!(
            "{} is already limited to {} concurrent requests; \
             keeping that limit, not {max_requests}",
            redact::url(base_url.as_str()),
            host.limit
        );
    }
    let store =
        DataStore::remote_throttled(host.store, &http_label(&base_url), Some(host.throttle));
    Ok((store, path))
}

/// The requests in flight and waiting under each limit
/// [`build_http_store_limited`] has made, the limit as it is now: the
/// configured one, or less while the host backs off from a 429 (#1235),
/// and the 429s the host has answered (#1290). One entry per host and
/// port: the bases of one host that differ in their query strings are
/// summed, their 429s counted once. And one per S3 bucket a store was
/// built for (#1530), labelled `host[:port]/bucket`, its limit
/// [`bucket::S3_REQUEST_LIMIT`] until it throttles, its `throttled` the
/// bucket's `503 SlowDown`s and 429s. One entry per configured host or
/// bucket, so a bounded label set for `/metrics`.
pub fn host_requests() -> Vec<HostRequests> {
    requests_to(|_| true)
}

/// [`host_requests`] of the hosts whose `host[:port]` is `wanted`. Reading
/// a limit applies the growth it has earned by the caller's clock, so
/// paused-time tests read only their own host: another test's clock would
/// grow it.
fn requests_to(wanted: impl Fn(&str) -> bool) -> Vec<HostRequests> {
    let hosts = HOST_STORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut by_host: std::collections::BTreeMap<String, HostRequests> = Default::default();
    // The throttles counted, per label: http and https of one host have
    // one each, the bases of one scheme share one.
    let mut counted: Vec<(String, Arc<throttle::HostThrottle>)> = Vec::new();
    for (base, host) in hosts.iter() {
        let label = url::Url::parse(base)
            .ok()
            .and_then(|url| traced::host_port(&url))
            .unwrap_or_default();
        if !wanted(&label) {
            continue;
        }
        let (in_flight, queued) = host.gauges.read();
        let entry = by_host
            .entry(label.clone())
            .or_insert_with(|| HostRequests {
                host: label.clone(),
                limit: 0,
                in_flight: 0,
                queued: 0,
                throttled: 0,
            });
        entry.limit += host.adaptive.limits(tokio::time::Instant::now()).0;
        entry.in_flight += in_flight;
        entry.queued += queued;
        let seen = counted
            .iter()
            .any(|(at, throttle)| *at == label && Arc::ptr_eq(throttle, &host.throttle));
        if !seen {
            entry.throttled += host.throttle.answers();
            counted.push((label, host.throttle.clone()));
        }
    }
    drop(hosts);
    bucket::requests_to(&wanted, &mut by_host);
    by_host.into_values().collect()
}

/// The `storage` span's `store` label of an HTTP store on `base_url`: its
/// `host[:port]`, without the userinfo or query string the URL may carry.
fn http_label(base_url: &url::Url) -> String {
    traced::host_port(base_url).unwrap_or_default()
}

/// The base URL an HTTP store is built on (the URL without its path or
/// fragment) and the path within it.
fn http_base(data_path: &str) -> Result<(url::Url, ObjectPath), DataServerError> {
    // For HTTP, the URL up to the last '/' is the base, the rest is prefix
    let url = url::Url::parse(data_path).map_err(|e| {
        DataServerError::Storage(format!("Invalid URL {}: {e}", redact::url(data_path)))
    })?;

    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(DataServerError::Config(
            "HTTP source requires an http(s) URL".into(),
        ));
    }
    let mut base_url = url.clone();
    base_url.set_path("");
    base_url.set_fragment(None);
    let path = url.path().trim_start_matches('/').trim_end_matches('/');
    Ok((base_url, ObjectPath::from(path)))
}

/// A no-redirect HTTP object store on `base_url`, under its host's
/// throttle.
fn http_object_store(base_url: &url::Url) -> Result<Arc<dyn ObjectStore>, DataServerError> {
    throttled_http_store(base_url, no_redirect_client(base_url)?)
}

/// The client of every store whose requests must not follow a redirect,
/// for the scheme of `base_url`: https only unless that is http.
fn no_redirect_client(base_url: &url::Url) -> Result<reqwest::Client, DataServerError> {
    // Own all transport options here rather than using ClientOptions (whose
    // reqwest builder is private). Disable transparent decompression to keep
    // GRIB/COG byte ranges and Content-Length exact even with feature unification.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(base_url.scheme() != "http")
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(DataStore::ATTEMPT_TIMEOUT)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .build()
        .map_err(|e| {
            DataServerError::Storage(format!(
                "Cannot create HTTP client: {}",
                redact::error_chain(&e)
            ))
        })
}

/// An HTTP object store on `base_url` sending every request, object_store's
/// retries included, through `transport` under the throttle of the base's
/// scheme, host and port ([`throttle`]), each retryable answer counted
/// ([`retryable`]).
fn throttled_http_store<S: object_store::client::HttpService + Clone>(
    base_url: &url::Url,
    transport: S,
) -> Result<Arc<dyn ObjectStore>, DataServerError> {
    let throttled = throttle::Throttled {
        inner: retryable::Counted(listing::Bounded(transport)),
        host: throttle::for_url(base_url),
    };
    let connector = NoRedirectConnector(throttled.clone());
    let store = object_store::http::HttpBuilder::new()
        .with_url(base_url.as_str())
        .with_http_connector(connector)
        .build()
        .map_err(|e| {
            DataServerError::Storage(format!(
                "Cannot create HTTP store for {}: {}",
                redact::url(base_url.as_str()),
                redact::text(&e.to_string())
            ))
        })?;
    // Documents without `Content-Length` go through the same transport
    // (`DataStore::get_documents`, #1170).
    Ok(Arc::new(document::Documents {
        http: Arc::new(store),
        transport: throttled,
        base_url: base_url.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_detection_uses_only_host_and_never_loses_signed_queries() {
        assert!(is_s3_http_url(
            "https://bucket.s3.eu-west-1.amazonaws.com/prefix"
        ));
        assert!(is_s3_http_url(
            "https://s3.waw3-1.cloudferro.com/bucket/prefix"
        ));
        for value in [
            "https://example.com/x?next=https://s3.eu-west-1.amazonaws.com/bucket",
            "https://example.com/path/.cloudferro.com/file",
            "https://s3.amazonaws.com.evil.test/file",
            "https://bucket.s3.eu-west-1.amazonaws.com/doc.xml?X-Amz-Signature=abc",
        ] {
            assert!(!is_s3_http_url(value), "{value}");
        }
    }

    /// The store an S3 HTTP URL builds is on the bucket and prefix the URL
    /// names, whatever form its host takes.
    #[test]
    fn s3_url_forms_build_a_store_on_their_bucket() {
        let mut wrong = Vec::new();
        for (url, label, prefix) in [
            (
                "https://noaa-gfs-bdp-pds.s3.amazonaws.com/gfs/",
                "s3.us-east-1.amazonaws.com/noaa-gfs-bdp-pds",
                "gfs",
            ),
            (
                "https://s3-data.s3.eu-west-1.amazonaws.com/x",
                "s3.eu-west-1.amazonaws.com/s3-data",
                "x",
            ),
            (
                "https://radar.s3.waw3-1.cloudferro.com/odim/2026",
                "s3.waw3-1.cloudferro.com/radar",
                "odim/2026",
            ),
        ] {
            let (store, path) = build_store(url).unwrap();
            let actual = store.remote.as_ref().unwrap().labels.store.to_string();
            if (actual.as_str(), path.as_ref()) != (label, prefix) {
                wrong.push(format!("{url}: {actual} at {path}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Every S3 URL form [`is_s3_http_url`] accepts, placed: the endpoint
    /// the requests go to, whether its host holds the bucket, the bucket,
    /// the prefix and the region.
    #[test]
    fn s3_urls_parse_by_their_host_form() {
        for (url, endpoint, virtual_hosted, bucket, prefix, region) in [
            // Path-style: dotted, legacy dashed, dual-stack, FIPS, global.
            (
                "https://s3.eu-west-1.amazonaws.com/b/a/c/",
                "https://s3.eu-west-1.amazonaws.com",
                false,
                "b",
                "a/c",
                "eu-west-1",
            ),
            (
                "https://s3-eu-west-1.amazonaws.com/b/a",
                "https://s3-eu-west-1.amazonaws.com",
                false,
                "b",
                "a",
                "eu-west-1",
            ),
            (
                "https://s3.dualstack.eu-west-1.amazonaws.com/b",
                "https://s3.dualstack.eu-west-1.amazonaws.com",
                false,
                "b",
                "",
                "eu-west-1",
            ),
            (
                "https://s3-fips.us-gov-west-1.amazonaws.com/b",
                "https://s3-fips.us-gov-west-1.amazonaws.com",
                false,
                "b",
                "",
                "us-gov-west-1",
            ),
            (
                "https://s3.amazonaws.com/b/a",
                "https://s3.amazonaws.com",
                false,
                "b",
                "a",
                "us-east-1",
            ),
            (
                "https://s3-external-1.amazonaws.com/b/a",
                "https://s3-external-1.amazonaws.com",
                false,
                "b",
                "a",
                "us-east-1",
            ),
            // Virtual-hosted on a regional endpoint: read path-style there.
            (
                "https://b.s3.eu-west-1.amazonaws.com/a/c",
                "https://s3.eu-west-1.amazonaws.com",
                false,
                "b",
                "a/c",
                "eu-west-1",
            ),
            (
                "http://b.s3.eu-west-1.amazonaws.com/a",
                "http://s3.eu-west-1.amazonaws.com",
                false,
                "b",
                "a",
                "eu-west-1",
            ),
            (
                "https://b.s3-eu-west-1.amazonaws.com/a",
                "https://s3-eu-west-1.amazonaws.com",
                false,
                "b",
                "a",
                "eu-west-1",
            ),
            (
                "https://b.s3.dualstack.eu-west-1.amazonaws.com/a",
                "https://s3.dualstack.eu-west-1.amazonaws.com",
                false,
                "b",
                "a",
                "eu-west-1",
            ),
            // Virtual-hosted on the global endpoint: AWS's DNS knows the
            // region, so the host stays, but for a name TLS cannot match.
            (
                "https://noaa-gfs-bdp-pds.s3.amazonaws.com/a",
                "https://noaa-gfs-bdp-pds.s3.amazonaws.com",
                true,
                "noaa-gfs-bdp-pds",
                "a",
                "us-east-1",
            ),
            (
                "https://my.data.s3.amazonaws.com/a",
                "https://s3.amazonaws.com",
                false,
                "my.data",
                "a",
                "us-east-1",
            ),
            (
                "http://my.data.s3.amazonaws.com/a",
                "http://my.data.s3.amazonaws.com",
                true,
                "my.data",
                "a",
                "us-east-1",
            ),
            // Bucket names that look like an endpoint, or hold dots.
            (
                "https://s3-data.s3.eu-west-1.amazonaws.com/x",
                "https://s3.eu-west-1.amazonaws.com",
                false,
                "s3-data",
                "x",
                "eu-west-1",
            ),
            (
                "https://s3-data.s3.amazonaws.com/x",
                "https://s3-data.s3.amazonaws.com",
                true,
                "s3-data",
                "x",
                "us-east-1",
            ),
            (
                "https://s3.data.s3.eu-west-1.amazonaws.com/x",
                "https://s3.eu-west-1.amazonaws.com",
                false,
                "s3.data",
                "x",
                "eu-west-1",
            ),
            (
                "https://my.s3.data.s3.eu-west-1.amazonaws.com/x",
                "https://s3.eu-west-1.amazonaws.com",
                false,
                "my.s3.data",
                "x",
                "eu-west-1",
            ),
            // CloudFerro, both documented forms, and its other endpoints.
            (
                "https://s3.waw3-1.cloudferro.com/b/a/",
                "https://s3.waw3-1.cloudferro.com",
                false,
                "b",
                "a",
                "auto",
            ),
            (
                "https://b.s3.waw3-1.cloudferro.com/a/c",
                "https://s3.waw3-1.cloudferro.com",
                false,
                "b",
                "a/c",
                "auto",
            ),
            (
                "https://s3-data.s3.fra1-3.cloudferro.com/a",
                "https://s3.fra1-3.cloudferro.com",
                false,
                "s3-data",
                "a",
                "auto",
            ),
            (
                "https://eodata.cloudferro.com/b/a",
                "https://eodata.cloudferro.com",
                false,
                "b",
                "a",
                "auto",
            ),
        ] {
            assert!(is_s3_http_url(url), "{url}");
            assert_eq!(
                S3Url::parse(url).unwrap(),
                S3Url {
                    endpoint: endpoint.into(),
                    virtual_hosted,
                    bucket: bucket.into(),
                    prefix: prefix.into(),
                    region: region.into(),
                },
                "{url}"
            );
            build_store(url).unwrap();
        }
    }

    /// An AWS or CloudFerro URL that names no bucket on a known S3 endpoint
    /// is a config error naming its host, never a store on a wrong one.
    #[test]
    fn s3_urls_without_a_place_are_config_errors() {
        for (url, host) in [
            (
                "https://b.s3-website-us-east-1.amazonaws.com/a",
                "b.s3-website-us-east-1",
            ),
            (
                "https://s3-website.eu-central-1.amazonaws.com/b",
                "s3-website.eu-central-1",
            ),
            ("https://b.s3-accelerate.amazonaws.com/a", "b.s3-accelerate"),
            (
                "https://ap-1.s3-accesspoint.eu-west-1.amazonaws.com/a",
                "s3-accesspoint",
            ),
            (
                "https://x1.execute-api.eu-west-1.amazonaws.com/a",
                "execute-api",
            ),
            ("https://s3.nowhere.amazonaws.com/b", "s3.nowhere"),
            ("https://s3.eu-west-1.amazonaws.com/", "s3.eu-west-1"),
            (
                "https://s3.waw3-1.cloudferro.com",
                "s3.waw3-1.cloudferro.com",
            ),
        ] {
            assert!(is_s3_http_url(url), "{url}");
            match build_store(url).map(|_| ()) {
                Err(DataServerError::Config(message)) => {
                    assert!(message.contains(host), "{url}: {message}");
                }
                other => panic!("{url}: {other:?}"),
            }
        }
    }

    #[test]
    fn has_scheme_is_case_insensitive_on_the_prefix_only() {
        // Scheme matches regardless of case (RFC 3986 §3.1).
        for url in [
            "http://example.com/x",
            "HTTP://example.com/x",
            "HtTp://example.com/x",
        ] {
            assert!(has_scheme(url, "http://"), "{url} should match http://");
        }
        assert!(has_scheme("S3://bucket/key", "s3://"));
        assert!(has_scheme("HTTPS://h/p", "https://"));

        // Non-matches: different scheme, no scheme, or shorter than the prefix.
        assert!(!has_scheme("ftp://h/p", "http://"));
        assert!(!has_scheme("/local/path", "http://"));
        assert!(!has_scheme("htt", "http://"));
        assert!(!has_scheme("", "s3://"));
        // The fold applies to the scheme only — the path keeps its case,
        // which `strip_scheme` must preserve verbatim.
        assert_eq!(strip_scheme("S3://Bucket/Key", "s3://"), Some("Bucket/Key"));
        assert_eq!(strip_scheme("/local", "s3://"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_many_returns_results_in_input_order_and_isolates_failures() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"aaa").unwrap();
        std::fs::write(dir.path().join("c.bin"), b"cccc").unwrap();
        let (store, _) = build_store(dir.path().to_str().unwrap()).unwrap();

        // Middle key is missing — its slot must be `Err`, the others `Ok`,
        // and the order must match the input.
        let paths = [
            ObjectPath::from("a.bin"),
            ObjectPath::from("missing.bin"),
            ObjectPath::from("c.bin"),
        ];
        let res = store.get_many(&paths, 8, None).unwrap();
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].as_ref().unwrap().as_ref(), b"aaa");
        assert!(res[1].is_err(), "a missing object yields a per-item Err");
        assert_eq!(res[2].as_ref().unwrap().as_ref(), b"cccc");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn head_many_reports_presence_in_input_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"aaa").unwrap();
        std::fs::write(dir.path().join("c.bin"), b"cccc").unwrap();
        let (store, _) = build_store(dir.path().to_str().unwrap()).unwrap();

        // Middle key is absent — a missing object is `Ok(None)`, not an Err.
        let paths = [
            ObjectPath::from("a.bin"),
            ObjectPath::from("missing.bin"),
            ObjectPath::from("c.bin"),
        ];
        let res = store.head_many(&paths, 8).unwrap();
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].as_ref().unwrap().as_ref().unwrap().size, 3);
        assert!(
            matches!(res[1], Ok(None)),
            "a missing object is Ok(None), got {:?}",
            res[1]
        );
        assert_eq!(res[2].as_ref().unwrap().as_ref().unwrap().size, 4);
    }

    /// `list_many` keeps at most `concurrency` LISTs in flight, answers in
    /// input order even when the first prefix finishes last, and isolates a
    /// failing prefix in its own slot.
    #[tokio::test(flavor = "multi_thread")]
    async fn list_many_bounds_lists_and_answers_in_input_order() {
        use std::time::Duration;
        let probe = crate::test_store::ListProbe {
            delay: Duration::from_millis(20),
            delays: [("p0".to_string(), Duration::from_millis(80))].into(),
            failing: ["p3".to_string()].into(),
            ..Default::default()
        }
        .with_objects(&["p0/a", "p1/b", "p2/c", "p3/d", "p4/e"])
        .await;
        let peak = probe.peak.clone();
        let store = DataStore::new(Arc::new(probe));
        let prefixes: Vec<ObjectPath> = (0..6).map(|i| ObjectPath::from(format!("p{i}"))).collect();

        let listed = store.list_many(&prefixes, 3).unwrap();
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        let slots: Vec<Option<Vec<String>>> = listed
            .into_iter()
            .map(|r| {
                r.ok()
                    .map(|objects| objects.iter().map(|o| o.location.to_string()).collect())
            })
            .collect();
        let some = |key: &str| Some(vec![key.to_string()]);
        assert_eq!(
            slots,
            [
                some("p0/a"),
                some("p1/b"),
                some("p2/c"),
                None,
                some("p4/e"),
                Some(vec![]),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_many_max_bytes_rejects_oversized_object() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.path().join("ok.bin"), vec![0u8; 8]).unwrap();
        let (store, _) = build_store(dir.path().to_str().unwrap()).unwrap();

        let res = store
            .get_many(
                &[ObjectPath::from("ok.bin"), ObjectPath::from("big.bin")],
                4,
                Some(10),
            )
            .unwrap();
        assert!(res[0].is_ok(), "8-byte object is under the 10-byte cap");
        assert!(res[1].is_err(), "100-byte object exceeds the cap → Err");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn local_store_list() {
        let (store, prefix) = build_store("testdata/radar").unwrap_or_else(|_| {
            // Tests may run from crate directory or workspace root
            build_store("../../testdata/radar").expect("Cannot find testdata/radar")
        });
        let entries = store.list(&prefix).unwrap();
        assert!(!entries.is_empty(), "Should find radar test files");
        for entry in &entries {
            let name = entry.location.filename().unwrap_or_default();
            assert!(name.ends_with(".tif"), "Expected .tif files, got {name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn local_store_get_range() {
        let (store, _prefix) = build_store("testdata/radar").unwrap_or_else(|_| {
            build_store("../../testdata/radar").expect("Cannot find testdata/radar")
        });

        // List files and read the TIFF header (first 4 bytes) of the first one
        let entries = store.list(&ObjectPath::from("")).unwrap();
        let first = &entries[0].location;
        let header = store.get_range(first, 0..4).unwrap();
        // TIFF magic: II (little-endian) = 0x49 0x49 0x2A 0x00
        assert_eq!(&header[0..2], b"II", "Expected little-endian TIFF header");
    }

    // get_range_on must work when called from a thread that is NOT a Tokio
    // worker (mirrors the rayon tile-fetch pool): it should drive the fetch on
    // the supplied handle, without ambient runtime lookup or spinning up a new
    // Runtime per call (#222).
    #[tokio::test(flavor = "multi_thread")]
    async fn get_range_on_from_foreign_thread() {
        let (store, _prefix) = build_store("testdata/radar")
            .unwrap_or_else(|_| build_store("../../testdata/radar").expect("testdata/radar"));
        let entries = store.list(&ObjectPath::from("")).unwrap();
        let first = entries[0].location.clone();

        let handle = tokio::runtime::Handle::current();
        let store_ref = &store;
        // A plain OS thread has no current Tokio handle (like a rayon worker).
        let header = std::thread::scope(|s| {
            s.spawn(|| store_ref.get_range_on(&first, 0..4, &handle).unwrap())
                .join()
                .unwrap()
        });
        assert_eq!(&header[0..2], b"II", "Expected little-endian TIFF header");
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interactive_deadline_cancels_storage_future_and_leaves_background_unrestricted() {
        let store = DataStore::new(Arc::new(object_store::memory::InMemory::new()));
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let cancelled = Arc::new(AtomicBool::new(false));
            struct Dropped(Arc<AtomicBool>);
            impl Drop for Dropped {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let scope = ds_core::deadline::enter(Some(
                std::time::Instant::now() + std::time::Duration::from_millis(30),
            ));
            let dropped = Dropped(cancelled.clone());
            let result: Result<(), _> =
                store.block_on_with(Some(&handle), FetchBudget::Request, None, async {
                    let _dropped = dropped;
                    std::future::pending().await
                });
            assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
            assert!(cancelled.load(Ordering::SeqCst));
            // Expired requests must not start another source operation/retry.
            let result: Result<(), _> =
                store.block_on_with(Some(&handle), FetchBudget::Request, None, async {
                    panic!("expired I/O was polled")
                });
            assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
            drop(scope);
            assert!(ds_core::deadline::current().is_none());
            let result: Result<u8, _> =
                store.block_on_with(Some(&handle), FetchBudget::Request, None, async {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    Ok(42)
                });
            assert_eq!(result.unwrap(), 42);
        })
        .await
        .unwrap();
    }

    /// The bytes of a read that must not have been refused.
    fn read<T>(answer: ReadAnswer<T>) -> T {
        match answer {
            ReadAnswer::Read(bytes) => bytes,
            ReadAnswer::Refused(refusal) => panic!("refused: {refusal}"),
        }
    }

    /// #1496: `head_or_refusal` answers a missing object and one these
    /// credentials may not read as refusals, as `get_or_refusal` does, with
    /// the object's metadata otherwise; a failed HEAD stays an error, and an
    /// expired deadline is `DeadlineExceeded`, never a refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn head_or_refusal_separates_refusals_from_failures() {
        use crate::test_store::MetaStore;
        let meta = MetaStore::default();
        meta.put_body("present.h5", &b"data"[..]);
        for key in ["forbidden.h5", "failing.h5"] {
            meta.set(key, 4, None);
        }
        meta.forbidden.lock().unwrap().insert("forbidden.h5".into());
        meta.failing.lock().unwrap().insert("failing.h5".into());
        let store = DataStore::new(Arc::new(meta));
        let path = ObjectPath::from;
        assert_eq!(
            read(store.head_or_refusal(&path("present.h5")).unwrap()).size,
            4
        );
        assert_eq!(
            store.head_or_refusal(&path("missing.h5")).unwrap(),
            ReadAnswer::Refused(RangeRefusal::NotFound)
        );
        assert_eq!(
            store.head_or_refusal(&path("forbidden.h5")).unwrap(),
            ReadAnswer::Refused(RangeRefusal::Forbidden)
        );
        assert!(matches!(
            store.head_or_refusal(&path("failing.h5")),
            Err(DataServerError::Storage(_))
        ));
        tokio::task::spawn_blocking(move || {
            let _scope = ds_core::deadline::enter(Some(std::time::Instant::now()));
            for key in ["missing.h5", "present.h5"] {
                assert!(matches!(
                    store.head_or_refusal(&path(key)),
                    Err(DataServerError::DeadlineExceeded)
                ));
            }
        })
        .await
        .unwrap();
    }

    /// #1046: `get_or_refusal[_on]` answers "the object is gone" and "these
    /// credentials may not read it" as refusals, apart from "this read
    /// failed" (`Err`): a 5xx is an error, and an expired deadline is
    /// `DeadlineExceeded`, never a refusal, so a caller can negatively cache
    /// only the former. The ranged read answers the same refusals.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_or_refusal_separates_refusals_from_failures() {
        use crate::test_store::MetaStore;
        let meta = MetaStore::default();
        meta.put_body("present.h5", &b"data"[..]);
        for key in ["forbidden.h5", "failing.h5"] {
            meta.set(key, 4, None);
        }
        meta.forbidden.lock().unwrap().insert("forbidden.h5".into());
        meta.failing.lock().unwrap().insert("failing.h5".into());
        let store = DataStore::new(Arc::new(meta));
        let (missing, present) = (
            ObjectPath::from("missing.h5"),
            ObjectPath::from("present.h5"),
        );
        let (forbidden, failing) = (
            ObjectPath::from("forbidden.h5"),
            ObjectPath::from("failing.h5"),
        );
        assert_eq!(
            read(store.get_or_refusal(&present, None).unwrap()),
            &b"data"[..]
        );
        assert_eq!(
            store.get_or_refusal(&forbidden, None).unwrap(),
            ReadAnswer::Refused(RangeRefusal::Forbidden)
        );
        assert_eq!(
            store
                .get_ranges_or_refusal(&forbidden, &[0..2, 3..4])
                .unwrap(),
            ReadAnswer::Refused(RangeRefusal::Forbidden)
        );
        assert!(matches!(
            store.get_or_refusal(&failing, None),
            Err(DataServerError::Storage(_))
        ));
        assert!(
            matches!(store.get_opt(&forbidden), Err(DataServerError::Storage(_))),
            "`get_opt` keeps a refusal other than a missing object an error"
        );
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            assert_eq!(
                store.get_or_refusal_on(&missing, None, &handle).unwrap(),
                ReadAnswer::Refused(RangeRefusal::NotFound)
            );
            assert_eq!(
                store.get_or_refusal_on(&forbidden, None, &handle).unwrap(),
                ReadAnswer::Refused(RangeRefusal::Forbidden)
            );
            assert_eq!(
                read(store.get_or_refusal_on(&present, None, &handle).unwrap()),
                &b"data"[..]
            );
            let _scope = ds_core::deadline::enter(Some(std::time::Instant::now()));
            for path in [&missing, &present, &forbidden] {
                assert!(matches!(
                    store.get_or_refusal_on(path, None, &handle),
                    Err(DataServerError::DeadlineExceeded)
                ));
            }
        })
        .await
        .unwrap();
    }

    /// #1047: `get_ranges_or_refusal[_on]` returns each range's bytes in
    /// input order and counts them, keeps a missing object (a refusal) apart
    /// from a failed read, and answers an expired deadline without reading.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_ranges_or_refusal_reads_ranges_and_separates_missing_from_deadline() {
        use object_store::ObjectStoreExt;
        let inner = object_store::memory::InMemory::new();
        let present = ObjectPath::from("present.h5");
        let data: Vec<u8> = (0..=255).collect();
        inner
            .put(&present, object_store::PutPayload::from(data))
            .await
            .unwrap();
        let store = DataStore::new(Arc::new(inner));
        let handle = tokio::runtime::Handle::current();
        let ranges = [200..203, 4..6];
        let parts = read(store.get_ranges_or_refusal(&present, &ranges).unwrap());
        assert_eq!(parts, [&[200u8, 201, 202][..], &[4, 5][..]]);
        assert_eq!(store.bytes_read(), 5);
        tokio::task::spawn_blocking(move || {
            let missing = ObjectPath::from("missing.h5");
            assert_eq!(
                store
                    .get_ranges_or_refusal_on(&missing, &ranges, &handle)
                    .unwrap(),
                ReadAnswer::Refused(RangeRefusal::NotFound)
            );
            let parts = store.get_ranges_or_refusal_on(&present, &ranges, &handle);
            assert_eq!(read(parts.unwrap())[1].as_ref(), &[4, 5]);
            let _scope = ds_core::deadline::enter(Some(std::time::Instant::now()));
            assert!(matches!(
                store.get_ranges_or_refusal_on(&missing, &ranges, &handle),
                Err(DataServerError::DeadlineExceeded)
            ));
            assert!(matches!(
                store.get_ranges_or_refusal(&present, &ranges),
                Err(DataServerError::DeadlineExceeded)
            ));
        })
        .await
        .unwrap();
    }

    /// #999: reads started with `start_get_or_refusal` run concurrently on
    /// the runtime and are collected in any order; a missing or forbidden
    /// object is a refusal, apart from a failed read, which `failed`
    /// reports (#1046). #1127:
    /// threads holding one read share its GET; a waiter's deadline ends its
    /// own wait, not the read; and a read asked for past the deadline is
    /// never sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn started_reads_overlap_are_shared_and_waits_keep_their_own_deadline() {
        use crate::test_store::MetaStore;
        use std::time::{Duration, Instant};
        let meta = Arc::new(MetaStore {
            delay: Duration::from_millis(200),
            ..MetaStore::default()
        });
        for key in ["a", "b", "c", "failing", "forbidden"] {
            meta.set(key, 0, None);
        }
        meta.failing.lock().unwrap().insert("failing".to_string());
        meta.forbidden
            .lock()
            .unwrap()
            .insert("forbidden".to_string());
        let store = DataStore::new(meta.clone());
        let handle = tokio::runtime::Handle::current();
        let on_worker = (store.clone(), handle.clone());
        tokio::task::spawn_blocking(move || {
            let start =
                |key: &str| store.start_get_or_refusal(&ObjectPath::from(key), None, &handle);
            let reads: Vec<_> = ["a", "b", "c", "missing", "failing", "forbidden"]
                .into_iter()
                .map(start)
                .collect();
            let mut results: Vec<_> = reads
                .iter()
                .rev()
                .map(|read| read.wait(Some(&handle)))
                .collect();
            results.reverse();
            assert_eq!(
                meta.peak.load(Ordering::SeqCst),
                6,
                "every read was in flight before the first was collected"
            );
            for result in &results[..3] {
                assert_eq!(result.as_ref().unwrap(), &ReadAnswer::Read(Bytes::new()));
            }
            assert!(
                matches!(results[3], Ok(ReadAnswer::Refused(RangeRefusal::NotFound))),
                "missing: {:?}",
                results[3]
            );
            assert!(
                matches!(results[4], Err(DataServerError::Storage(_))),
                "a failed read is an error, not a missing object: {:?}",
                results[4]
            );
            assert!(
                matches!(results[5], Ok(ReadAnswer::Refused(RangeRefusal::Forbidden))),
                "forbidden: {:?}",
                results[5]
            );
            let failed: Vec<_> = reads.iter().map(PendingGet::failed).collect();
            assert_eq!(failed, [false, false, false, false, true, false]);
            drop(reads);

            meta.gets.store(0, Ordering::SeqCst);
            let shared = start("a");
            std::thread::scope(|scope| {
                for _ in 0..3 {
                    scope.spawn(|| {
                        assert_eq!(read(shared.wait(Some(&handle)).unwrap()), &b""[..]);
                    });
                }
            });
            assert_eq!(
                meta.gets.load(Ordering::SeqCst),
                1,
                "three waiters, one GET"
            );

            let slow = start("b");
            let scope = ds_core::deadline::enter(Some(Instant::now() + Duration::from_millis(50)));
            assert!(matches!(
                slow.wait(Some(&handle)),
                Err(DataServerError::DeadlineExceeded)
            ));
            drop(scope);
            assert_eq!(
                read(slow.wait(Some(&handle)).unwrap()),
                &b""[..],
                "the read went on past the first waiter's deadline"
            );

            meta.gets.store(0, Ordering::SeqCst);
            let _scope = ds_core::deadline::enter(Some(Instant::now()));
            let expired = start("a");
            assert!(expired.failed(), "an expired read is not joined");
            assert!(matches!(
                expired.wait(Some(&handle)),
                Err(DataServerError::DeadlineExceeded)
            ));
            assert_eq!(
                meta.gets.load(Ordering::SeqCst),
                0,
                "an expired read is not sent"
            );
        })
        .await
        .unwrap();

        // A runtime worker collects through `block_in_place` (`None`).
        let (store, handle) = on_worker;
        let collected = tokio::spawn(async move {
            store
                .start_get_or_refusal(&ObjectPath::from("b"), None, &handle)
                .wait(None)
        });
        assert!(matches!(collected.await.unwrap(), Ok(ReadAnswer::Read(_))));
    }

    /// #1261: `start_get_ranges_or_refusal` runs `get_ranges_or_refusal` as
    /// a task, as `start_get_or_refusal` runs `get_or_refusal`: reads
    /// started before the first is collected overlap, each comes back one
    /// buffer per range in input order and counted, a missing object is a
    /// refusal, and a read asked for past the deadline is never sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn started_ranged_reads_overlap_and_answer_as_get_ranges_or_refusal() {
        use object_store::throttle::{ThrottleConfig, ThrottledStore};
        use object_store::ObjectStoreExt;
        use std::time::{Duration, Instant};
        let inner = object_store::memory::InMemory::new();
        let data: Vec<u8> = (0..=255).collect();
        for key in ["a.h5", "b.h5"] {
            let payload = object_store::PutPayload::from(data.clone());
            inner.put(&ObjectPath::from(key), payload).await.unwrap();
        }
        let delay = Duration::from_millis(200);
        let config = ThrottleConfig {
            wait_get_per_call: delay,
            ..ThrottleConfig::default()
        };
        let store = DataStore::new(Arc::new(ThrottledStore::new(inner, config)));
        let handle = tokio::runtime::Handle::current();
        let on_worker = (store.clone(), handle.clone());
        let ranges = [200..203, 4..6];
        tokio::task::spawn_blocking(move || {
            let start = |key: &str| {
                store.start_get_ranges_or_refusal(&ObjectPath::from(key), &ranges, &handle)
            };
            let started = Instant::now();
            let reads = ["a.h5", "b.h5", "missing.h5"].map(start);
            for ranged in &reads[..2] {
                let parts = read(ranged.wait(Some(&handle)).unwrap());
                assert_eq!(parts, [&[200u8, 201, 202][..], &[4, 5][..]]);
            }
            assert_eq!(
                reads[2].wait(Some(&handle)).unwrap(),
                ReadAnswer::Refused(RangeRefusal::NotFound)
            );
            assert!(!reads[2].failed(), "a missing object is not a failed read");
            assert!(
                started.elapsed() < delay * 3,
                "three reads of two ranges each overlapped: {:?}",
                started.elapsed()
            );
            assert_eq!(store.bytes_read(), 10);

            let _scope = ds_core::deadline::enter(Some(Instant::now()));
            let expired = start("a.h5");
            assert!(expired.failed());
            assert!(matches!(
                expired.wait(Some(&handle)),
                Err(DataServerError::DeadlineExceeded)
            ));
            assert_eq!(store.bytes_read(), 10, "an expired read is not sent");
        })
        .await
        .unwrap();

        // A runtime worker collects through `block_in_place` (`None`).
        let (store, handle) = on_worker;
        let collected = tokio::spawn(async move {
            store
                .start_get_ranges_or_refusal(&ObjectPath::from("b.h5"), &[0..2, 9..10], &handle)
                .wait(None)
        });
        let parts = read(collected.await.unwrap().unwrap());
        assert_eq!(parts, [&[0u8, 1][..], &[9][..]]);
    }
}

/// Fetch budgets (#1011): a background fetch outlasts object_store's
/// retry of a stalled attempt; a request fetch does not wait for it.
#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::test_util::{self, StalledBody};
    use object_store::{BackoffConfig, ClientConfigKey, ClientOptions, PutPayload};
    use std::time::Duration;

    /// `ATTEMPT_TIMEOUT` is object_store's own per-attempt default, and the
    /// background budget holds a stalled attempt plus a whole retry.
    #[test]
    fn background_budget_holds_a_stalled_attempt_and_a_whole_retry() {
        assert_eq!(
            ClientOptions::default()
                .get_config_value(&ClientConfigKey::Timeout)
                .as_deref(),
            Some("30s")
        );
        let backoff = BackoffConfig::default().init_backoff;
        assert!(
            FetchBudget::Background.timeout() >= 2 * DataStore::ATTEMPT_TIMEOUT + backoff,
            "the background budget must outlast a stalled attempt and its retry"
        );
        assert_eq!(FetchBudget::Request.timeout(), Duration::from_secs(30));
        // S3's longer back-off (#1355) keeps that room: object_store retries
        // for as long as the background budget runs. Six retries: a
        // throttling bucket's back-off waits between them too (#1530).
        let s3 = &S3_RETRY.backoff;
        assert_eq!(
            (
                s3.init_backoff,
                s3.max_backoff,
                s3.base,
                S3_RETRY.max_retries
            ),
            (Duration::from_millis(500), Duration::from_secs(4), 2.0, 6)
        );
        assert_eq!(S3_RETRY.retry_timeout, FetchBudget::Background.timeout());
        assert!(S3_RETRY.retry_timeout >= 2 * DataStore::ATTEMPT_TIMEOUT + s3.init_backoff);
    }

    /// `scan.nc` holding ten bytes, every GET of it stalling
    /// [`test_util::STALL`]: past the request budget, within the background
    /// one.
    fn stalled_store() -> (Arc<StalledBody>, DataStore, ObjectPath) {
        let path = ObjectPath::from("scan.nc");
        let stalled = StalledBody::with_objects([(path.as_ref(), &b"0123456789"[..])]);
        let store = DataStore::new(stalled.clone());
        (stalled, store, path)
    }

    /// A budgeted entry point called the way a caller on a runtime calls it.
    type Read = fn(&DataStore, &ObjectPath, FetchBudget) -> Result<Bytes, DataServerError>;

    /// The public entry points that take a budget (#1055).
    const BUDGETED: [(&str, Read); 3] = [
        ("get_with_budget", |store, path, budget| {
            store.get_with_budget(path, budget)
        }),
        ("get_range_with_budget", |store, path, budget| {
            store.get_range_with_budget(path, 0..10, budget)
        }),
        ("get_many_with_budget", |store, path, budget| {
            store
                .get_many_with_budget(std::slice::from_ref(path), 1, Some(10), budget)?
                .remove(0)
        }),
    ];

    /// `read` of a stalled `scan.nc` under `budget`, through the public
    /// entry point on a paused clock ([`test_util::run_stalled`]).
    fn stalled_read(read: Read, budget: FetchBudget) -> Result<Bytes, DataServerError> {
        let (stalled, store, path) = stalled_store();
        let result = test_util::run_stalled(&stalled, move || read(&store, &path, budget));
        assert_eq!(stalled.stalled(), 1, "the read stalled once");
        result
    }

    /// #1011, #1055: each public entry point keeps the budget it is given.
    /// A GET stalled for longer than the request budget completes under
    /// the background budget and times out under the request budget, its
    /// error naming the object. An entry point that dropped its budget for
    /// the other one fails one of the two.
    #[test]
    fn budgeted_entry_points_keep_their_budget() {
        for (name, read) in BUDGETED {
            assert_eq!(
                stalled_read(read, FetchBudget::Background).unwrap(),
                &b"0123456789"[..],
                "{name}: the background budget outlasts the stall"
            );
            match stalled_read(read, FetchBudget::Request) {
                Err(DataServerError::Storage(message)) => assert!(
                    message.ends_with("`scan.nc` timed out after 30s"),
                    "{name}: {message}"
                ),
                other => panic!("{name}: the request budget must time out, got {other:?}"),
            }
        }
    }

    /// The entry points without a budget take the request budget, and
    /// their timeouts name the object too (#1055).
    #[test]
    fn unbudgeted_entry_points_take_the_request_budget() {
        let reads: [(&str, Read); 3] = [
            ("get", |store, path, _| store.get(path)),
            ("get_range", |store, path, _| store.get_range(path, 0..10)),
            ("get_many", |store, path, _| {
                store
                    .get_many(std::slice::from_ref(path), 1, None)?
                    .remove(0)
            }),
        ];
        for (name, read) in reads {
            match stalled_read(read, FetchBudget::Background) {
                Err(DataServerError::Storage(message)) => assert!(
                    message.ends_with("`scan.nc` timed out after 30s"),
                    "{name}: {message}"
                ),
                other => panic!("{name}: the request budget must time out, got {other:?}"),
            }
        }
    }

    /// A request deadline in scope still bounds a background fetch.
    #[test]
    fn a_request_deadline_bounds_the_background_budget() {
        let (stalled, store, path) = stalled_store();
        let result = test_util::run_stalled(&stalled, move || {
            let _deadline =
                ds_core::deadline::enter(Some(std::time::Instant::now() + Duration::from_secs(5)));
            store.get_with_budget(&path, FetchBudget::Background)
        });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
    }

    /// The public entry points count the bytes they read.
    #[tokio::test(flavor = "multi_thread")]
    async fn budgeted_entry_points_count_bytes() {
        let inner = object_store::memory::InMemory::new();
        let path = ObjectPath::from("scan.nc");
        inner
            .put(&path, PutPayload::from_static(b"abc"))
            .await
            .unwrap();
        let store = DataStore::new(Arc::new(inner));
        assert_eq!(
            store
                .get_with_budget(&path, FetchBudget::Background)
                .unwrap(),
            &b"abc"[..]
        );
        let many = store
            .get_many_with_budget(
                std::slice::from_ref(&path),
                4,
                None,
                FetchBudget::Background,
            )
            .unwrap();
        assert_eq!(many[0].as_ref().unwrap(), &b"abc"[..]);
        assert_eq!(store.bytes_read(), 6);
    }

    /// `count` objects `k0`, `k1`, …, object `i` holding ten bytes of `i`,
    /// every GET taking `delay`.
    async fn slow_reads(count: usize, delay: Duration) -> Arc<crate::test_util::SlowReads> {
        let store = crate::test_util::SlowReads::new(delay);
        for i in 0..count {
            store
                .inner
                .put(
                    &ObjectPath::from(format!("k{i}")),
                    PutPayload::from(vec![i as u8; 10]),
                )
                .await
                .unwrap();
        }
        Arc::new(store)
    }

    /// Bytes 2..5 of each of `count` objects.
    fn header_reads(count: usize) -> Vec<(ObjectPath, Range<usize>)> {
        (0..count)
            .map(|i| (ObjectPath::from(format!("k{i}")), 2..5))
            .collect()
    }

    /// A range batch keeps `concurrency` reads in flight and never more, so
    /// ten one-second reads three at a time take four seconds, not ten
    /// (#1042). Each slot holds its own read's range, in input order.
    #[tokio::test(start_paused = true)]
    async fn a_range_batch_overlaps_its_reads_up_to_the_bound() {
        let slow = slow_reads(10, Duration::from_secs(1)).await;
        let store = DataStore::new(slow.clone());
        let started = tokio::time::Instant::now();
        let until = (started + Duration::from_secs(3600)).into_std();

        let read = store
            .read_ranges(&header_reads(10), 3, FetchBudget::Background, None, until)
            .await;
        let elapsed = started.elapsed();
        assert!(
            (Duration::from_secs(4)..Duration::from_secs(5)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert_eq!(slow.peak.load(Ordering::SeqCst), 3);
        for (i, slot) in read.iter().enumerate() {
            let bytes = slot.as_ref().expect("finished").as_ref().unwrap();
            assert_eq!(bytes, &[i as u8; 3][..]);
        }
    }

    /// A range batch ends at `until`: the reads that finished keep their
    /// bytes, a read still in flight is dropped and one not yet started
    /// never starts, both `None`.
    #[tokio::test(start_paused = true)]
    async fn a_range_batch_ends_at_until() {
        let slow = slow_reads(6, Duration::from_secs(1)).await;
        let store = DataStore::new(slow.clone());
        let started = tokio::time::Instant::now();
        let until = (started + Duration::from_millis(1500)).into_std();

        let read = store
            .read_ranges(&header_reads(6), 2, FetchBudget::Background, None, until)
            .await;
        assert_eq!(started.elapsed(), Duration::from_millis(1500));
        let finished: Vec<bool> = read
            .iter()
            .map(|slot| matches!(slot, Some(Ok(_))))
            .collect();
        assert_eq!(finished, [true, true, false, false, false, false]);
        assert!(read[2..].iter().all(Option::is_none));
        // k2 and k3 were in flight at `until`; k4 and k5 never started.
        assert_eq!(*slow.started.lock().unwrap(), ["k0", "k1", "k2", "k3"]);
        assert_eq!(slow.active.load(Ordering::SeqCst), 0);
    }

    /// The public entry point reads on the ambient runtime, counts the bytes
    /// of the reads that finished and keeps a failed read in its slot; once
    /// `until` has passed it starts nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_batch_counts_bytes_and_keeps_failures_in_their_slot() {
        let slow = slow_reads(2, Duration::ZERO).await;
        let store = DataStore::new(slow.clone());
        let mut reads = header_reads(2);
        reads.push((ObjectPath::from("missing"), 0..4));
        let later = std::time::Instant::now() + Duration::from_secs(60);

        let read = store
            .get_range_many(&reads, 4, FetchBudget::Background, later)
            .unwrap();
        assert_eq!(read[0].as_ref().unwrap().as_ref().unwrap(), &[0u8; 3][..]);
        assert_eq!(read[1].as_ref().unwrap().as_ref().unwrap(), &[1u8; 3][..]);
        assert!(matches!(read[2], Some(Err(_))), "{:?}", read[2]);
        assert_eq!(store.bytes_read(), 6);

        slow.started.lock().unwrap().clear();
        let read = store
            .get_range_many(
                &reads,
                4,
                FetchBudget::Background,
                std::time::Instant::now(),
            )
            .unwrap();
        assert!(read.iter().all(Option::is_none));
        assert!(slow.started.lock().unwrap().is_empty());
        assert_eq!(store.bytes_read(), 6);
    }
}

/// Range reads for remote files read in place (#1067): budgeted reads on a
/// supplied runtime, reads conditional on the object's version, and
/// per-host request limits.
#[cfg(test)]
mod range_tests {
    use super::*;
    use crate::test_store::{JsonLog, MetaStore, RangeServer};
    use chrono::{DateTime, Utc};
    use object_store::PutPayload;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// The budgeted range read works from a thread without a runtime and
    /// counts its bytes; a request deadline still bounds it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_budgeted_range_read_runs_on_the_supplied_handle() {
        let inner = object_store::memory::InMemory::new();
        let path = ObjectPath::from("meps.nc");
        inner
            .put(&path, PutPayload::from_static(b"0123456789"))
            .await
            .unwrap();
        let store = DataStore::new(Arc::new(inner));
        let handle = tokio::runtime::Handle::current();
        let read = std::thread::scope(|s| {
            s.spawn(|| {
                let read = store
                    .get_range_on_with_budget(&path, 2..6, &handle, FetchBudget::Background)
                    .unwrap();
                let _scope = ds_core::deadline::enter(Some(std::time::Instant::now()));
                let expired =
                    store.get_range_on_with_budget(&path, 2..6, &handle, FetchBudget::Background);
                assert!(matches!(expired, Err(DataServerError::DeadlineExceeded)));
                read
            })
            .join()
            .unwrap()
        });
        assert_eq!(read, &b"2345"[..]);
        assert_eq!(store.bytes_read(), 4);
    }

    /// An object store that honours the preconditions: a rewrite of the
    /// same size or a delete is `Changed`, never the new bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conditional_read_of_a_replaced_object_is_changed() {
        let store = DataStore::new(Arc::new(object_store::memory::InMemory::new()));
        let path = ObjectPath::from("meps.nc");
        store
            .inner()
            .put(&path, PutPayload::from_static(b"0123456789"))
            .await
            .unwrap();
        let version = ObjectVersion::from(&store.head(&path).unwrap());
        let read = |version: &ObjectVersion| {
            store
                .get_range_if_unmodified(&path, 2..5, version, FetchBudget::Request)
                .unwrap()
        };
        assert_eq!(read(&version), RangeRead::Read(Bytes::from_static(b"234")));
        assert_eq!(store.bytes_read(), 3);

        store
            .inner()
            .put(&path, PutPayload::from_static(b"abcdefghij"))
            .await
            .unwrap();
        assert_eq!(read(&version), RangeRead::Changed, "If-Match");
        let undated = ObjectVersion {
            e_tag: None,
            ..version.clone()
        };
        assert_eq!(read(&undated), RangeRead::Changed, "If-Unmodified-Since");
        store.inner().delete(&path).await.unwrap();
        assert_eq!(read(&version), RangeRead::Changed, "gone");
        assert_eq!(
            store.bytes_read(),
            3,
            "a changed object's bytes are not read"
        );
    }

    /// Over HTTP: the GET carries `If-Unmodified-Since`, a 412 is
    /// `Changed`, and so is a 206 from a server that ignores the header but
    /// names another `Last-Modified` or size. A 404 is `Changed` too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conditional_read_over_http_sends_and_checks_the_version() {
        let modified = at("2026-10-17T08:00:00Z");
        let server = RangeServer::new(b"0123456789", modified);
        let (store, path) = build_http_store(&format!("{}/object", server.url)).unwrap();
        let version = ObjectVersion::from(&store.head(&path).unwrap());
        assert_eq!(
            version,
            ObjectVersion {
                size: 10,
                last_modified: Some(modified),
                e_tag: None
            }
        );
        let read = |path: &ObjectPath| {
            store
                .get_range_if_unmodified(path, 2..5, &version, FetchBudget::Request)
                .unwrap()
        };

        assert_eq!(read(&path), RangeRead::Read(Bytes::from_static(b"234")));
        let request = server.object.lock().unwrap().last_request.clone();
        assert!(request.contains("range: bytes=2-4"), "{request}");
        let since = modified.format("%a, %d %b %Y %H:%M:%S gmt").to_string();
        assert!(
            request.contains(&format!("if-unmodified-since: {}", since.to_lowercase())),
            "{request}"
        );

        server.replace(b"abcdefghij", at("2026-10-17T09:00:00Z"));
        assert_eq!(read(&path), RangeRead::Changed, "412");
        server.object.lock().unwrap().ignore_preconditions = true;
        assert_eq!(read(&path), RangeRead::Changed, "another Last-Modified");
        server.replace(b"abcdefghijk", modified);
        assert_eq!(read(&path), RangeRead::Changed, "another size");
        server.replace(b"abcdefghij", modified);
        assert_eq!(
            read(&path),
            RangeRead::Read(Bytes::from_static(b"cde")),
            "a same-second rewrite of the same size is beyond any HTTP check"
        );
        assert_eq!(
            read(&ObjectPath::from("missing")),
            RangeRead::Changed,
            "404"
        );
    }

    /// A range read that no retry can change is an answer, not an error
    /// (#1074): a missing key, and a range past the object's end, which
    /// the store clamps into a short body.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_of_a_gone_or_shorter_object_is_refused() {
        let store = DataStore::new(Arc::new(object_store::memory::InMemory::new()));
        let path = ObjectPath::from("cog.tif");
        store
            .inner()
            .put(&path, PutPayload::from_static(b"0123456789"))
            .await
            .unwrap();
        let read = |path: &ObjectPath, range| store.get_range_or_refusal(path, range).unwrap();
        assert_eq!(
            read(&path, 2..5),
            RangeAnswer::Read(Bytes::from_static(b"234"))
        );
        assert_eq!(
            read(&path, 8..12),
            RangeAnswer::Refused(RangeRefusal::Truncated)
        );
        assert_eq!(
            read(&ObjectPath::from("gone.tif"), 2..5),
            RangeAnswer::Refused(RangeRefusal::NotFound)
        );
        assert_eq!(store.bytes_read(), 3, "a refused range reads nothing");
    }

    /// Over HTTP, by status: 404 and 403 are refusals, and so is a 416 for
    /// a range starting past the end, and a 206 naming a total size short
    /// of the range. object_store keeps 403 and 416 only in its error text
    /// there, so this pins that text. Any other client error stays an
    /// error.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_range_over_http_is_typed_by_status() {
        let server = RangeServer::new(b"0123456789", at("2026-10-17T08:00:00Z"));
        let (store, path) = build_http_store(&format!("{}/object", server.url)).unwrap();
        let read = |path: &ObjectPath, range| store.get_range_or_refusal(path, range);

        assert_eq!(
            read(&path, 2..5).unwrap(),
            RangeAnswer::Read(Bytes::from_static(b"234"))
        );
        assert_eq!(
            read(&ObjectPath::from("missing"), 2..5).unwrap(),
            RangeAnswer::Refused(RangeRefusal::NotFound)
        );
        assert_eq!(
            read(&path, 12..20).unwrap(),
            RangeAnswer::Refused(RangeRefusal::Truncated),
            "416"
        );
        assert_eq!(
            read(&path, 8..12).unwrap(),
            RangeAnswer::Refused(RangeRefusal::Truncated),
            "a shorter total size"
        );
        server.object.lock().unwrap().status = Some("403 Forbidden");
        assert_eq!(
            read(&path, 2..5).unwrap(),
            RangeAnswer::Refused(RangeRefusal::Forbidden)
        );
        server.object.lock().unwrap().status = Some("400 Bad Request");
        assert!(read(&path, 2..5).is_err(), "not a refusal");
        assert_eq!(store.bytes_read(), 3);
    }

    /// A request limit bounds the operations in flight, and a limit taken
    /// from a limited store stacks on it: a background share of 2 within a
    /// host's 4.
    #[tokio::test(flavor = "multi_thread")]
    async fn request_limits_bound_and_stack() {
        let meta = Arc::new(MetaStore {
            delay: std::time::Duration::from_millis(20),
            ..MetaStore::default()
        });
        let paths: Vec<ObjectPath> = (0..12).map(|i| ObjectPath::from(format!("k{i}"))).collect();
        for path in &paths {
            meta.set(path.as_ref(), 1, None);
        }
        let host = DataStore::new(meta.clone()).with_request_limit(4);
        let background = host.with_request_limit(2);
        let peak = |store: &DataStore| {
            meta.peak.store(0, Ordering::SeqCst);
            assert!(store
                .head_many(&paths, 16)
                .unwrap()
                .iter()
                .all(|head| matches!(head, Ok(Some(_)))));
            meta.peak.load(Ordering::SeqCst)
        };
        assert_eq!(peak(&host), 4);
        assert_eq!(peak(&background), 2);

        meta.peak.store(0, Ordering::SeqCst);
        let both = [host.clone(), background.clone()].map(|store| {
            let paths = paths.clone();
            tokio::task::spawn_blocking(move || store.head_many(&paths, 16).unwrap())
        });
        for task in both {
            task.await.unwrap();
        }
        assert_eq!(meta.peak.load(Ordering::SeqCst), 4, "the host limit holds");
    }

    /// Stores built for one host share its limit, whatever their paths and
    /// whichever collection each names; the first limit named for a host is
    /// kept.
    #[test]
    fn stores_for_one_host_share_its_limit() {
        let (a, path) = build_http_store_limited("http://127.0.0.1:9/meps/a.nc", 8).unwrap();
        let (b, _) = build_http_store_limited("http://127.0.0.1:9/other/", 3).unwrap();
        let (c, _) = build_http_store_limited("http://127.0.0.2:9/meps/a.nc", 8).unwrap();
        assert_eq!(path.as_ref(), "meps/a.nc");
        assert!(a.same_store(&b));
        assert!(!a.same_store(&c));
        let (a, b) = (a.for_collection("meps-sfc"), b.for_collection("meps-pl"));
        assert!(a.same_store(&b), "a collection keeps the host's store");
        assert!(!Arc::ptr_eq(a.inner(), b.inner()), "each names its own");
        let limited = HOST_STORES.lock().unwrap();
        assert_eq!(limited["http://127.0.0.1:9/"].limit, 8);
        drop(limited);
        let idle = requests_to(|host| host == "127.0.0.1:9")
            .into_iter()
            .next()
            .unwrap();
        assert_eq!((idle.limit, idle.in_flight, idle.queued), (8, 0, 0));
    }

    /// Collections naming themselves on one store keep sharing its limits,
    /// the host's and a background share stacked on it (#1233).
    #[tokio::test(flavor = "multi_thread")]
    async fn collections_on_one_store_share_its_limits() {
        let meta = Arc::new(MetaStore {
            delay: std::time::Duration::from_millis(20),
            ..MetaStore::default()
        });
        let paths: Vec<ObjectPath> = (0..12).map(|i| ObjectPath::from(format!("k{i}"))).collect();
        for path in &paths {
            meta.set(path.as_ref(), 1, None);
        }
        let host = DataStore::remote(meta.clone(), "meta.test").with_request_limit(3);
        let background = host.with_request_limit(1);
        let peak = |stores: [DataStore; 2]| {
            meta.peak.store(0, Ordering::SeqCst);
            let paths = paths.clone();
            async move {
                let tasks = stores.map(|store| {
                    let paths = paths.clone();
                    tokio::task::spawn_blocking(move || store.head_many(&paths, 16).unwrap())
                });
                for task in tasks {
                    task.await.unwrap();
                }
            }
        };
        peak([
            host.clone().for_collection("a"),
            host.clone().for_collection("b"),
        ])
        .await;
        assert_eq!(meta.peak.load(Ordering::SeqCst), 3, "the host limit holds");
        peak([
            background.clone().for_collection("a"),
            background.clone().for_collection("b"),
        ])
        .await;
        assert_eq!(meta.peak.load(Ordering::SeqCst), 1, "the share holds");
    }

    /// The lines `read` logs, as the server's `LOG_FORMAT=json` writes them.
    fn logged(read: impl FnOnce()) -> Vec<serde_json::Value> {
        let log = JsonLog::default();
        tracing::subscriber::with_default(log.subscriber(), read);
        log.lines()
    }

    /// object_store's retry lines among `lines`.
    fn retries(lines: &[serde_json::Value]) -> Vec<&serde_json::Value> {
        lines
            .iter()
            .filter(|line| line["target"] == "object_store::client::retry")
            .collect()
    }

    /// The `storage` spans `line` is in, outermost first.
    fn storage_spans(line: &serde_json::Value) -> Vec<&serde_json::Value> {
        line["spans"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|span| span["name"] == "storage")
            .collect()
    }

    /// object_store's line for a retried 429 runs inside the `storage` span
    /// (#1233), which names the collection, the server's host and port and
    /// the object key, never the URL's userinfo or query string.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_retry_line_names_the_collection_source_and_key() {
        let server = RangeServer::new(b"0123456789", at("2026-10-17T08:00:00Z"));
        server
            .object
            .lock()
            .unwrap()
            .fail_next
            .push_back("429 Too Many Requests");
        let address = server.url.trim_start_matches("http://").to_string();
        let url = format!("http://reader:secret@{address}/object?token=abc");
        let (store, path) = build_http_store(&url).unwrap();
        let store = store.for_collection("meps");

        let lines = logged(|| assert_eq!(store.get_range(&path, 2..5).unwrap(), &b"234"[..]));
        let request = server.object.lock().unwrap().last_request.clone();
        assert!(request.starts_with("get /object?token=abc "), "{request}");
        let retries = retries(&lines);
        assert_eq!(retries.len(), 1, "{lines:#?}");
        let retry = retries[0];
        assert!(
            retry["message"].as_str().unwrap().contains("429"),
            "{retry:#}"
        );
        assert_eq!(
            retry["span"],
            serde_json::json!({
                "name": "storage",
                "collection": "meps",
                "store": address,
                "path": "object",
            }),
            "{retry:#}"
        );
        assert_eq!(storage_spans(retry).len(), 1, "{retry:#}");
    }

    /// Two collections on one limited host, one on a background share of
    /// it: each retry line is in one `storage` span naming its own
    /// collection, never in a nested one without it (#1233).
    #[tokio::test(flavor = "multi_thread")]
    async fn retry_lines_of_collections_on_one_host_name_each_once() {
        let server = RangeServer::new(b"0123456789", at("2026-10-17T08:00:00Z"));
        let url = format!("{}/object", server.url);
        let (sfc, path) = build_http_store_limited(&url, 4).unwrap();
        let (pl, _) = build_http_store_limited(&url, 4).unwrap();
        let sfc = sfc.for_collection("meps-sfc");
        let pl = pl.with_request_limit(2).for_collection("meps-pl");
        for (store, collection) in [(&sfc, "meps-sfc"), (&pl, "meps-pl")] {
            server
                .object
                .lock()
                .unwrap()
                .fail_next
                .push_back("503 Service Unavailable");
            let lines = logged(|| assert_eq!(store.head(&path).unwrap().size, 10));
            let retries = retries(&lines);
            assert_eq!(retries.len(), 1, "{lines:#?}");
            let spans = storage_spans(retries[0]);
            assert_eq!(spans.len(), 1, "{:#}", retries[0]);
            assert_eq!(spans[0]["collection"], collection);
            assert_eq!(retries[0]["span"]["collection"], collection);
        }
    }

    /// A line another thread reached first, with no subscriber, during the
    /// capture is still captured (#1414). No other test reaches this line's
    /// callsite, so the order is this test's own.
    #[test]
    fn a_capture_keeps_a_line_another_thread_reached_first() {
        fn line() {
            tracing::info!("line");
        }
        let lines = logged(|| {
            std::thread::spawn(line).join().unwrap();
            line();
        });
        assert_eq!(lines.len(), 1, "{lines:#?}");
    }

    /// A remote store's `store` label is the server's or the bucket
    /// endpoint's host and port, and the bucket: never credentials, a path
    /// or a query string. A local store has none.
    #[test]
    fn store_labels_name_the_host_and_bucket_only() {
        let label = |store: &DataStore| {
            let remote = store.remote.as_ref();
            remote.map(|remote| remote.labels.store.to_string())
        };
        let (virtual_hosted, _) =
            build_store("https://noaa-goes19.s3.us-east-1.amazonaws.com/ABI-L2-CMIPF/").unwrap();
        assert_eq!(
            label(&virtual_hosted).as_deref(),
            Some("s3.us-east-1.amazonaws.com/noaa-goes19")
        );
        let (path_style, _) = build_store("https://s3.waw3-1.cloudferro.com/radar/odim/").unwrap();
        assert_eq!(
            label(&path_style).as_deref(),
            Some("s3.waw3-1.cloudferro.com/radar")
        );
        let parts = build_s3_store_from_parts("http://minio.example:9000", "goes").unwrap();
        assert_eq!(label(&parts).as_deref(), Some("minio.example:9000/goes"));
        let (http, _) =
            build_http_store("https://user:pw@thredds.met.no/thredds/x.nc?token=t").unwrap();
        assert_eq!(label(&http).as_deref(), Some("thredds.met.no"));
        let (limited, _) =
            build_http_store_limited("http://user:pw@127.0.0.3:8080/x.nc?sig=s", 2).unwrap();
        assert_eq!(label(&limited).as_deref(), Some("127.0.0.3:8080"));

        for (endpoint, region, expected) in [
            (None, None, "s3.us-east-1.amazonaws.com/b"),
            (None, Some("eu-north-1"), "s3.eu-north-1.amazonaws.com/b"),
            (Some("minio.example:9000"), None, "minio.example:9000/b"),
            (
                Some("https://key:secret@minio.example:9000/x?X-Amz-Signature=s"),
                None,
                "minio.example:9000/b",
            ),
            (
                Some("key:secret@minio.example/x?sig=s"),
                None,
                "minio.example/b",
            ),
        ] {
            assert_eq!(traced::s3_label(endpoint, region, "b"), expected);
        }

        let dir = tempfile::tempdir().unwrap();
        let (local, _) = build_store(dir.path().to_str().unwrap()).unwrap();
        assert_eq!(label(&local), None);
        let local = local.for_collection("radar");
        assert!(local.remote.is_none(), "no span layer");
    }
}
