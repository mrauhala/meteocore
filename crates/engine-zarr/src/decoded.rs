//! Snapshot-keyed native decoded chunks. Shards are containers, not cache units.
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use ds_cache::{ByteBoundedCache, CacheEntry, CacheFillGuard, CacheMetrics, MIB};
use ds_core::{deadline, error::DataServerError};
use rayon::prelude::*;
use zarrs::array::{Array, ArrayBytes, ArrayShardedExt, ArraySubset, ChunkGrid, CodecOptions};
use zarrs::storage::StoreKey;

use crate::{
    codec_limits::headroom::Estimate,
    read_budget::{workspace_bytes, Budget, Permit},
    store::EngineStore,
};

// Never expand a tiny subset into an arbitrarily large cache fill. Oversized
// chunks retain the ordinary partial-read path, without decoded retention.
const MAX_CHUNK_BYTES: u64 = 64 * MIB;

// Separate from zarrs' internal parallelism: these workers explicitly inherit
// deadlines and use Icechunk's persistent I/O runtime. Codec work never runs
// on the I/O reactor. One shared pool bounds fan-out across collections.
pub(crate) const MAX_PARALLEL_CHUNKS: usize = 4;
static READERS: LazyLock<Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>> =
    LazyLock::new(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(MAX_PARALLEL_CHUNKS)
            .thread_name(|i| format!("zarr-chunk-{i}"))
            .build()
    });

#[derive(Clone, Hash, PartialEq, Eq)]
struct Key {
    revision: Arc<str>,
    array: Arc<str>,
    indices: Vec<u64>,
}

fn overhead(key: &Key) -> u64 {
    (key.revision.len() + key.array.len() + key.indices.capacity() * 8 + 160) as u64
}

pub(crate) struct DecodedCache(ByteBoundedCache<Key, Arc<Vec<u8>>>);

/// One cold inner chunk's encoded bytes: `length` bytes at `offset` in the
/// object of shard `key` (#1353).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct ColdRange {
    pub(crate) key: StoreKey,
    pub(crate) offset: u64,
    pub(crate) length: u64,
}

impl DecodedCache {
    pub(crate) fn new(capacity: u64) -> Self {
        Self(
            ByteBoundedCache::new(capacity, 16 * MIB, |key: &Key, value: &Arc<Vec<u8>>| {
                overhead(key).saturating_add(value.capacity() as u64)
            })
            .with_ghosts(),
        )
    }

    pub(crate) fn metrics(&self) -> CacheMetrics {
        self.0.metrics()
    }

    /// Resize in place, keeping the chunks that fit; the capacity applied
    /// ([`ByteBoundedCache::set_capacity`]).
    pub(crate) fn resize(&self, bytes: u64) -> u64 {
        self.0.set_capacity(bytes)
    }

    /// The least size [`Self::resize`] reaches now.
    pub(crate) fn least_capacity(&self) -> u64 {
        self.0.least_capacity()
    }

    /// Drop every chunk, keeping the capacity.
    pub(crate) fn clear(&self) {
        self.0.clear();
    }
}

pub(crate) struct DecodedArray {
    cache: Arc<DecodedCache>,
    revision: Arc<str>,
    name: Arc<str>,
    grid: ChunkGrid,
    headroom: crate::codec_limits::headroom::Plan,
    /// Shard indexes kept for this snapshot (#1353); `None` reads each
    /// cold inner chunk with a fresh sharding decoder.
    shards: Option<shards::ShardIndexes>,
}

struct PreparedChunk<'a> {
    source: ArraySubset,
    cached: Option<Arc<Vec<u8>>>,
    // Keep the pin/decode allowance until loading fails or transfers it to
    // LoadedChunk. Field order also releases a cached Arc before its permit.
    permit: Option<Arc<Permit>>,
    credit: u64,
    // Release admission before waking a replacement owner on error/unwind.
    // Claims are made before admission, so waiters cannot reserve cold work.
    fill: Option<CacheFillGuard<'a, Key, Arc<Vec<u8>>>>,
}

