//! Where analysis grids are computed and kept: one process-wide
//! byte-bounded grid cache, one admission budget for grids being computed,
//! and one bounded pool of dedicated threads that computes them.
//!
//! - **Cache** (`MC_STATION_GRID_CACHE_MB`, default 256): one grid per
//!   (engine instance, parameter, analysis time, revision of its input);
//!   the engine instance stands for its source and method configuration, which
//!   a reload can only change by building a new engine. Single-flight
//!   through the cache's fill guard: concurrent requests for one grid wait
//!   for one computation. One shard, so any grid that fits the budget is
//!   admitted.
//! - **Admission** (`MC_STATION_GRID_MEMORY_MB`, default 512): the bytes of
//!   every grid being computed are reserved before it is queued. A request
//!   that does not fit is turned away at once (`ResourceExhausted`, 503);
//!   the background pre-compute takes only what leaves half the budget to
//!   requests.
//! - **Pool** (`MC_STATION_GRID_WORKERS`, default half the CPUs, 1 to 4):
//!   its own multi-thread Tokio runtime, at most that many request grids at
//!   once, never the request-serving runtime or a per-request rayon
//!   fan-out. The poll has one slot of its own besides them, so its
//!   pre-compute never queues behind request work ([`Queued::Poll`]). A
//!   request's job still queued when its requester's deadline and a short
//!   grace have passed is dropped unstarted ([`Queued::Request`]). A job
//!   runs inside `block_in_place`, so a source whose sync bridge needs a
//!   runtime handle (PostGIS) finds this one.

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use ds_cache::{plan, ByteBoundedCache, CacheFillGuard, CacheMetrics, MIB};
use ds_executor::budget::{ByteBudget, BytePermit};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A grid's cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct GridKey {
    /// The engine instance (unique per construction).
    pub epoch: u64,
    /// Index into the engine's parameters.
    pub parameter: usize,
    /// Analysis time, Unix seconds.
    pub time: i64,
    /// How many times the input of this (parameter, time) had been revised
    /// when the grid's input was recorded ([`store`] re-keys a grid whose
    /// computation found a revision).
    pub revision: u64,
}

/// One computed analysis.
#[derive(Debug)]
pub struct AnalysisGrid {
    /// Row-major cells, row 0 north; NaN where no station is in reach.
    pub values: Vec<f32>,
    /// Stations the analysis was computed from.
    pub stations: usize,
    /// The input slice's fingerprint.
    pub fingerprint: u64,
    /// Each station's leave-one-out residual, in slice order (#1206):
    /// computed with the grid, cached with it.
    pub residuals: Vec<crate::residuals::Residual>,
}

fn weigh(_: &GridKey, grid: &Arc<AnalysisGrid>) -> u64 {
    entry_bytes(grid.values.len(), grid.residuals.len())
}

/// The weight of a cached grid of `cells` cells computed from `stations`
/// stations: its values, a residual per station and the entry's overhead.
/// The cache's demand counts grids with it before they exist (#1309).
pub(crate) fn entry_bytes(cells: usize, stations: usize) -> u64 {
    let residuals = stations * std::mem::size_of::<crate::residuals::Residual>();
    grid_bytes(cells) + residuals as u64 + 128
}

/// Bytes of a grid of `cells` cells.
pub(crate) fn grid_bytes(cells: usize) -> u64 {
    (cells as u64).saturating_mul(4)
}

pub(crate) static CACHE: LazyLock<ByteBoundedCache<GridKey, Arc<AnalysisGrid>>> =
    LazyLock::new(|| {
        let (bytes, source) = plan::env_bytes("MC_STATION_GRID_CACHE_MB", 256);
        // A demand cache (#1311): its shard admits at most its hot share,
        // so a resize below its grids would refuse every grid.
        ByteBoundedCache::new_single_shard(bytes, 4 * MIB, weigh)
            .with_entry_floor()
            .with_ghosts()
            .registered(
                "station_grid_cache",
                plan::Scope::Engine("station-grid"),
                source,
            )
    });

