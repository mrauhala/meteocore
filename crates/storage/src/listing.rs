//! The ceiling on what one remote listing may return (#1613).
//!
//! A LIST is collected before a scan's filters see it, and object_store
//! reads a WebDAV server's whole `PROPFIND` reply before it parses it. So a
//! prefix holding far more than a collection will ever keep, or a server
//! answering without end, would fill memory on every poll. Three ceilings,
//! one per kind, stop a listing while it is read:
//!
//! - [`MAX_LISTED_ENTRIES`]: the entries of one listing, counted as its
//!   pages arrive, so an S3 LIST stops at the page that crosses it;
//! - [`MAX_PROPFIND_BYTES`]: the one reply an HTTP listing is, counted as it
//!   streams ([`Bounded`], in the transport of every store this crate
//!   builds), or refused unread when its `Content-Length` says so;
//! - [`MAX_PAGED_BYTES`]: the replies of one S3 or Azure listing together.
//!
//! A THREDDS catalog has its own, `discovery::thredds::MAX_CATALOG_BYTES`.
//!
//! **A listing over a ceiling fails; it is never cut short.** S3 lists keys
//! in order, so with dates in the names the newest files come last, and a
//! truncated listing would drop exactly those and look complete. It is an
//! error of its prefix like any failed LIST, on which engines keep what they
//! serve. The first refusal logs one WARN naming the collection, the store,
//! the prefix and the ceiling; the next only after the prefix has listed
//! again or crossed another ceiling. Every one is counted
//! ([`refused_listings`]).
//!
//! The figures, 2026-12-27: the largest prefix a shipped collection lists is
//! FMI's polar volumes for one day, 3456 keys. The largest a public bucket holds for
//! a whole day, wider than any shipped collection asks for, were 209 152
//! (Himawari-9 ISatSS), 80 184 (FMI's radar GeoTIFFs) and 71 468 (GFS). An
//! S3 reply takes 325 to 395 bytes a key, an entry about 250 in memory, so a
//! listing at the ceiling holds about 250 MB. Apache's mod_dav takes 770
//! bytes a file, so its reply reaches its ceiling at about 87 000 files.
//!
//! Local directories have no ceiling: they are the operator's own, and a
//! local mirror of a satellite's tiles passes 200 000 files in a day.

use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::TryStreamExt;
use object_store::client::{
    HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpResponseBody, HttpService,
};
use object_store::path::Path;
use object_store::{ListResult, ObjectMeta, ObjectStore};
use reqwest::header::CONTENT_LENGTH;

use crate::traced::Labels;

/// The most entries one remote listing may return.
pub const MAX_LISTED_ENTRIES: usize = 1_000_000;

/// The most bytes of the one reply that lists an HTTP store's prefix.
pub const MAX_PROPFIND_BYTES: u64 = 64 * 1024 * 1024;

/// The most bytes the pages of one S3 or Azure listing may add up to.
/// [`MAX_LISTED_ENTRIES`] keys at the 395 bytes measured take 377 MiB, so
/// the entry ceiling is the one ordinary keys meet.
pub const MAX_PAGED_BYTES: u64 = 512 * 1024 * 1024;

const _: () = assert!(MAX_LISTED_ENTRIES as u64 * 395 < MAX_PAGED_BYTES);

/// Prefixes whose refusal is remembered, so it is logged once. Dated
/// prefixes come and go; past this many the memory starts afresh, and a
/// prefix still refused is logged once more.
const MAX_STANDING: usize = 4096;

/// The ceilings a listing is held to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub entries: usize,
    pub propfind_bytes: u64,
    pub paged_bytes: u64,
}

impl Limits {
    const DEFAULT: Limits = Limits {
        entries: MAX_LISTED_ENTRIES,
        propfind_bytes: MAX_PROPFIND_BYTES,
        paged_bytes: MAX_PAGED_BYTES,
    };

    /// The ceilings of the store labelled `store`: the constants, or a
    /// test's lower ones ([`lower`]).
    fn of(store: &str) -> Limits {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(limits) = lowered().get(store) {
            return *limits;
        }
        let _ = store;
        Self::DEFAULT
    }
}

/// The ceilings tests lowered, by store label.
#[cfg(any(test, feature = "test-util"))]
fn lowered() -> MutexGuard<'static, BTreeMap<String, Limits>> {
    static LOWERED: LazyLock<Mutex<BTreeMap<String, Limits>>> = LazyLock::new(Default::default);
    LOWERED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hold the store labelled `store` to `limits`, or to the constants again.
#[cfg(any(test, feature = "test-util"))]
pub(crate) fn lower(store: &str, limits: Option<Limits>) {
    match limits {
        Some(limits) => lowered().insert(store.to_string(), limits),
        None => lowered().remove(store),
    };
}

/// The ceiling a listing crossed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Entries,
    Bytes,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Entries => "entries",
            Kind::Bytes => "bytes",
        }
    }
}

