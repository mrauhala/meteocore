//! A source with a fallback holding the same objects under the same keys
//! (#1560), such as two mirrors of one open-data archive.
//!
//! [`crate::DataStore::with_fallback`] makes one store of two. An operation
//! goes to the primary, and to the fallback when
//!
//! - the primary's host or bucket backs off (`throttle.rs`), unless the
//!   fallback is in trouble too;
//! - the primary is down, three attempts in a row having had no usable
//!   answer (`throttle/outage.rs`), unless the fallback is down too. One
//!   read tries it after each cool-down;
//! - the primary failed the operation for good, through every retry, by
//!   throttling it or without a usable answer: a connection refused, reset
//!   or timed out, no DNS, a 5xx, no SAS token (`error::trouble`).
//!
//! The first two hold at once, and for an operation still waiting for the
//! primary's first answer as soon as the trouble starts, so a request does
//! not spend its deadline on the primary's retries. An operation dropped at
//! its deadline after [`UNANSWERED`] with no answer from the primary to
//! anyone counts as a failed attempt: a host that swallows packets fails
//! none sooner.
//!
//! Any other answer of the primary, a missing object or another 4xx, is the
//! answer. When the fallback fails too, or lacks an object its mirroring has
//! not reached, the operation has the primary's failure, asked for then if a
//! throttling primary was not asked yet; for one that is down the operation
//! is [`BothDown`], unavailable, without waiting for it.
//!
//! Each source keeps its own `storage` span, throttle, limits and gauges:
//! this layer has none. It covers an operation up to its answer: a GET body
//! that fails while it is read fails the read. The two copies of an object
//! have modification times and ETags of their own, so a caller that
//! compares versions ([`crate::DataStore::get_range_if_unmodified`]) must
//! not read through one.
//!
//! Every operation the fallback served is counted by collection, source and
//! reason ([`failovers`]). The switch to the fallback logs a WARN, at most one a
//! minute per store, and the return an INFO.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{BoxStream, StreamExt};
use futures::FutureExt;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};
use tokio::time::Instant;

use crate::throttle::{HostThrottle, Trouble, WARN_INTERVAL};
use crate::DataStore;

/// How long an operation the primary did not answer must have waited, when
/// it is dropped, to count as a failure of the primary: less than a
/// request's deadline, more than a healthy source's first answer.
const UNANSWERED: Duration = Duration::from_secs(2);

/// The collection, the primary and the fallback, as their `storage` spans
/// name them.
type Key = (Option<Arc<str>>, Arc<str>, Arc<str>);

/// The primary is down and the fallback failed an operation as well.
#[derive(Debug, thiserror::Error)]
#[error("{primary} is unreachable, and its fallback {fallback} failed: {error}")]
pub(crate) struct BothDown {
    primary: Arc<str>,
    fallback: Arc<str>,
    /// The fallback's failure, as text: its status is not this error's.
    error: String,
}

/// The operations a fallback served, since the process started or their
/// collection was last forgotten ([`forget_failovers`]).
static FAILOVERS: LazyLock<Mutex<BTreeMap<(Key, Trouble), u64>>> = LazyLock::new(Default::default);

fn counts() -> MutexGuard<'static, BTreeMap<(Key, Trouble), u64>> {
    FAILOVERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The operations of one collection that its fallback source served in
/// place of the primary ([`failovers`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failovers {
    /// As [`crate::DataStore::for_collection`] named it.
    pub collection: Option<String>,
    /// The primary, `host[:port]/bucket`.
    pub store: String,
    /// The fallback, named alike.
    pub fallback: String,
    /// `throttled`, or `unreachable` when the primary gave no usable answer.
    pub reason: &'static str,
    pub count: u64,
}

/// The operations served by a fallback, one entry per collection, pair of
/// sources and reason that has had one.
pub fn failovers() -> Vec<Failovers> {
    counts()
        .iter()
        .map(
            |(((collection, store, fallback), reason), count)| Failovers {
                collection: collection.as_deref().map(str::to_string),
                store: store.to_string(),
                fallback: fallback.to_string(),
                reason: reason.name(),
                count: *count,
            },
        )
        .collect()
}

/// Drop the counts of `collections`, which a reload removed.
pub fn forget_failovers<'a>(collections: impl IntoIterator<Item = &'a str>) {
    let removed: HashSet<&str> = collections.into_iter().collect();
    counts().retain(|((collection, _, _), _), _| {
        collection
            .as_deref()
            .is_none_or(|collection| !removed.contains(collection))
    });
}