/// Admission for grids being computed.
pub(crate) static BUDGET: LazyLock<Arc<ByteBudget>> = LazyLock::new(|| {
    let (bytes, source) = plan::env_bytes("MC_STATION_GRID_MEMORY_MB", 512);
    let budget = Arc::new(ByteBudget::new(bytes));
    budget.register(
        "station_grid_compute",
        plan::Scope::Engine("station-grid"),
        source,
    );
    budget
});

/// Bytes a computation holds besides its grid: the station slice, its
/// index and the source's response.
pub(crate) const COMPUTE_SLACK_BYTES: u64 = 4 * MIB;

/// Snapshot of the grid cache for `/metrics`.
pub fn cache_metrics() -> CacheMetrics {
    CACHE.metrics()
}

/// Resize the grid cache to `bytes` in place, keeping the grids that fit,
/// and never below four of its largest grid (#1311). Its size comes from
/// the environment, which cannot change without a restart: nothing calls
/// this on reload yet.
///
/// Returns the capacity applied: a shrink stops where the cache's shards
/// still hold 32 entries each, and a growth from 0 takes `quick_cache`'s
/// default hot share ([`ds_cache::ByteBoundedCache::set_capacity`]).
pub fn resize_cache(bytes: u64) -> u64 {
    CACHE.set_capacity(bytes)
}

/// `(reserved bytes, capacity bytes, rejected admissions)` of the
/// computation budget, for `/metrics`.
pub fn budget_metrics() -> (u64, u64, u64) {
    BUDGET.metrics()
}

/// The grid cache's configured capacity in bytes.
pub(crate) fn cache_capacity() -> u64 {
    CACHE.capacity_bytes()
}

/// The grid cache's capacity once the load being built is accepted: the
/// size its staged `[memory.caches] station_grid` gives it, else its
/// capacity now (`ds_cache::plan::keys::pending_bytes`, #1313). What a
/// collection built in that load checks its grid against, so a reload
/// that raises the key loads the collection, and one that lowers it fails
/// the collection rather than shrinking the cache under it.
pub(crate) fn cache_capacity_for_load() -> u64 {
    plan::keys::pending_bytes("station_grid", cache_capacity())
}

/// The computation budget's capacity once the load being built is
/// accepted, as [`cache_capacity_for_load`]: `[memory.caches]
/// station_grid_compute`.
pub(crate) fn budget_for_load() -> u64 {
    plan::keys::pending_bytes("station_grid_compute", BUDGET.capacity())
}

/// Drop one engine instance's grids (it was shut down).
pub(crate) fn evict_epoch(epoch: u64) {
    CACHE.retain(|key, _| key.epoch != epoch);
}

/// Publish a computed grid to whoever waits on `guard`, claimed under
/// `claimed`, and keep it under `current`: the key of the input it was
/// computed from, as recorded once it was computed. A computation that
/// found its input revised moved the revision after `claimed` was taken, so
/// the grid goes under the new revision, where the next request looks
/// (#1206). `None` (a newer input was recorded meanwhile) leaves it where
/// it was claimed.
pub(crate) fn store(
    guard: CacheFillGuard<'static, GridKey, Arc<AnalysisGrid>>,
    claimed: GridKey,
    current: Option<GridKey>,
    grid: Arc<AnalysisGrid>,
) {
    let _ = guard.insert(Arc::clone(&grid));
    if let Some(current) = current.filter(|key| *key != claimed) {
        // Nobody asks for the claimed revision any more: move the entry
        // rather than count its bytes twice.
        CACHE.remove(&claimed);
        CACHE.insert(current, grid);
    }
}

/// Reserve a request's computation, or fail with `ResourceExhausted`.
pub(crate) fn reserve(bytes: u64) -> Result<BytePermit, ds_core::error::DataServerError> {
    BUDGET.reserve(bytes)
}

