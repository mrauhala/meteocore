//! Icechunk source for the Zarr engine (feature `icechunk`, issue #335).
//!
//! Opens an Icechunk repository (transactional/versioned Zarr) read-only at a
//! chosen version and exposes it through `zarrs_icechunk::AsyncIcechunkStore`.
//! Each storage operation, including consuming range streams, observes the
//! request's absolute deadline on a persistent I/O runtime.
//!
//! Icechunk owns its own object storage (S3/local), so this path does **not**
//! go through `ds-storage` (a deliberate deviation — Icechunk is the storage
//! engine).

use std::collections::HashMap;
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt};
use icechunk::config::{
    CachingConfig, ManifestConfig, ManifestPreloadConfig, RepoUpdateRetryConfig,
};
use icechunk::repository::VersionInfo;
use icechunk::storage::{ConcurrencySettings, RetriesSettings, Settings};
use icechunk::{Repository, RepositoryConfig, Storage};
use zarrs::storage::{
    byte_range::{ByteRange, ByteRangeIterator},
    AsyncListableStorageTraits, AsyncReadableStorageTraits, ListableStorageTraits, MaybeBytes,
    MaybeBytesIterator, ReadableStorageTraits, StorageError, StoreKey, StoreKeys,
    StoreKeysPrefixes, StorePrefix,
};
use zarrs_icechunk::AsyncIcechunkStore;

use ds_core::config::{IcechunkConfig, ZarrConfig};
use ds_core::error::DataServerError;
use ds_core::redact;

use crate::{
    decoded::ColdRange,
    read_budget::Budget,
    runtime,
    store::{io_err, EngineStore},
};

mod metered;
pub(crate) use metered::Meter;
use metered::{MeteredStorage, Prefetched};

/// Repository clients and immutable object caches survive snapshot refreshes.
pub(crate) struct Source {
    repo: Repository,
    version: VersionInfo,
    /// The repository's request counters and payload cache (#1353).
    meter: Arc<Meter>,
}

impl Source {
    /// Open repository clients once, with the configured payload cache budget.
    pub(crate) fn open(collection_id: &str, config: &ZarrConfig) -> Result<Self, DataServerError> {
        Self::open_with(collection_id, config, |storage| storage)
    }

    /// [`Self::open`] over `wrap(backend)`: tests add latency below the
    /// meter, so every request it counts pays it.
    pub(crate) fn open_with(
        collection_id: &str,
        config: &ZarrConfig,
        wrap: impl FnOnce(Arc<dyn Storage + Send + Sync>) -> Arc<dyn Storage + Send + Sync> + Send,
    ) -> Result<Self, DataServerError> {
        let ic = config
            .icechunk
            .as_ref()
            .expect("Icechunk source opened without [zarr.icechunk]");

        let cfg_err =
            |msg: String| DataServerError::Config(format!("Collection '{collection_id}': {msg}"));

        let version = version_info(collection_id, ic)?;
        let meter = Arc::new(Meter::new(
            config.effective_cache_mb().saturating_mul(ds_cache::MIB),
        ));
        let repo = runtime::run(async {
            let backend = wrap(build_storage(collection_id, config).await?);
            let storage = Arc::new(MeteredStorage::new(backend, meter.clone()));
            let options = limits(&storage.default_settings().await.map_err(|e| {
                cfg_err(format!(
                    "failed to read Icechunk storage settings: {}",
                    redact::text(&e.to_string())
                ))
            })?);
            // An empty credential map authorizes no virtual chunk container,
            // so chunks a repo references in other buckets stay unreadable.
            // It is also the builder's default; spelled out so a changed
            // upstream default cannot widen access.
            Repository::open(storage)
                .config(options)
                .authorize_virtual_chunk_access(HashMap::new())
                .execute()
                .await
                .map_err(|e| {
                    cfg_err(format!(
                        "failed to open Icechunk repository: {}",
                        redact::text(&e.to_string())
                    ))
                })
        })?;
        meter.bound_held_metadata(repo.asset_manager());
        Ok(Self {
            repo,
            version,
            meter,
        })
    }

    pub(crate) fn meter(&self) -> &Meter {
        &self.meter
    }