impl PreparedChunk<'_> {
    fn reservation_bytes(&self, array: &Array<EngineStore>) -> Result<u64, DataServerError> {
        if let Some(bytes) = &self.cached {
            // A resident entry may be evicted while this read holds its Arc.
            // Charge the actual pinned capacity, without decode/index workspace.
            Ok(bytes.capacity() as u64)
        } else {
            workspace_bytes(array, &self.source, true)
        }
    }
}

struct LoadedChunk {
    bytes: Arc<Vec<u8>>,
    source: ArraySubset,
    // Drop the buffer before releasing its reservation, including on errors.
    _permit: Option<Arc<Permit>>,
}

impl DecodedArray {
    pub(crate) fn new(
        array: &Array<EngineStore>,
        revision: Option<&str>,
        name: &str,
        cache: Arc<DecodedCache>,
    ) -> Option<Self> {
        let revision = revision?;
        // Outer transforms can make an inner chunk require decoding a whole
        // shard. Keep the ordinary path for those codec layouts. A zero cache
        // budget disables retention, but still permits bounded inner reads.
        if array.is_sharded() && !array.is_exclusively_sharded() {
            return None;
        }
        Some(Self {
            cache,
            revision: revision.into(),
            name: name.into(),
            grid: array.subchunk_grid(),
            headroom: crate::codec_limits::headroom::Plan::new(array),
            shards: shards::ShardIndexes::new(array),
        })
    }

    /// The weight the cache gives the first inner chunk of `array`, a full
    /// one unless the array is smaller: its native bytes and its key
    /// (#1309). `None` for a chunk it never keeps (over `MAX_CHUNK_BYTES`)
    /// or of no fixed element size.
    pub(crate) fn chunk_weight(&self, array: &Array<EngineStore>) -> Option<u64> {
        let size = array.data_type().fixed_size()?;
        let indices = vec![0; array.shape().len()];
        let chunk = self
            .grid
            .subset(&indices)
            .ok()??
            .overlap(&array.subset_all())
            .ok()?;
        let bytes = byte_length(chunk.shape(), size).ok()? as u64;
        let key = Key {
            revision: self.revision.clone(),
            array: self.name.clone(),
            indices,
        };
        (bytes <= MAX_CHUNK_BYTES).then(|| bytes.saturating_add(overhead(&key)))
    }

    /// The resident shard indexes, which catalog build loads ahead for
    /// the default run.
    pub(crate) fn shard_indexes(&self) -> Option<&shards::ShardIndexes> {
        self.shards.as_ref()
    }

    /// The cold inner chunks a [`Self::read`] of `subset` would fetch, each
    /// as the one byte range its decode then reads (#1353): those the cache
    /// neither holds nor is filling for another read, in shards whose index
    /// is resident. Every other chunk is left to the read: one it decodes as
    /// its whole shard, one in a shard not resident, all-fill ones, and any
    /// of an array whose inner chunks a decode reads in parts
    /// ([`shards::ShardIndexes::inner_range`]).
    pub(crate) fn cold_ranges(
        &self,
        array: &Array<EngineStore>,
        subset: &ArraySubset,
    ) -> Vec<ColdRange> {
        let (Some(shards), Some(size)) = (&self.shards, array.data_type().fixed_size()) else {
            return Vec::new();
        };
        let Ok(Some(chunks)) = self.grid.chunks_in_array_subset(subset) else {
            return Vec::new();
        };
        let mut cold = Vec::new();
        for indices in chunks.indices() {
            let Ok((chunk, key, eligible)) = self.locate(array, indices.to_vec(), size) else {
                continue;
            };
            if eligible && !self.vacant(&key) {
                continue;
            }
            // What the read decodes: see `prepare_chunk`.
            let source = if eligible {
                chunk
            } else {
                match chunk.overlap(subset) {
                    Ok(source) => source,
                    Err(_) => continue,
                }
            };
            let Some(range) = shards.inner_range(&key.indices) else {
                continue;
            };
            if array.chunk_subset(&range.shard).ok().as_ref() == Some(&source) {
                continue;
            }
            cold.push(ColdRange {
                key: array.chunk_key(&range.shard),
                offset: range.offset,
                length: range.length,
            });
        }
        cold
    }