/// Which source serves now, for the log: shared by the stores made of one
/// pair, whatever they read for.
#[derive(Debug, Default)]
struct Switch {
    /// The last operation was the fallback's, and a WARN said so.
    warned: bool,
    warned_at: Option<Instant>,
}

/// Whether a source with `primary`'s trouble leaves its operation to a
/// fallback with `fallback`'s: one that throttles to a healthy one, one
/// that is down to any that is not.
fn yields(primary: Trouble, fallback: Option<Trouble>) -> bool {
    match primary {
        Trouble::Throttled => fallback.is_none(),
        Trouble::Unreachable => fallback != Some(Trouble::Unreachable),
    }
}

/// An operation the primary has not answered: dropped with its caller after
/// [`UNANSWERED`], and the host silent to every other one too, it is a
/// failure of the host.
struct Unanswered<'a> {
    host: Option<&'a Arc<HostThrottle>>,
    since: Instant,
    answers: u64,
}

impl<'a> Unanswered<'a> {
    fn new(host: Option<&'a Arc<HostThrottle>>) -> Self {
        Self {
            host,
            since: Instant::now(),
            answers: host.map_or(0, |host| host.usable_answers()),
        }
    }

    /// The operation ended, or moved over.
    fn settled(mut self) {
        self.host = None;
    }
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        if let Some(host) = self.host {
            if self.since.elapsed() >= UNANSWERED && host.usable_answers() == self.answers {
                host.failed();
            }
        }
    }
}

/// The two sources of a [`DataStore`].
#[derive(Clone)]
pub(crate) struct Sources {
    pub primary: DataStore,
    pub fallback: DataStore,
    switch: Arc<Mutex<Switch>>,
}

impl Sources {
    pub fn new(primary: DataStore, fallback: DataStore) -> Self {
        Self {
            primary,
            fallback,
            switch: Arc::default(),
        }
    }

    /// Both sources through `change`, such as naming their collection.
    pub fn map(&self, change: impl Fn(DataStore) -> DataStore) -> Self {
        Self {
            primary: change(self.primary.clone()),
            fallback: change(self.fallback.clone()),
            switch: self.switch.clone(),
        }
    }

    fn switch(&self) -> MutexGuard<'_, Switch> {
        self.switch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `operation` on the source the module docs say.
    async fn run<'a, T>(
        &'a self,
        operation: impl Fn(&'a DataStore) -> BoxFuture<'a, Result<T>> + Send + Sync,
    ) -> Result<T> {
        let host = self.primary.throttle();
        let spare = || self.fallback.throttle().and_then(|host| host.trouble());
        let mut trouble = host.and_then(|host| host.trouble());
        let trial = match trouble {
            Some(Trouble::Unreachable) => host.and_then(|host| host.trial()),
            _ => None,
        };
        let mut refused = None;
        if trial.is_some() || !trouble.is_some_and(|trouble| yields(trouble, spare())) {
            let begins = async {
                match (&trial, host) {
                    (Some(trial), _) => {
                        trial.fails().await;
                        Trouble::Unreachable
                    }
                    (None, Some(host)) if trouble.is_none() => {
                        let begun = host.trouble_begins().await;
                        if !yields(begun, spare()) {
                            std::future::pending::<()>().await;
                        }
                        begun
                    }
                    // Both were in trouble before.
                    _ => std::future::pending().await,
                }
            };
            let unanswered = Unanswered::new(host);
            let begun = tokio::select! {
                biased;
                answer = operation(&self.primary) => {
                    let why = answer.as_ref().err().and_then(crate::error::trouble);
                    match (answer, why) {
                        (Err(e), Some(why)) => {
                            // Attempts are counted where they are sent; a
                            // read without a token sends none.
                            if let Some(host) = host.filter(|_| crate::error::lacks_sas_token(&e)) {
                                host.failed();
                            }
                            refused = Some(e);
                            why
                        }
                        (answer, _) => {
                            unanswered.settled();
                            if let Some(host) = host {
                                host.answered();
                            }
                            self.primary_answered();
                            return answer;
                        }
                    }
                }
                begun = begins => begun,
            };
            unanswered.settled();
            trouble = Some(begun);
        }
        drop(trial);
        let why = trouble.unwrap_or(Trouble::Throttled);
        match operation(&self.fallback).await {
            Ok(answer) => {
                self.failed_over(why, refused.as_ref());
                Ok(answer)
            }
            Err(e) => {
                let error = crate::error::message(&e);
                tracing::debug!("the fallback source failed as well: {error}");
                match (refused, why) {
                    (Some(refused), _) => Err(refused),
                    (None, Trouble::Throttled) => operation(&self.primary).await,
                    (None, Trouble::Unreachable) => {
                        let (_, primary, fallback) = self.key();
                        Err(object_store::Error::Generic {
                            store: "fallback",
                            source: Box::new(BothDown {
                                primary,
                                fallback,
                                error,
                            }),
                        })
                    }
                }
            }
        }
    }