    pub(crate) fn snapshot(
        &self,
        published: Option<&str>,
    ) -> Result<Option<Arc<EngineStore>>, DataServerError> {
        runtime::run(async {
            let snapshot = self
                .repo
                .resolve_version(&self.version)
                .await
                .map_err(|e| {
                    DataServerError::Storage(format!(
                        "resolve Icechunk version: {}",
                        redact::text(&e.to_string())
                    ))
                })?;
            let revision = snapshot.to_string();
            if published == Some(revision.as_str()) {
                return Ok(None);
            }
            // Pin the resolved ID so a concurrent commit cannot change the session
            // between checking its revision and opening it.
            let session = self
                .repo
                .readonly_session(&VersionInfo::SnapshotId(snapshot))
                .await
                .map_err(|e| {
                    DataServerError::Storage(format!(
                        "open Icechunk snapshot: {}",
                        redact::text(&e.to_string())
                    ))
                })?;
            Ok(Some(Arc::new(EngineStore::icechunk(
                Store(AsyncIcechunkStore::new(session), self.meter.clone()),
                revision,
            ))))
        })
    }
}

/// What the engine sets of a repository's configuration, whatever the
/// repository persists: every concurrency, retry and cache-count field, so a
/// store cannot choose how many requests, decodes or cached objects this
/// server runs for it (#1615). They are the values Icechunk itself uses for a
/// repository that persists none; `backend` holds its storage defaults for
/// this kind of store.
///
/// `Repository::open` merges this field by field over the persisted config:
/// what is `None` here (compression, inline threshold, manifest splitting,
/// virtual chunk containers, storage timeouts and classes) keeps the
/// repository's own value. A timeout it states can only shorten a read, which
/// the engine's own deadline bounds.
fn limits(backend: &Settings) -> RepositoryConfig {
    let defaults = RepositoryConfig::default();
    let (concurrency, retries) = (backend.concurrency(), backend.retries());
    RepositoryConfig {
        get_partial_values_concurrency: Some(defaults.get_partial_values_concurrency()),
        max_concurrent_requests: Some(defaults.max_concurrent_requests()),
        max_concurrent_decodes: Some(defaults.max_concurrent_decodes()),
        caching: Some(CachingConfig {
            // Counts of nodes and chunk references, however many bytes each
            // takes: what they hold is bounded in bytes by the meter
            // (`metered::MAX_HELD_METADATA_BYTES`).
            num_snapshot_nodes: Some(500_000),
            num_chunk_refs: Some(15_000_000),
            // The engine reads neither.
            num_transaction_changes: Some(0),
            num_bytes_attributes: Some(0),
            // The payload cache is the meter's (`cache_mb`), so Icechunk's
            // own keeps nothing: it has no counters to report.
            num_bytes_chunks: Some(0),
        }),
        storage: Some(Settings {
            concurrency: Some(ConcurrencySettings {
                max_concurrent_requests_for_object: Some(
                    concurrency.max_concurrent_requests_for_object(),
                ),
                ideal_concurrent_request_size: Some(concurrency.ideal_concurrent_request_size()),
            }),
            retries: Some(RetriesSettings {
                max_tries: Some(retries.max_tries()),
                initial_backoff_ms: Some(retries.initial_backoff_ms()),
                max_backoff_ms: Some(retries.max_backoff_ms()),
            }),
            ..Default::default()
        }),
        // Opening a session loads manifests in the background: how many is
        // the engine's too. `preload_if: None` is Icechunk's own choice,
        // small coordinate variables.
        manifest: Some(ManifestConfig {
            preload: Some(ManifestPreloadConfig {
                max_total_refs: Some(defaults.manifest().preload().max_total_refs()),
                max_arrays_to_scan: Some(defaults.manifest().preload().max_arrays_to_scan()),
                preload_if: None,
            }),
            max_concurrent_manifest_fetches_during_commit: Some(1),
            ..Default::default()
        }),
        // The engine never writes; set so that no retry field is the store's.
        repo_update_retries: Some(RepoUpdateRetryConfig {
            default: Some(defaults.repo_update_retries().retries()),
        }),
        ..Default::default()
    }
}

/// Unlike AsyncToSyncBlockOn (whose output type is unconstrained), this bridge
/// can return a timeout error without panicking or leaving a running I/O task.
/// It keeps its repository's meter, whose payload cache a prefetch fills.
pub(crate) struct Store(AsyncIcechunkStore, Arc<Meter>);

/// Most ranges one query fetches ahead at once (#1353).
const PREFETCH_CONCURRENCY: usize = 8;