/// Why a listing was refused.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the listing is over {max} {}, the most one may return", .kind.name())]
struct Refused {
    kind: Kind,
    max: u64,
}

/// The refusal in `err`'s source chain, if that is what it is.
fn refusal(err: &object_store::Error) -> Option<Refused> {
    let first: Option<&(dyn std::error::Error + 'static)> = Some(err);
    std::iter::successors(first, |err| err.source())
        .find_map(|err| err.downcast_ref::<Refused>())
        .copied()
}

/// One listing in progress: its ceilings, and the bytes of its replies so
/// far.
#[derive(Clone)]
struct Listing {
    limits: Limits,
    bytes: Arc<AtomicU64>,
}

tokio::task_local! {
    /// The listing in progress, set around it by [`bounded`] for the
    /// transport to count its replies against.
    static LISTING: Listing;
}

/// Every object below `prefix` in `store`, a remote store `labels` name.
pub(crate) async fn list(
    store: &Arc<dyn ObjectStore>,
    labels: &Labels,
    prefix: &Path,
) -> object_store::Result<Vec<ObjectMeta>> {
    bounded(labels, prefix, |max| async move {
        let mut listing = store.list(Some(prefix));
        let mut listed = Vec::new();
        while let Some(object) = listing.try_next().await? {
            if listed.len() == max {
                return Err(too_many(max));
            }
            listed.push(object);
        }
        Ok(listed)
    })
    .await
}

/// The objects and common prefixes one level below `prefix`. object_store
/// reads every page before it answers, so the pages' bytes are what stops
/// it early.
pub(crate) async fn list_dir(
    store: &Arc<dyn ObjectStore>,
    labels: &Labels,
    prefix: &Path,
) -> object_store::Result<ListResult> {
    bounded(labels, prefix, |max| async move {
        let listed = store.list_with_delimiter(Some(prefix)).await?;
        if listed.objects.len() + listed.common_prefixes.len() > max {
            return Err(too_many(max));
        }
        Ok(listed)
    })
    .await
}

fn too_many(max: usize) -> object_store::Error {
    generic(Refused {
        kind: Kind::Entries,
        max: max as u64,
    })
}

fn generic(refused: Refused) -> object_store::Error {
    object_store::Error::Generic {
        store: "listing",
        source: Box::new(refused),
    }
}

/// `listing`, handed the most entries it may return, its replies counted,
/// and its refusal reported.
async fn bounded<T, F: std::future::Future<Output = object_store::Result<T>>>(
    labels: &Labels,
    prefix: &Path,
    listing: impl FnOnce(usize) -> F,
) -> object_store::Result<T> {
    let limits = Limits::of(&labels.store);
    let scope = Listing {
        limits,
        bytes: Arc::default(),
    };
    let result = LISTING.scope(scope, listing(limits.entries)).await;
    match result {
        Ok(listed) => {
            state().listed_again(labels, prefix);
            Ok(listed)
        }
        // The refusal alone: object_store wraps the transport's in the
        // request's own words.
        Err(e) => match refusal(&e) {
            Some(refused) => {
                report(labels, prefix, refused);
                Err(generic(refused))
            }
            None => Err(e),
        },
    }
}

/// A collection, its store and a ceiling.
type Counted = (Option<Arc<str>>, Arc<str>, Kind);
/// A collection, its store and a prefix.
type Standing = (Option<Arc<str>>, Arc<str>, String);

/// The refusals so far.
#[derive(Default)]
struct State {
    /// By collection, store and ceiling, since the process started or the
    /// collection was last forgotten.
    counts: BTreeMap<Counted, u64>,
    /// The prefixes refused when last listed, and the ceiling: logged.
    standing: BTreeMap<Standing, Kind>,
}

impl State {
    fn listed_again(&mut self, labels: &Labels, prefix: &Path) {
        if !self.standing.is_empty() {
            self.standing.remove(&standing(labels, prefix));
        }
    }
}

fn standing(labels: &Labels, prefix: &Path) -> Standing {
    (
        labels.collection.clone(),
        labels.store.clone(),
        prefix.to_string(),
    )
}

fn state() -> MutexGuard<'static, State> {
    static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Count `refused`, and log it unless the prefix's last listing met the
/// same ceiling.
fn report(labels: &Labels, prefix: &Path, refused: Refused) {
    let news = {
        let mut state = state();
        let key = (
            labels.collection.clone(),
            labels.store.clone(),
            refused.kind,
        );
        *state.counts.entry(key).or_default() += 1;
        if state.standing.len() >= MAX_STANDING {
            state.standing.clear();
        }
        let before = state
            .standing
            .insert(standing(labels, prefix), refused.kind);
        before != Some(refused.kind)
    };
    if news {
        tracing::warn!(
            collection = labels.collection.as_deref(),
            "refused to list `{prefix}` in {}: {refused}. Nothing listed there is used, and \
             the collection keeps what it serves from it; name a narrower prefix. Logged \
             once until the prefix lists again",
            labels.store
        );
    }
}

/// The listings of one store refused over one ceiling for one collection
/// ([`refused_listings`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedListings {
    /// The collection the store lists for: `None` for a store no engine has
    /// named.
    pub collection: Option<String>,
    /// The source, as the `storage` span names it.
    pub store: String,
    /// The ceiling: `entries` or `bytes`.
    pub limit: &'static str,
    /// The refusals since the process started, or since the collection was
    /// last forgotten.
    pub count: u64,
}