    /// The primary served an operation, or answered it for good.
    fn primary_answered(&self) {
        let returned = std::mem::take(&mut self.switch().warned);
        if returned {
            let (collection, store, fallback) = self.key();
            tracing::info!(
                collection = collection.as_deref(),
                "reading {store} again, not its fallback {fallback}"
            );
        }
    }

    /// The fallback served an operation for the primary's `trouble`, which
    /// may have `refused` it.
    fn failed_over(&self, trouble: Trouble, refused: Option<&object_store::Error>) {
        let key = self.key();
        {
            let now = Instant::now();
            let mut switch = self.switch();
            if !switch.warned && switch.warned_at.is_none_or(|at| now >= at + WARN_INTERVAL) {
                switch.warned = true;
                switch.warned_at = Some(now);
                let (collection, store, fallback) = &key;
                let why = refused
                    .map(|e| format!(": {}", crate::error::message(e)))
                    .unwrap_or_default();
                let state = match trouble {
                    Trouble::Throttled => "throttles",
                    Trouble::Unreachable => "is unreachable",
                };
                tracing::warn!(
                    collection = collection.as_deref(),
                    store = &**store,
                    fallback = &**fallback,
                    reason = trouble.name(),
                    "{store} {state}, reading its fallback {fallback}{why}"
                );
            }
        }
        *counts().entry((key, trouble)).or_default() += 1;
    }

    fn key(&self) -> Key {
        let name = |store: &DataStore| match &store.remote {
            Some(remote) => remote.labels.store.clone(),
            None => "local".into(),
        };
        let collection = self
            .primary
            .remote
            .as_ref()
            .and_then(|remote| remote.labels.collection.clone());
        (collection, name(&self.primary), name(&self.fallback))
    }
}

impl std::fmt::Debug for Sources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (collection, primary, fallback) = self.key();
        f.debug_struct("Sources")
            .field("collection", &collection)
            .field("primary", &primary)
            .field("fallback", &fallback)
            .finish()
    }
}

impl std::fmt::Display for Sources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (_, primary, fallback) = self.key();
        write!(f, "{primary}, else {fallback}")
    }
}

/// Reads go to either source; writes, which no engine makes, to the
/// primary only.
#[async_trait::async_trait]
impl ObjectStore for Sources {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        options: PutOptions,
    ) -> Result<PutResult> {
        let primary = self.primary.inner();
        primary.put_opts(location, payload, options).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        options: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        let primary = self.primary.inner();
        primary.put_multipart_opts(location, options).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        self.run(|store| {
            let (location, options) = (location.clone(), options.clone());
            async move { store.inner().get_opts(&location, options).await }.boxed()
        })
        .await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.primary.inner().delete_stream(locations)
    }

    /// Listed whole before its first entry: a primary that fails part-way
    /// is listed again on the fallback, never continued there.
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        let (sources, prefix) = (self.clone(), prefix.cloned());
        async move {
            let listed: Result<Vec<ObjectMeta>> = sources
                .run(|store| {
                    let prefix = prefix.clone().unwrap_or_default();
                    async move { store.listed(&prefix).await }.boxed()
                })
                .await;
            match listed {
                Ok(objects) => futures::stream::iter(objects.into_iter().map(Ok)).boxed(),
                Err(e) => futures::stream::iter([Err(e)]).boxed(),
            }
        }
        .into_stream()
        .flatten()
        .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        let prefix = prefix.cloned();
        self.run(|store| {
            let prefix = prefix.clone();
            async move { store.listed_dir(&prefix.unwrap_or_default()).await }.boxed()
        })
        .await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.primary.inner().copy_opts(from, to, options).await
    }
}

#[cfg(test)]
mod tests;
