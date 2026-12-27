//! A source with a fallback holding the same objects under the same keys
//! (#1560), such as two mirrors of one open-data archive.
//!
//! [`crate::DataStore::with_fallback`] makes one store of two. An operation
//! goes to the primary, and to the fallback when
//!
//! - the primary's host or bucket backs off (`throttle.rs`), unless the
//!   fallback's does too: at once, and for an operation still waiting for
//!   the primary's first answer, as soon as the back-off starts, so a
//!   request does not spend its deadline on the primary's retries;
//! - the primary failed it as [`crate::StorageError::Unavailable`]: it kept
//!   answering 429, 502, 503 or 504, or its SAS token could not be had.
//!
//! Any other answer of the primary, a missing object included, is the
//! answer. A fallback that fails too, or lacks an object its mirroring has
//! not reached, changes nothing: the operation has the primary's answer,
//! asked for then if it was not yet.
//!
//! Each source keeps its own `storage` span, throttle, limits and gauges:
//! this layer has none. It covers an operation up to its answer: a GET body
//! that fails while it is read fails the read. The two copies of an object
//! have modification times and ETags of their own, so a caller that
//! compares versions ([`crate::DataStore::get_range_if_unmodified`]) must
//! not read through one.
//!
//! Every operation the fallback served is counted by collection and source
//! ([`failovers`]). The switch to the fallback logs a WARN, at most one a
//! minute per store, and the return an INFO.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use futures::future::BoxFuture;
use futures::stream::{BoxStream, StreamExt, TryStreamExt};
use futures::FutureExt;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};
use tokio::time::Instant;

use crate::throttle::WARN_INTERVAL;
use crate::DataStore;

/// The collection, the primary and the fallback, as their `storage` spans
/// name them.
type Key = (Option<Arc<str>>, Arc<str>, Arc<str>);

/// The operations a fallback served, since the process started or their
/// collection was last forgotten ([`forget_failovers`]).
static FAILOVERS: LazyLock<Mutex<BTreeMap<Key, u64>>> = LazyLock::new(Default::default);

fn counts() -> MutexGuard<'static, BTreeMap<Key, u64>> {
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
    pub count: u64,
}

/// The operations served by a fallback, one entry per collection and pair
/// of sources that has had one.
pub fn failovers() -> Vec<Failovers> {
    counts()
        .iter()
        .map(|((collection, store, fallback), count)| Failovers {
            collection: collection.as_deref().map(str::to_string),
            store: store.to_string(),
            fallback: fallback.to_string(),
            count: *count,
        })
        .collect()
}

/// Drop the counts of `collections`, which a reload removed.
pub fn forget_failovers<'a>(collections: impl IntoIterator<Item = &'a str>) {
    let removed: HashSet<&str> = collections.into_iter().collect();
    counts().retain(|(collection, _, _), _| {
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

fn backing_off(store: &DataStore) -> bool {
    store.back_off().is_some_and(|host| host.backing_off)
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
        operation: impl Fn(&'a Arc<dyn ObjectStore>) -> BoxFuture<'a, Result<T>> + Send + Sync,
    ) -> Result<T> {
        let mut refused = None;
        if !backing_off(&self.primary) || backing_off(&self.fallback) {
            let started = async {
                match self.primary.throttle() {
                    // Not one that began before: both back off then.
                    Some(throttle) if !throttle.backing_off() => throttle.back_off_begins().await,
                    _ => std::future::pending().await,
                }
                if backing_off(&self.fallback) {
                    std::future::pending().await
                }
            };
            tokio::select! {
                biased;
                answer = operation(self.primary.inner()) => match answer {
                    Err(e) if crate::error::unavailable(&e) => refused = Some(e),
                    answer => {
                        self.primary_answered();
                        return answer;
                    }
                },
                () = started => {}
            }
        }
        match operation(self.fallback.inner()).await {
            Ok(answer) => {
                self.failed_over(refused.as_ref());
                Ok(answer)
            }
            Err(e) => {
                tracing::debug!("the fallback source failed as well: {e}");
                match refused {
                    Some(refused) => Err(refused),
                    None => operation(self.primary.inner()).await,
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

    /// The fallback served an operation, the primary having `refused` it or
    /// backing off.
    fn failed_over(&self, refused: Option<&object_store::Error>) {
        let key = self.key();
        {
            let now = Instant::now();
            let mut switch = self.switch();
            if !switch.warned && switch.warned_at.is_none_or(|at| now >= at + WARN_INTERVAL) {
                switch.warned = true;
                switch.warned_at = Some(now);
                let (collection, store, fallback) = &key;
                let why = refused.map_or("it backs off".to_string(), ToString::to_string);
                tracing::warn!(
                    collection = collection.as_deref(),
                    store = &**store,
                    fallback = &**fallback,
                    "{store} is unavailable, reading its fallback {fallback}: {why}"
                );
            }
        }
        *counts().entry(key).or_default() += 1;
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
            async move { store.get_opts(&location, options).await }.boxed()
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
                .run(|store| store.list(prefix.as_ref()).try_collect().boxed())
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
            async move { store.list_with_delimiter(prefix.as_ref()).await }.boxed()
        })
        .await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.primary.inner().copy_opts(from, to, options).await
    }
}

#[cfg(test)]
mod tests;
