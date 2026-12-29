//! The fill of a missed vector tile (#1611): the feature query and the
//! encode, once for all the requests that miss it together, off the request
//! workers, under the render slots, deadline and memory.

use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use ds_core::feature::{Feature, FeatureQuery};
use ds_core::feature_engine::FeatureEngine;
use ds_executor::flights::{Flights, Joined};
use ds_executor::RenderJob;
use ds_mvt::{
    CachedTile, EncodeError, PropertyAllowlist, TileEncodeOptions, TileSelection, VectorTileCache,
    VectorTileKey,
};
use tokio::sync::Semaphore;

use crate::error::TilesError;
use crate::params::MAX_FEATURES_PER_TILE;

/// The fills in flight, across reloads and both Tiles services.
static FLIGHTS: LazyLock<Flights<FlightKey, Result<CachedTile, TilesError>>> =
    LazyLock::new(Flights::default);

/// A fill is shared only by requests of one engine: a rebuilt collection
/// restarts its `data_version`, so its tile keys may equal the old engine's.
/// Holding the engine keeps its address from being another's meanwhile.
#[derive(Clone)]
struct FlightKey {
    engine: Arc<dyn FeatureEngine>,
    tile: VectorTileKey,
}

impl PartialEq for FlightKey {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.engine), Arc::as_ptr(&other.engine))
            && self.tile == other.tile
    }
}

impl Eq for FlightKey {}

impl Hash for FlightKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tile.hash(state);
    }
}

/// One missed tile and what fills it.
pub(crate) struct VectorFill {
    pub engine: Arc<dyn FeatureEngine>,
    pub cache: Arc<VectorTileCache>,
    pub slots: Arc<Semaphore>,
    pub key: VectorTileKey,
    pub query: FeatureQuery,
    pub bbox: [f64; 4],
    pub properties: PropertyAllowlist,
}

/// A tile's features as the query selected them.
struct Selected {
    features: Vec<Feature>,
    /// Their hash, for a tile selected by a time.
    hash: Option<u64>,
    /// What encoding them holds, estimated.
    memory: u64,
    elapsed: Duration,
}

impl VectorFill {
    /// Fill the tile, or wait for the fill already in flight. The fill is a
    /// task of its own: a client that disconnects drops only its wait.
    pub async fn join(self) -> Result<CachedTile, TilesError> {
        let cache = self.cache.clone();
        let tile = self.key.clone();
        let key = FlightKey {
            engine: self.engine.clone(),
            tile: tile.clone(),
        };
        let joined = FLIGHTS.join(
            key,
            || cache.get_untracked(&tile).map(Ok),
            || {
                cache.record_miss(&tile);
                self.fill()
            },
        );
        let flight = match joined {
            Joined::Resident(tile) => {
                cache.record_hit();
                return tile;
            }
            Joined::Shared(flight) => {
                cache.record_hit();
                flight
            }
            Joined::Started(flight) => flight,
        };
        flight.wait().await.unwrap_or_else(|| {
            Err(TilesError::Internal(
                "vector tile fill stopped before completion".into(),
            ))
        })
    }

    /// Two jobs, each with a render slot and the render deadline: the query,
    /// then the encode with its memory. The memory is known only once the
    /// features are, and waiting for it in the query's slot could deadlock
    /// with a render that has its memory and waits for a slot.
    async fn fill(self) -> Result<CachedTile, TilesError> {
        let selected = self.select().await?;
        if let Some(hash) = selected.hash {
            // Another time selected the same features.
            if let Some(tile) = self.cache.get_holding(&self.key, hash) {
                return Ok(tile);
            }
        }
        let (job, memory) = RenderJob::acquire_memory(self.slots, selected.memory).await?;
        let mut options = TileEncodeOptions::new(self.key.collection.clone(), self.key.tms);
        options.properties = self.properties;
        let bbox = self.bbox;
        let features = selected.features;
        let (tile, elapsed) = job
            .run(move || {
                let _memory = memory;
                let start = Instant::now();
                let bytes = ds_mvt::encode_tile(&features, bbox, &options)?;
                let tile = CachedTile::new(bytes::Bytes::from(bytes));
                Ok::<_, EncodeError>((tile, start.elapsed()))
            })
            .await?
            .map_err(|e| match e {
                // The encode stopped at the render deadline: the 503 a render
                // that runs out of time answers.
                EncodeError::DeadlineExceeded => TilesError::ServiceUnavailable,
                e => {
                    tracing::warn!(
                        "MVT encode error for collection '{}': {e}",
                        self.key.collection
                    );
                    TilesError::Internal(format!("Encode failed: {e}"))
                }
            })?;
        match selected.hash {
            Some(hash) => self.cache.insert_holding(self.key, hash, tile.clone()),
            None => self.cache.insert(self.key, tile.clone()),
        }
        // The miss's cost, without its waits for admission (#1314): a failed
        // or refused tile counts nothing.
        self.cache.record_fill(selected.elapsed + elapsed);
        Ok(tile)
    }

    /// Query the tile's features on a blocking worker, or on the query
    /// runtime for an engine that reads a source per call.
    async fn select(&self) -> Result<Selected, TilesError> {
        let job = RenderJob::acquire(self.slots.clone()).await?;
        let engine = self.engine.clone();
        let query = self.query.clone();
        let collection = self.key.collection.clone();
        let timed = self.key.selection != TileSelection::Default;
        let select = move || {
            let start = Instant::now();
            let features = engine
                .get_features(&query)
                .map_err(|e| TilesError::from_engine(e, "vector tile", &collection))?
                .features;
            if features.len() > MAX_FEATURES_PER_TILE {
                // 422 (Unprocessable Content), not 400: the request itself is
                // well-formed — valid TMS, valid coords, registered collection
                // — and only the data exceeds the per-tile budget.
                return Err(TilesError::Unprocessable(format!(
                    "tile-too-dense: {} features exceed maximum of {MAX_FEATURES_PER_TILE} — \
                     raise minzoom or narrow bbox",
                    features.len(),
                )));
            }
            Ok(Selected {
                hash: timed.then(|| ds_mvt::selection_hash(&features)),
                memory: ds_mvt::encode_memory(&features),
                features,
                elapsed: start.elapsed(),
            })
        };
        if self.engine.reads_on_request() {
            job.run_query(select).await?
        } else {
            job.run(select).await?
        }
    }
}