/// The remote listings refused for being over a ceiling: one entry per
/// collection, store and ceiling that has had one.
pub fn refused_listings() -> Vec<RefusedListings> {
    state()
        .counts
        .iter()
        .map(|((collection, store, kind), count)| RefusedListings {
            collection: collection.as_deref().map(str::to_string),
            store: store.to_string(),
            limit: kind.name(),
            count: *count,
        })
        .collect()
}

/// Forget the refusals of `collections`, which a reload removed.
pub fn forget_refused_listings<'a>(collections: impl IntoIterator<Item = &'a str>) {
    let removed: HashSet<&str> = collections.into_iter().collect();
    let live = |id: &Option<Arc<str>>| id.as_deref().is_none_or(|id| !removed.contains(id));
    let mut state = state();
    state.counts.retain(|(collection, ..), _| live(collection));
    state
        .standing
        .retain(|(collection, ..), _| live(collection));
}

/// A transport that stops a listing's reply at its byte ceiling, and passes
/// every other request on untouched.
#[derive(Debug, Clone)]
pub(crate) struct Bounded<S>(pub S);

/// Whether `request` lists, and with one reply for the whole prefix: a
/// WebDAV `PROPFIND`, else a page of S3's `ListObjectsV2` or Azure's
/// `List Blobs`.
fn lists(request: &HttpRequest) -> Option<bool> {
    if request.method().as_str() == "PROPFIND" {
        return Some(true);
    }
    let paged = request.method() == http::Method::GET
        && request.uri().query().is_some_and(|query| {
            query
                .split('&')
                .any(|pair| matches!(pair, "list-type=2" | "comp=list"))
        });
    paged.then_some(false)
}

#[async_trait::async_trait]
impl<S: HttpService> HttpService for Bounded<S> {
    async fn call(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let whole = lists(&request);
        let response = self.0.call(request).await?;
        let Some(whole) = whole else {
            return Ok(response);
        };
        let listing = LISTING.try_with(Clone::clone).unwrap_or_else(|_| Listing {
            limits: Limits::DEFAULT,
            bytes: Arc::default(),
        });
        let max = match whole {
            true => listing.limits.propfind_bytes,
            false => listing.limits.paged_bytes,
        };
        // An error's body is capped as well, but is no part of the listing:
        // object_store may ask again.
        let read = match response.status().is_success() {
            true => listing.bytes,
            false => Arc::default(),
        };
        let declared = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
            .unwrap_or(0);
        let over = read.load(Ordering::Relaxed).saturating_add(declared) > max;
        let (parts, inner) = response.into_parts();
        let body = HttpResponseBody::new(CappedBody {
            inner,
            read,
            max,
            over,
            failed: false,
        });
        Ok(HttpResponse::from_parts(parts, body))
    }
}

/// A listing's reply, failing once the listing has `read` over `max` bytes.
struct CappedBody {
    inner: HttpResponseBody,
    read: Arc<AtomicU64>,
    max: u64,
    /// Its declared length is over already: fail without reading it.
    over: bool,
    failed: bool,
}

impl http_body::Body for CappedBody {
    type Data = Bytes;
    type Error = HttpError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, HttpError>>> {
        if self.failed {
            return Poll::Ready(None);
        }
        if !self.over {
            let frame = std::task::ready!(Pin::new(&mut self.inner).poll_frame(cx));
            let length = match &frame {
                Some(Ok(frame)) => frame.data_ref().map_or(0, |data| data.len() as u64),
                _ => 0,
            };
            let read = self.read.fetch_add(length, Ordering::Relaxed) + length;
            if read <= self.max {
                return Poll::Ready(frame);
            }
        }
        self.failed = true;
        // `Decode`: the host answered, so no retry and no fallback source.
        let refused = Refused {
            kind: Kind::Bytes,
            max: self.max,
        };
        Poll::Ready(Some(Err(HttpError::new(HttpErrorKind::Decode, refused))))
    }

    /// Never a declared length over the ceiling, which a reader would
    /// reserve.
    fn size_hint(&self) -> http_body::SizeHint {
        match self.over {
            true => http_body::SizeHint::default(),
            false => self.inner.size_hint(),
        }
    }
}

#[cfg(test)]
mod tests;