#[cfg(test)]
thread_local! {
    /// Makes the fetches ahead of a query on this thread panic, for tests
    /// of what a panic leaves behind.
    pub(crate) static PANIC_IN_FETCH: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

impl Store {
    /// Fetch `ranges` of chunk objects together, at most
    /// [`PREFETCH_CONCURRENCY`] at once on the I/O runtime within the
    /// request's deadline (#1353). Each waits, staged under the payload
    /// cache's key for it, until the query's decode of it asks for that key
    /// ([`metered::PREFETCH`]); the decode then fills the payload cache as
    /// a serial read would.
    ///
    /// Nothing here fails the query, makes it wait for memory, or takes
    /// memory a request may need. Each range first reserves its room in
    /// staging, beside what other queries hold there ([`Meter::plan_ahead`]);
    /// then, as its fetch starts, two copies of its bytes, the body read and
    /// Icechunk's, from the read budget, only while half the budget stays
    /// free ([`Budget::try_reserve_spare`]). The body's copy stays reserved
    /// while it is staged, until a decode, which has reserved its own copies
    /// by then, takes it or it is dropped (#777). A range refused either, or whose
    /// fetch fails, is left to its decode's serial read, as every range was
    /// before. Every planned range is counted once, and gives back the room
    /// it did not stage into, when its [`metered::Ahead`] drops: after the
    /// fetches, or while a panic unwinds out of them.
    pub(crate) fn prefetch(&self, budget: &Arc<Budget>, ranges: Vec<ColdRange>) {
        let meter = &self.1;
        if meter.prefetch_room() == 0 {
            return;
        }
        let planned: Vec<(ColdRange, Arc<metered::Ahead>)> = ranges
            .into_iter()
            .filter_map(|range| {
                let ahead = meter.plan_ahead(range.length)?;
                Some((range, Arc::new(ahead)))
            })
            .collect();
        let fetches = futures::stream::iter(planned.clone())
            .map(|(range, ahead)| {
                // Reserved when its fetch starts, never waited for.
                let body = budget.try_reserve_spare(range.length);
                let copy = budget.try_reserve_spare(range.length);
                let scope = ahead.clone();
                let fetch = async move {
                    let (Some(body), Some(_copy)) = (body, copy) else {
                        ahead.end(Prefetched::Serial);
                        return;
                    };
                    ahead.hold(body);
                    ahead.end(match self.fetch(&range).await {
                        Ok(()) => Prefetched::Skipped,
                        Err(_) => Prefetched::Failed,
                    });
                };
                metered::PREFETCH.scope(scope, fetch)
            })
            .buffer_unordered(PREFETCH_CONCURRENCY)
            .collect::<()>();
        // A deadline that expires here fails the decodes that follow; the
        // fetches it cut off are counted `Expired` as `planned` drops.
        let _ = runtime::run(async {
            fetches.await;
            Ok(())
        });
    }

    /// Read one range through Icechunk, which stages it, and drop the
    /// bytes.
    async fn fetch(&self, range: &ColdRange) -> Result<(), DataServerError> {
        #[cfg(test)]
        if PANIC_IN_FETCH.get() {
            panic!("a fetch ahead panicked");
        }
        let ranges = std::iter::once(ByteRange::FromStart(range.offset, Some(range.length)));
        let stream =
            AsyncReadableStorageTraits::get_partial_many(&self.0, &range.key, Box::new(ranges))
                .await
                .map_err(storage_error)?;
        if let Some(stream) = stream {
            stream
                .try_for_each(|_| std::future::ready(Ok(())))
                .await
                .map_err(storage_error)?;
        }
        Ok(())
    }
}

fn storage_call<F, T>(future: F) -> Result<T, StorageError>
where
    F: std::future::Future<Output = Result<T, StorageError>> + Send,
    T: Send,
{
    runtime::run(async { future.await.map_err(storage_error) }).map_err(io_err)
}

impl ReadableStorageTraits for Store {
    fn get(&self, key: &StoreKey) -> Result<MaybeBytes, StorageError> {
        let encoded = crate::encoded::current();
        let cap = crate::encoded::object_cap();
        if encoded.is_none() && cap.is_none() {
            return storage_call(self.0.get(key));
        }
        runtime::run(async {
            // Icechunk gets this length from the pinned chunk reference, not
            // an extra payload HEAD. Missing chunk references have size zero.
            let size = self
                .0
                .size_key(key)
                .await
                .map_err(storage_error)?
                .unwrap_or(0);
            crate::encoded::within_cap(cap, key.as_str(), size)?;
            if let Some(encoded) = &encoded {
                encoded.object(key.as_str(), size)?;
            }
            let bytes = self.0.get(key).await.map_err(storage_error)?;
            if bytes
                .as_ref()
                .is_some_and(|bytes| bytes.len() as u64 > size)
            {
                return Err(DataServerError::ResourceExhausted);
            }
            Ok(bytes)
        })
        .map_err(io_err)
    }

    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        ranges: ByteRangeIterator<'a>,
    ) -> Result<MaybeBytesIterator<'a>, StorageError> {
        let encoded = crate::encoded::current();
        let cap = crate::encoded::object_cap();
        let ranges: Vec<_> = ranges.collect();
        // Creation and consumption of the stream share one absolute deadline.
        let bytes = runtime::run(async {
            // The chunk's length in the manifest: checked against a cap and
            // admitted before Icechunk reads any of it.
            let size = if encoded.is_some() || cap.is_some() {
                let size = self
                    .0
                    .size_key(key)
                    .await
                    .map_err(storage_error)?
                    .unwrap_or(0);
                crate::encoded::within_cap(cap, key.as_str(), size)?;
                size
            } else {
                0
            };
            let admitted = if let Some(encoded) = encoded {
                // getsize reports zero for an absent chunk. The upstream
                // multi-range stream otherwise turns absence into a per-item
                // error; preserve the fill-chunk semantics of get().
                if size == 0 && self.0.get(key).await.map_err(storage_error)?.is_none() {
                    return Ok(None);
                }
                // Reserve the entire operation before Icechunk launches any
                // range futures or collects their results.
                let length = ranges.iter().try_fold(0u64, |total, range| {
                    total
                        .checked_add(range_length(*range, size)?)
                        .ok_or(DataServerError::ResourceExhausted)
                })?;
                encoded.ranges(length)?;
                Some(length)
            } else {
                None
            };
            match self
                .0
                .get_partial_many(key, Box::new(ranges.into_iter()))
                .await
                .map_err(storage_error)?
            {
                Some(stream) => {
                    let bytes: Vec<bytes::Bytes> =
                        stream.try_collect().await.map_err(storage_error)?;
                    let actual = bytes
                        .iter()
                        .try_fold(0u64, |n, bytes| n.checked_add(bytes.len() as u64))
                        .ok_or(DataServerError::ResourceExhausted)?;
                    if admitted.is_some_and(|length| actual > length) {
                        return Err(DataServerError::ResourceExhausted);
                    }
                    Ok(Some(bytes))
                }
                None => Ok(None),
            }
        })
        .map_err(io_err)?;
        Ok(bytes.map(|bytes| Box::new(bytes.into_iter().map(Ok)) as _))
    }

    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        storage_call(self.0.size_key(key))
    }

    fn supports_get_partial(&self) -> bool {
        true
    }
}