/// Reserve a background computation if it leaves requests their half.
pub(crate) fn reserve_background(bytes: u64) -> Option<BytePermit> {
    BUDGET.try_reserve_background(bytes)
}

struct Pool {
    runtime: tokio::runtime::Runtime,
    /// Slots every job may take.
    slots: Arc<Semaphore>,
    /// The slot only the poll takes, so its pre-compute starts while
    /// request jobs hold or queue for every other one.
    poll_slot: Arc<Semaphore>,
}

/// Grids computed at once.
pub fn pool_workers() -> usize {
    std::env::var("MC_STATION_GRID_WORKERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get() / 2)
                .unwrap_or(1)
                .clamp(1, 4)
        })
        .min(64)
}

static POOL: LazyLock<Pool> = LazyLock::new(|| {
    let workers = pool_workers();
    Pool {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .thread_name("mc-station-grid")
            .enable_all()
            .build()
            .expect("station-grid pool runtime"),
        slots: Arc::new(Semaphore::new(workers)),
        poll_slot: Arc::new(Semaphore::new(1)),
    }
});

/// Who queued a job on the pool: which slots it may take, and how long it
/// may wait for one.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Queued {
    /// A request's analysis. It takes one of the shared slots; one not
    /// started by `not_after` (its requester's deadline and a short grace,
    /// `None` for a caller without a deadline) is dropped unstarted, which
    /// releases its fill guard and its reservation, so the next request
    /// for its grid computes it.
    Request { not_after: Option<Instant> },
    /// The poll's pre-compute or re-check: never dropped. It takes the
    /// poll's own slot or a shared one, whichever is free first, so it
    /// never waits behind request jobs.
    Poll,
}

/// What became of a queued job, as [`spawn`] hands it to the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    /// It holds a pool slot: compute.
    Run,
    /// A request's job still queued at its `not_after`: answer whoever
    /// still listens and release what it holds, computing nothing.
    Dropped,
}

/// Run `job` on the pool once a slot is free (see [`Queued`]), inside
/// `block_in_place`, with [`Start::Run`]; a request's job not started by
/// its `not_after` is called with [`Start::Dropped`] instead, at once. A job
/// that starts runs to completion even when whoever queued it stops
/// waiting, so its grid still lands in the cache for the retry.
pub(crate) fn spawn(queued: Queued, job: impl FnOnce(Start) + Send + 'static) {
    POOL.runtime.spawn(async move {
        match slot(queued).await {
            Some(_slot) => tokio::task::block_in_place(|| job(Start::Run)),
            None => job(Start::Dropped),
        }
    });
}

/// A pool slot for a job queued by `queued`, or `None` for a request job
/// still queued at its `not_after`.
async fn slot(queued: Queued) -> Option<OwnedSemaphorePermit> {
    let shared = POOL.slots.clone().acquire_owned();
    match queued {
        Queued::Poll => tokio::select! {
            biased;
            Ok(slot) = POOL.poll_slot.clone().acquire_owned() => Some(slot),
            Ok(slot) = shared => Some(slot),
            else => None,
        },
        Queued::Request { not_after: None } => shared.await.ok(),
        Queued::Request {
            not_after: Some(not_after),
        } => {
            let slot = tokio::time::timeout_at(not_after.into(), shared)
                .await
                .ok()?
                .ok()?;
            // A slot free at once is taken even past `not_after`: check.
            (Instant::now() < not_after).then_some(slot)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1311: the process-wide grid cache resizes in place and reports its
    /// new capacity.
    #[test]
    fn the_grid_cache_resizes_in_place() {
        let before = cache_metrics().capacity_bytes;
        resize_cache(before + MIB);
        assert_eq!(cache_metrics().capacity_bytes, before + MIB);
        resize_cache(before);
        assert_eq!(cache_metrics().capacity_bytes, before);
    }
}
