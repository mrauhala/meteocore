//! A source opens read sessions; versioned catalogs retain a pinned snapshot.
use std::sync::{Arc, Mutex};

use ds_core::{config::ZarrConfig, error::DataServerError};

use crate::store::{DsStore, EngineStore, Generation};

pub(crate) struct PlainSource {
    store: DsStore,
    published: Mutex<Option<Arc<Generation>>>,
}

pub(crate) enum Source {
    Plain(PlainSource),
    #[cfg(feature = "icechunk")]
    Icechunk(Box<crate::icechunk::Source>),
}

impl Source {
    pub(crate) fn open(id: &str, config: &ZarrConfig) -> Result<Self, DataServerError> {
        if config.icechunk.is_some() {
            #[cfg(feature = "icechunk")]
            return crate::icechunk::Source::open(id, config)
                .map(|source| Self::Icechunk(Box::new(source)));
            #[cfg(not(feature = "icechunk"))]
            return Err(DataServerError::Config(format!(
                "Collection '{id}': [zarr.icechunk] is configured but this server was \
                 built without the 'icechunk' feature"
            )));
        }
        crate::build_store(id, config).map(|store| {
            Self::Plain(PlainSource {
                store,
                published: Mutex::new(None),
            })
        })
    }

    /// The plan's id of the cache that holds the store's chunks as stored:
    /// a plain store's object cache, an Icechunk repository's payload
    /// cache.
    pub(crate) fn chunk_cache_id(&self) -> &'static str {
        match self {
            Self::Plain(_) => "zarr_object_cache",
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => "zarr_icechunk_payload_cache",
        }
    }

    /// The weight of the objects a plain store's cache holds whose path
    /// `select` picks; 0 for Icechunk.
    #[cfg(test)]
    pub(crate) fn cached_weight(&self, select: impl Fn(&str) -> bool) -> u64 {
        match self {
            Self::Plain(source) => source.store.cached_weight(select),
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => 0,
        }
    }

    /// The plain store's object cache (`[zarr] cache_mb`); `None` for
    /// Icechunk, whose payload cache is the library's own.
    pub(crate) fn object_cache_metrics(&self) -> Option<ds_cache::CacheMetrics> {
        match self {
            Self::Plain(source) => Some(source.store.cache_metrics()),
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => None,
        }
    }

    /// Resize a plain store's object cache (`[zarr] cache_mb`) in place;
    /// the capacity applied, `None` for an Icechunk repository.
    pub(crate) fn resize_object_cache(&self, bytes: u64) -> Option<u64> {
        match self {
            Self::Plain(source) => Some(source.store.resize_cache(bytes)),
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => None,
        }
    }

    /// The least size [`Self::resize_object_cache`] reaches now, and a
    /// clear of the object cache; `None` and nothing for Icechunk.
    pub(crate) fn least_object_cache(&self) -> Option<u64> {
        match self {
            Self::Plain(source) => Some(source.store.least_cache()),
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => None,
        }
    }

    pub(crate) fn clear_object_cache(&self) {
        match self {
            Self::Plain(source) => source.store.clear_cache(),
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => {}
        }
    }

    /// The least size [`Self::resize_payload_cache`] reaches now, and a
    /// clear of the payload cache; `None` and nothing for a plain store.
    pub(crate) fn least_payload_cache(&self) -> Option<u64> {
        match self {
            Self::Plain(_) => None,
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => Some(source.meter().least_payload()),
        }
    }

    pub(crate) fn clear_payload_cache(&self) {
        match self {
            Self::Plain(_) => {}
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => source.meter().clear_payload(),
        }
    }

    /// Resize an Icechunk repository's payload cache in place; the capacity
    /// applied, `None` for a plain store.
    pub(crate) fn resize_payload_cache(&self, bytes: u64) -> Option<u64> {
        match self {
            Self::Plain(_) => {
                let _ = bytes;
                None
            }
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => Some(source.meter().resize_payload(bytes)),
        }
    }

    /// An Icechunk repository's payload cache (`[zarr] cache_mb`, #1353);
    /// `None` for a plain store.
    pub(crate) fn payload_cache_metrics(&self) -> Option<ds_cache::CacheMetrics> {
        match self {
            Self::Plain(_) => None,
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => Some(source.meter().payload_metrics()),
        }
    }

    /// An Icechunk repository's storage requests and the bytes their
    /// bodies yielded, cumulative; `None` for a plain store.
    pub(crate) fn storage_counts(&self) -> Option<(u64, u64)> {
        match self {
            Self::Plain(_) => None,
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => Some(source.meter().counts()),
        }
    }

    /// An Icechunk repository's inner-chunk ranges planned to be fetched
    /// ahead, by outcome: used, unused, skipped, serial, failed, expired
    /// (#1353); `None` for a plain store.
    pub(crate) fn prefetched(&self) -> Option<[u64; 6]> {
        match self {
            Self::Plain(_) => None,
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => Some(source.meter().prefetched()),
        }
    }

    /// An Icechunk repository's bytes fetched ahead and not yet taken by a
    /// decode (#1353); `None` for a plain store.
    pub(crate) fn staged_bytes(&self) -> Option<u64> {
        match self {
            Self::Plain(_) => None,
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => Some(source.meter().staged_bytes()),
        }
    }

    /// `None` means the source is still at the published revision. A changed
    /// session is returned separately, so a failed catalog build never mutates
    /// the session used by requests or marks the new revision as published.
    pub(crate) fn snapshot(
        &self,
        published: Option<&str>,
    ) -> Result<Option<Arc<EngineStore>>, DataServerError> {
        match self {
            Self::Plain(source) => {
                let _ = published;
                Ok(Some(Arc::new(EngineStore::plain(source.store.fresh()))))
            }
            #[cfg(feature = "icechunk")]
            Self::Icechunk(source) => source.snapshot(published),
        }
    }

    /// Register the initial plain catalog, or retire its predecessor after a
    /// successful rebuild has been swapped into the engine. Existing cached
    /// bytes and sampled windows remain valid; uncached old reads fail rather
    /// than fetching a newer object's bytes.
    pub(crate) fn publish(&self, store: &EngineStore) {
        match self {
            Self::Plain(source) => {
                if let Some(generation) = &store.generation {
                    let previous = source
                        .published
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .replace(generation.clone());
                    if let Some(previous) = previous {
                        if !Arc::ptr_eq(&previous, generation) {
                            previous.retire();
                        }
                    }
                }
            }
            #[cfg(feature = "icechunk")]
            Self::Icechunk(_) => {}
        }
    }
}