    pub(crate) fn read(
        &self,
        array: &Array<EngineStore>,
        subset: &ArraySubset,
        options: &CodecOptions,
        parallelism: usize,
    ) -> Result<ArrayBytes<'static>, DataServerError> {
        deadline::check()?;
        let size = array
            .data_type()
            .fixed_size()
            .ok_or_else(|| error("non-numeric chunk"))?;
        let length = byte_length(subset.shape(), size)?;
        let budget = crate::encoded::current().map(|context| context.budget.clone());
        let Some(chunks) = self.grid.chunks_in_array_subset(subset).map_err(error)? else {
            let _workspace = budget
                .as_ref()
                .map(|budget| {
                    let bytes = workspace_bytes(array, subset, false).map_err(|err| match err {
                        DataServerError::ResourceExhausted => budget.reject(),
                        err => err,
                    })?;
                    budget.reserve_bytes(bytes)
                })
                .transpose()?;
            return read_native(array, subset, options).map(ArrayBytes::new_flen);
        };
        let mut output = vec![0; length];
        let mut indices = chunks.indices().into_iter().peekable();
        let parallelism = parallelism.clamp(1, MAX_PARALLEL_CHUNKS);
        let end = deadline::current();
        loop {
            deadline::check()?;
            // Bound queued jobs and completed-but-not-copied buffers as well
            // as active decodes. Never collect all chunks of a large window.
            let mut batch = Vec::with_capacity(parallelism);
            while batch.len() < parallelism {
                let Some(next) = indices.peek() else { break };
                // Never wait while holding another fill claim or queued chunk:
                // two overlapping requests could otherwise wait on each other.
                // Flush the batch first; only its first lookup may wait, on the
                // caller rather than one of the shared decode workers.
                let wait = if batch.is_empty() {
                    end.map_or(Duration::from_secs(30), |end| {
                        end.saturating_duration_since(Instant::now())
                    })
                } else {
                    Duration::ZERO
                };
                let Some(mut chunk) =
                    self.prepare_chunk(array, subset, next.to_vec(), size, wait)?
                else {
                    if !batch.is_empty() {
                        break;
                    }
                    return Err(if end.is_some() {
                        DataServerError::DeadlineExceeded
                    } else {
                        error("timed out waiting for a decoded chunk")
                    });
                };
                let mut serial = false;
                chunk.permit = if let Some(budget) = &budget {
                    let bytes = chunk.reservation_bytes(array).map_err(|err| match err {
                        DataServerError::ResourceExhausted => budget.reject(),
                        err => err,
                    })?;
                    let headroom = if chunk.cached.is_some() {
                        Some(Estimate::default())
                    } else {
                        let encoded = self.stored_length(array, next, &chunk.source);
                        self.headroom.bytes(array, &chunk.source, encoded)
                    };
                    serial = headroom.is_none();
                    if serial && !batch.is_empty() {
                        break;
                    }
                    let total = headroom
                        .unwrap_or_default()
                        .total()
                        .and_then(|n| bytes.checked_add(n));
                    let permit = total
                        .map(|total| budget.try_reserve_bytes(total))
                        .transpose()?
                        .flatten();
                    if let Some(permit) = permit {
                        chunk.credit = headroom.unwrap_or_default().credit;
                        Some(permit)
                    } else if !batch.is_empty() {
                        // Drop this unadmitted Arc before I/O. Retry its index
                        // after copying and releasing the current batch.
                        break;
                    } else {
                        // Encoder bounds can greatly exceed actual compressed
                        // sizes. If only the native workspace fits, run one
                        // chunk and admit its actual storage/codec sizes later;
                        // the decoder's own state is never admitted there.
                        serial = true;
                        Some(
                            bytes
                                .checked_add(headroom.unwrap_or_default().context)
                                .map(|bytes| budget.try_reserve_bytes(bytes))
                                .transpose()?
                                .flatten()
                                .ok_or_else(|| budget.reject())?,
                        )
                    }
                } else {
                    None
                };
                batch.push(chunk);
                indices.next();
                if serial {
                    break;
                }
            }
            if batch.is_empty() {
                break;
            }
            let load = |chunk: PreparedChunk<'_>| {
                let _deadline = deadline::enter(end);
                self.load_chunk(array, options, chunk, budget.clone())
            };
            let results: Vec<_> =
                if batch.len() == 1 || batch.iter().all(|chunk| chunk.cached.is_some()) {
                    batch.into_iter().map(load).collect()
                } else {
                    // install joins every job even on failure/unwind. The caller
                    // and each result retain their reservations until copying.
                    READERS
                        .as_ref()
                        .map_err(error)?
                        .install(|| batch.into_par_iter().map(load).collect())
                };
            deadline::check()?;
            for result in results {
                let chunk = result?;
                let overlap = chunk.source.overlap(subset).map_err(error)?;
                copy_overlap(
                    &chunk.bytes,
                    &chunk.source,
                    &mut output,
                    subset,
                    &overlap,
                    size,
                )?;
            }
        }
        deadline::check()?;
        Ok(ArrayBytes::new_flen(output))
    }

    /// The stored bytes a cold read of `source`, in the inner chunk at
    /// `indices`, fetches, when its shard's index is resident. Admission
    /// prepays them in place of the encoder's bound; storage still admits
    /// what it reads. `None` for a read of a whole shard object, which holds
    /// more than its inner chunks.
    fn stored_length(
        &self,
        array: &Array<EngineStore>,
        indices: &[u64],
        source: &ArraySubset,
    ) -> Option<u64> {
        let range = self.shards.as_ref()?.inner_range(indices)?;
        (array.chunk_subset(&range.shard).ok()? != *source).then_some(range.length)
    }

    /// Whether `key` is neither cached nor being filled: the read of it
    /// would fetch. Probes the fill claim without waiting and releases it
    /// at once, so a read arriving in that instant may become its owner, as
    /// after a failed fill.
    fn vacant(&self, key: &Key) -> bool {
        if self.cache.0.contains_key(key) {
            return false;
        }
        match self
            .cache
            .0
            .get_value_or_guard_untracked(key, Duration::ZERO)
        {
            CacheEntry::Vacant(claim) => {
                drop(claim);
                true
            }
            CacheEntry::Value(_) | CacheEntry::Timeout => false,
        }
    }

    /// The inner chunk at `indices`, clipped to the array, its cache key,
    /// and whether the cache keeps it.
    fn locate(
        &self,
        array: &Array<EngineStore>,
        indices: Vec<u64>,
        size: usize,
    ) -> Result<(ArraySubset, Key, bool), DataServerError> {
        let chunk = self
            .grid
            .subset(&indices)
            .map_err(error)?
            .ok_or_else(|| error("chunk is outside the grid"))?
            .overlap(&array.subset_all())
            .map_err(error)?;
        let key = Key {
            revision: self.revision.clone(),
            array: self.name.clone(),
            indices,
        };
        let chunk_length = byte_length(chunk.shape(), size)?;
        let eligible = chunk_length as u64 <= MAX_CHUNK_BYTES
            && (chunk_length as u64).saturating_add(overhead(&key))
                <= self.cache.0.capacity_bytes();
        Ok((chunk, key, eligible))
    }

    fn prepare_chunk(
        &self,
        array: &Array<EngineStore>,
        subset: &ArraySubset,
        indices: Vec<u64>,
        size: usize,
        wait: Duration,
    ) -> Result<Option<PreparedChunk<'_>>, DataServerError> {
        deadline::check()?;
        let (chunk, key, eligible) = self.locate(array, indices, size)?;
        if !eligible {
            return Ok(Some(PreparedChunk {
                source: chunk.overlap(subset).map_err(error)?,
                cached: None,
                permit: None,
                credit: 0,
                fill: None,
            }));
        }
        // Hold the exact hit used for admission: eviction must never turn it
        // into a cold read that has only reserved a cached buffer's capacity.
        let entry = self.cache.0.get_value_or_guard_untracked(&key, wait);
        deadline::check()?;
        let (cached, fill) = match entry {
            CacheEntry::Value(bytes) => (Some(bytes), None),
            CacheEntry::Vacant(guard) => (None, Some(guard)),
            CacheEntry::Timeout => return Ok(None),
        };
        Ok(Some(PreparedChunk {
            source: chunk,
            cached,
            permit: None,
            credit: 0,
            fill,
        }))
    }

    fn load_chunk(
        &self,
        array: &Array<EngineStore>,
        options: &CodecOptions,
        mut chunk: PreparedChunk<'_>,
        budget: Option<Arc<Budget>>,
    ) -> Result<LoadedChunk, DataServerError> {
        deadline::check()?;
        let bytes = if let Some(bytes) = chunk.cached.take() {
            self.cache.0.record_hit();
            bytes
        } else {
            if let Some(fill) = chunk.fill.as_mut() {
                self.cache.0.record_claimed_miss(fill);
                // Claimed before admission: the fill's time starts here.
                fill.restart();
            }
            let result = {
                let _encoded =
                    crate::encoded::enter_prepaid(budget, chunk.permit.clone(), chunk.credit);
                match &self.shards {
                    Some(shards) => match shards.read(array, &chunk.source, options) {
                        Ok(Some(bytes)) => Ok(bytes),
                        Ok(None) => read_native(array, &chunk.source, options),
                        Err(error) => Err(error),
                    },
                    None => read_native(array, &chunk.source, options),
                }
            };
            // End encoded admission before an error drops the chunk's native
            // permit and then its fill claim. A successor must be able to admit
            // its own work, not race reservations retained by the failed owner.
            let bytes = Arc::new(result?);
            if let Some(fill) = chunk.fill.take() {
                let _ = fill.insert(bytes.clone());
            }
            bytes
        };
        Ok(LoadedChunk {
            bytes,
            source: chunk.source,
            _permit: chunk.permit,
        })
    }
}