/// Without the credentials or query of a URL the error names (#1609).
fn storage_error(error: StorageError) -> DataServerError {
    DataServerError::Storage(redact::text(&error.to_string()))
}

fn range_length(
    range: zarrs::storage::byte_range::ByteRange,
    size: u64,
) -> Result<u64, DataServerError> {
    use zarrs::storage::byte_range::ByteRange;
    match range {
        ByteRange::Suffix(length) => Ok(length.min(size)),
        ByteRange::FromStart(start, length) => {
            let end = match length {
                Some(length) => start
                    .checked_add(length)
                    .ok_or(DataServerError::ResourceExhausted)?
                    .min(size),
                None => size,
            };
            // A missing chunk reference has size zero. Let the backend retain
            // its missing-key/range semantics without rejecting fill chunks.
            Ok(end.saturating_sub(start))
        }
    }
}

impl ListableStorageTraits for Store {
    fn list(&self) -> Result<StoreKeys, StorageError> {
        storage_call(self.0.list())
    }
    fn list_prefix(&self, prefix: &StorePrefix) -> Result<StoreKeys, StorageError> {
        storage_call(self.0.list_prefix(prefix))
    }
    fn list_dir(&self, prefix: &StorePrefix) -> Result<StoreKeysPrefixes, StorageError> {
        storage_call(self.0.list_dir(prefix))
    }
    fn size_prefix(&self, prefix: &StorePrefix) -> Result<u64, StorageError> {
        storage_call(self.0.size_prefix(prefix))
    }
}

/// Build the Icechunk object-storage backend (S3 or local) for the repo.
async fn build_storage(
    collection_id: &str,
    config: &ZarrConfig,
) -> Result<Arc<dyn icechunk::storage::Storage + Send + Sync>, DataServerError> {
    let cfg_err =
        |msg: String| DataServerError::Config(format!("Collection '{collection_id}': {msg}"));
    let ic = config.icechunk.as_ref().expect("icechunk config present");

    if let (Some(endpoint), Some(bucket)) = (config.endpoint.as_deref(), config.bucket.as_deref()) {
        // S3-compatible repo. `path` is the repo root within the bucket
        // (required for the remote source — config-validated). Access is
        // **anonymous** (public datasets only); authenticated/private repos are
        // a v1 non-goal (#335).
        let prefix = config.path.clone();
        let mut opts = icechunk::storage::S3Options::default()
            .with_endpoint_url(endpoint)
            // Path-style by default (S3-compatible + AWS regional endpoints);
            // override per config for virtual-host-style.
            .with_force_path_style(ic.force_path_style.unwrap_or(true))
            .with_allow_http(endpoint.starts_with("http://"))
            // The object_store S3 backend keys anonymous access off
            // `S3Options.anonymous` (→ `skip_signature`), NOT the `credentials`
            // arg below. Without this it falls through to the AWS credential
            // chain (env → profile → EC2 IMDS) and hangs/fails off-EC2. Public
            // datasets only (authenticated repos are a v1 non-goal, #335).
            // TODO(#335): make this conditional if private-repo support is added —
            // an unconditional `with_anonymous(true)` would silently suppress any
            // configured credentials and connect unsigned.
            .with_anonymous(true);
        if let Some(region) = ic.region.as_deref() {
            opts = opts.with_region(region);
        }
        // Use icechunk's `object_store`-based S3 backend (the same `object_store`
        // crate `ds-storage` uses) rather than `new_s3_storage` (the `aws-sdk-s3`
        // backend) — avoids pulling the whole AWS SDK. No-signing is set on
        // `opts` via `with_anonymous(true)` above (this backend keys off
        // `S3Options.anonymous`); the `credentials` arg is ignored by this
        // backend, so pass `None`. Public datasets only; authenticated/private
        // repos are a v1 non-goal (#335).
        icechunk::storage::new_s3_object_store_storage(
            opts,
            bucket.to_string(),
            prefix,
            // Ignored by the object_store backend (anonymity is set above); `None`
            // rather than a vestigial `Some(Anonymous)` to avoid implying it has
            // an effect. See #335 if private-repo credentials are added.
            None,
            // No extra read/write headers.
            Vec::new(),
            Vec::new(),
        )
        .await
        .map_err(|e| {
            cfg_err(format!(
                "failed to build Icechunk S3 storage: {}",
                redact::text(&e.to_string())
            ))
        })
    } else if let Some(data_path) = config.data_path.as_deref() {
        // The local backend is a real directory only. A URL in `data_path`
        // (which plain Zarr accepts) is not supported for Icechunk — use
        // `endpoint`+`bucket` for S3.
        if data_path.contains("://") {
            return Err(cfg_err(format!(
                "icechunk 'data_path' must be a local directory, not a URL ('{}'); \
                 use 'endpoint'+'bucket' for an S3 repo",
                redact::url(data_path)
            )));
        }
        let root = match &config.path {
            Some(p) => format!(
                "{}/{}",
                data_path.trim_end_matches('/'),
                p.trim_matches('/')
            ),
            None => data_path.to_string(),
        };
        icechunk::storage::new_local_filesystem_storage(std::path::Path::new(&root))
            .await
            .map_err(|e| {
                cfg_err(format!(
                    "failed to build Icechunk local storage '{root}': {e}"
                ))
            })
    } else {
        Err(cfg_err(
            "icechunk requires 'data_path' (local) or 'endpoint'+'bucket' (S3)".into(),
        ))
    }
}

/// Resolve the configured version selector to an Icechunk [`VersionInfo`]
/// (default: HEAD of branch `main`).
fn version_info(collection_id: &str, ic: &IcechunkConfig) -> Result<VersionInfo, DataServerError> {
    if let Some(snapshot) = &ic.snapshot {
        let id = icechunk::format::SnapshotId::try_from(snapshot.as_str()).map_err(|e| {
            DataServerError::Config(format!(
                "Collection '{collection_id}': invalid icechunk snapshot id '{snapshot}': {e}"
            ))
        })?;
        Ok(VersionInfo::SnapshotId(id))
    } else if let Some(tag) = &ic.tag {
        Ok(VersionInfo::TagRef(tag.clone()))
    } else {
        Ok(VersionInfo::BranchTipRef(
            ic.branch.clone().unwrap_or_else(|| "main".to_string()),
        ))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod preload_tests;

#[cfg(test)]
mod prefetch_tests;