fn byte_length(shape: &[u64], element_size: usize) -> Result<usize, DataServerError> {
    shape.iter().try_fold(element_size, |n, &dim| {
        usize::try_from(dim)
            .ok()
            .and_then(|dim| n.checked_mul(dim))
            .ok_or(DataServerError::ResourceExhausted)
    })
}

fn read_native(
    array: &Array<EngineStore>,
    subset: &ArraySubset,
    options: &CodecOptions,
) -> Result<Vec<u8>, DataServerError> {
    deadline::check()?;
    let result = array.retrieve_array_subset_opt::<ArrayBytes<'static>>(subset, options);
    // Preserve the typed deadline even when the codec erased the storage error.
    deadline::check()?;
    let bytes = result
        .map_err(crate::catalog::chunk_read_error)?
        .into_fixed()
        .map_err(error)?
        .into_owned();
    Ok(bytes)
}

// Copy contiguous rows in logical array order. zarrs owns all decoding,
// transposition, endian conversion, edge clipping and fill-value semantics.
fn copy_overlap(
    source: &[u8],
    source_region: &ArraySubset,
    target: &mut [u8],
    target_region: &ArraySubset,
    overlap: &ArraySubset,
    size: usize,
) -> Result<(), DataServerError> {
    let ndim = overlap.shape().len();
    let mut rows = overlap.shape().to_vec();
    let width = *rows.last().ok_or_else(|| error("scalar data variable"))? as usize * size;
    rows[ndim - 1] = 1;
    for row in ArraySubset::new_with_shape(rows).indices() {
        deadline::check()?;
        let offset = |region: &ArraySubset| -> usize {
            row.iter().enumerate().fold(0, |offset, (axis, &i)| {
                offset * region.shape()[axis] as usize
                    + (overlap.start()[axis] + i - region.start()[axis]) as usize
            }) * size
        };
        let from = offset(source_region);
        let to = offset(target_region);
        let src = source
            .get(from..from + width)
            .ok_or_else(|| error("decoded chunk is too short"))?;
        let dst = target
            .get_mut(to..to + width)
            .ok_or_else(|| error("invalid subset copy"))?;
        dst.copy_from_slice(src);
    }
    Ok(())
}

fn error(error: impl std::fmt::Display) -> DataServerError {
    DataServerError::Engine(format!("Zarr decoded chunk read: {error}"))
}

mod shards;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod concurrency_tests;
