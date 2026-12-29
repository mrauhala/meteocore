//! Bounded render admission and blocking execution shared by HTTP APIs.
pub mod budget;
pub mod field_jobs;
pub mod flights;
use ds_core::error::DataServerError;
use std::cell::RefCell;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Built-in slot count: 2× available CPUs, min 8. A slot's "ownership" of a
/// CPU is loose because decode/encode interleaves with bilinear passes.
pub fn default_render_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .saturating_mul(2)
        .max(8)
}

static SLOT_COUNT: OnceLock<usize> = OnceLock::new();

/// The process-wide render slot count. The first read fixes it: the value
/// from [`set_render_concurrency`], else [`default_render_concurrency`].
pub fn render_concurrency() -> usize {
    *SLOT_COUNT.get_or_init(default_render_concurrency)
}

/// Fix the slot count from `[server] render_concurrency` (#209; range is
/// validated at config load). Call before anything reads the slots: they are
/// sized once and survive reloads. Too late, it returns the fixed count.
pub fn set_render_concurrency(slots: usize) -> Result<(), usize> {
    match SLOT_COUNT.set(slots) {
        Ok(()) => Ok(()),
        Err(_) if render_concurrency() == slots => Ok(()),
        Err(_) => Err(render_concurrency()),
    }
}

/// Process lifetime: reload must not double the number of running renders.
pub static RENDER_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(render_concurrency())));
static QUEUE_CAPACITY: LazyLock<usize> = LazyLock::new(|| {
    env_usize(
        "MC_RENDER_QUEUE_CAPACITY",
        render_concurrency().saturating_mul(3),
    )
});
static WAITING: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(*QUEUE_CAPACITY)));
static TIMEOUT: LazyLock<Duration> = LazyLock::new(|| env_millis("MC_RENDER_TIMEOUT_MS", 3000));

/// The deadline of a render drawing `layers` layers in turn: the render
/// deadline once per layer, at least once.
fn layered_timeout(timeout: Duration, layers: usize) -> Duration {
    timeout.saturating_mul(u32::try_from(layers.max(1)).unwrap_or(u32::MAX))
}
/// WMS GetFeatureInfo's deadline, its own and not the render deadline
/// (#1103): a cold position query can need longer than a render.
static FEATURE_INFO_TIMEOUT: LazyLock<Duration> =
    LazyLock::new(|| env_millis("MC_FEATURE_INFO_TIMEOUT_MS", 10_000));
static REJECTED: AtomicU64 = AtomicU64::new(0);

/// How many cold 3D Tiles contents compute at once: a quarter of the
/// available CPUs, at least two, so one slow encode cannot stall every other
/// 3D load. api-3dtiles sizes its content pool with it.
pub fn content_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|cpus| (cpus.get() / 4).max(2))
        .unwrap_or(2)
}

/// The 3D content computations that may wait for a content slot (#1610):
/// three per slot, but at least 24, since one 3D viewer loads six frames at
/// once whatever the host's size.
static VOLUME_QUEUE_CAPACITY: LazyLock<usize> =
    LazyLock::new(|| content_concurrency().saturating_mul(3).max(24));
/// 3D content waiters' own queue. They wait for the content pool, not a
/// render slot, for up to 30 s: in [`WAITING`] they would leave map bursts
/// less room and shed them earlier (#1610).
static VOLUME_WAITING: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(*VOLUME_QUEUE_CAPACITY)));
static VOLUME_REJECTED: AtomicU64 = AtomicU64::new(0);

/// The 3D content queue's figures, for `/metrics`.
pub struct VolumeQueueMetrics {
    pub queued: usize,
    pub capacity: usize,
    /// Shed at once because the queue was full: never a deadline.
    pub rejected: u64,
}
pub fn volume_queue_metrics() -> VolumeQueueMetrics {
    VolumeQueueMetrics {
        queued: VOLUME_QUEUE_CAPACITY.saturating_sub(VOLUME_WAITING.available_permits()),
        capacity: *VOLUME_QUEUE_CAPACITY,
        rejected: VOLUME_REJECTED.load(Ordering::Relaxed),
    }
}

/// Deadline expiries by stage: waiting for memory or a slot, or admitted.
static TIMED_OUT_QUEUE: AtomicU64 = AtomicU64::new(0);
static TIMED_OUT_RENDER: AtomicU64 = AtomicU64::new(0);

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v <= Semaphore::MAX_PERMITS)
        .unwrap_or(default)
}

/// A deadline from a millisecond env var, at most one day.
fn env_millis(name: &str, default: usize) -> Duration {
    Duration::from_millis(env_usize(name, default).min(86_400_000) as u64)
}

pub struct Metrics {
    pub queued: usize,
    pub capacity: usize,
    /// Shed at once because the waiting queue was full: never a deadline.
    pub rejected: u64,
    /// Deadline expired while waiting for raster memory or a render slot.
    pub timed_out_queue: u64,
    /// Deadline expired after admission: blocking-pool dispatch, engine read
    /// or encoding (#147).
    pub timed_out_render: u64,
}
pub fn metrics() -> Metrics {
    Metrics {
        queued: QUEUE_CAPACITY.saturating_sub(WAITING.available_permits()),
        capacity: *QUEUE_CAPACITY,
        rejected: REJECTED.load(Ordering::Relaxed),
        timed_out_queue: TIMED_OUT_QUEUE.load(Ordering::Relaxed),
        timed_out_render: TIMED_OUT_RENDER.load(Ordering::Relaxed),
    }
}

/// Which path served a raster render response: the fixed `outcome` label of
/// the server's `render_duration_seconds` histogram (#466). Kept apart so
/// sub-millisecond hits no longer bury the cold-render tail (#248).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderOutcome {
    /// Served from the rendered-output cache, without admission.
    Hit,
    /// A WMS view assembled from meta-tiles that were all cached: no engine read.
    Assembled,
    /// The engine read source data: a direct render, or a meta-tiled view
    /// with at least one uncached tile.
    Cold,
}

impl RenderOutcome {
    pub const ALL: [Self; 3] = [Self::Hit, Self::Assembled, Self::Cold];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Assembled => "assembled",
            Self::Cold => "cold",
        }
    }
}

/// One step of a served render: the fixed `phase` label of the server's
/// `render_phase_seconds` histogram (#147).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderPhase {
    /// Admission: waiting for raster memory and a render slot.
    Queue,
    /// The engine's `get_raster_tile`: source read, decode and reproject.
    /// Summed over the uncached tiles of a meta-tiled WMS view.
    Engine,
    /// Values to pixels: through the colormap, composing an RGB composite's
    /// bands, or tracing contour lines. Summed over the uncached tiles of a
    /// meta-tiled WMS view; a view of cached tiles has none.
    Colorize,
    /// WMS only: making one image of parts. Copying a view's pixels out of
    /// its meta-tiles, also when a PNG copies them line by line as it scans
    /// them, and drawing layers over each other.
    Assemble,
    /// PNG only: painting the background and scanning the pixels for a
    /// palette of at most 256 colours.
    Palette,
    /// The image encoder: filtering and deflate for PNG. For JPEG and WebP,
    /// which scan nothing, it includes painting the background.
    Encode,
}

impl RenderPhase {
    pub const ALL: [Self; 6] = [
        Self::Queue,
        Self::Engine,
        Self::Colorize,
        Self::Assemble,
        Self::Palette,
        Self::Encode,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Engine => "engine",
            Self::Colorize => "colorize",
            Self::Assemble => "assemble",
            Self::Palette => "palette",
            Self::Encode => "encode",
        }
    }

    /// Whether the phase works on the output image, so its cost follows the
    /// image's size and format: the phases `render_image_seconds` splits by
    /// both.
    pub const fn is_image(self) -> bool {
        !matches!(self, Self::Queue | Self::Engine)
    }
}

/// The image a render encoded: the bounded `format` and `megapixels` labels
/// of the server's `render_image_seconds` histogram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderedImage {
    /// What it was encoded as: a `ds_render::EncodedFormat` name, never a
    /// request value.
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
}

impl RenderedImage {
    /// Every value [`Self::size_class`] returns, smallest first.
    pub const SIZE_CLASSES: [&'static str; 5] = ["0-0.3", "0.3-1", "1-2.5", "2.5-5", "5+"];

    /// Which of the fixed size classes the image is in, by its megapixels
    /// (10⁶ pixels), upper bound included: map tiles up to 512 × 512, small
    /// maps, laptop to Full HD views, large screens, and beyond.
    pub const fn size_class(self) -> &'static str {
        let class = match self.width as u64 * self.height as u64 {
            0..=300_000 => 0,
            300_001..=1_000_000 => 1,
            1_000_001..=2_500_000 => 2,
            2_500_001..=5_000_000 => 3,
            _ => 4,
        };
        Self::SIZE_CLASSES[class]
    }
}

/// The meta-tiles covering one WMS view, summed over its meta-tiled layers,
/// by where their pixels came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewTiles {
    /// In the meta-tile cache, or put there by another request while this
    /// one waited (#512).
    pub cached: u32,
    /// Read from the engine and colourised.
    pub colorized: u32,
    /// Read from the engine, or outside the projection: all nodata.
    pub empty: u32,
}

impl ViewTiles {
    /// The counts with their `source` label.
    pub fn by_source(self) -> [(&'static str, u32); 3] {
        [
            ("cached", self.cached),
            ("colorized", self.colorized),
            ("empty", self.empty),
        ]
    }
}

/// Where one served render spent its time, by [`RenderPhase`]. A phase the
/// render skipped (a hit's admission, an all-nodata tile's encode) stays
/// unset and records nothing, so it cannot drag that phase's quantiles to 0.
/// It also says what the time went on: the encoded image and a WMS view's
/// meta-tiles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderPhases {
    times: [Option<Duration>; RenderPhase::ALL.len()],
    /// The encoded image; `None` when nothing was encoded (an all-nodata
    /// view, whose empty image is memoized).
    pub image: Option<RenderedImage>,
    /// `None` when no layer was meta-tiled.
    pub view_tiles: Option<ViewTiles>,
}

impl RenderPhases {
    /// Add `elapsed` to `phase`.
    pub fn add(&mut self, phase: RenderPhase, elapsed: Duration) {
        let slot = &mut self.times[phase as usize];
        *slot = Some(slot.unwrap_or_default() + elapsed);
    }

    pub fn get(&self, phase: RenderPhase) -> Option<Duration> {
        self.times[phase as usize]
    }

    /// Record the encoded `image`, its palette scan when it had one, and
    /// its encode: the one way every raster path reports them.
    pub fn add_image(&mut self, image: RenderedImage, palette: Option<Duration>, encode: Duration) {
        self.image = Some(image);
        if let Some(palette) = palette {
            self.add(RenderPhase::Palette, palette);
        }
        self.add(RenderPhase::Encode, encode);
    }

    /// Count one meta-tiled layer's `tiles` into the view's.
    pub fn add_view_tiles(&mut self, tiles: ViewTiles) {
        let sum = self.view_tiles.get_or_insert_default();
        sum.cached += tiles.cached;
        sum.colorized += tiles.colorized;
        sum.empty += tiles.empty;
    }

    /// The phases this render ran, in [`RenderPhase::ALL`] order.
    pub fn iter(&self) -> impl Iterator<Item = (RenderPhase, Duration)> + '_ {
        RenderPhase::ALL
            .into_iter()
            .filter_map(|phase| self.get(phase).map(|elapsed| (phase, elapsed)))
    }
}

/// Response extension carrying one render's latency, from the rendered-cache
/// lookup to the response, and its phase breakdown. The raster API handlers
/// attach it and the server's metrics middleware records it, so engines and
/// API crates stay metric-free. Only served renders carry one: shed,
/// timed-out and failed renders have their own counters and error responses.
#[derive(Clone, Debug)]
pub struct RenderTiming {
    /// The collection's registry id: config-bounded, never a raw layer name.
    pub collection: String,
    pub outcome: RenderOutcome,
    pub elapsed: Duration,
    /// Empty for a hit, which runs none of the phases.
    pub phases: RenderPhases,
}

impl RenderTiming {
    /// The latency of a render block that began at `start`.
    pub fn since(collection: &str, outcome: RenderOutcome, start: Instant) -> Self {
        Self {
            collection: collection.to_owned(),
            outcome,
            elapsed: start.elapsed(),
            phases: RenderPhases::default(),
        }
    }

    /// The same timing, with the phases the render measured.
    pub fn with_phases(self, phases: RenderPhases) -> Self {
        Self { phases, ..self }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("Server busy, try again later")]
    Busy,
    #[error("Render deadline exceeded, try again later")]
    Timeout,
    #[error("Render task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Debug)]
pub struct RenderJob {
    permit: OwnedSemaphorePermit,
    deadline: Instant,
    /// The queue it was admitted through, which it rejoins while it waits
    /// without its slot ([`wait_without_slot`]).
    waiting: Arc<Semaphore>,
}

impl RenderJob {
    /// Reserve output memory and CPU together. Short bursts wait in the same
    /// bounded queue as CPU contention, without occupying a CPU slot while
    /// waiting for memory. Both waits consume the original render deadline.
    pub async fn acquire_raster(
        slots: Arc<Semaphore>,
        width: u32,
        height: u32,
    ) -> Result<(Self, Arc<budget::RenderPermit>), ExecutionError> {
        Self::acquire_raster_planes(slots, width, height, 1).await
    }

    /// [`Self::acquire_raster`] for a render that holds `planes` value
    /// planes of the output size at once: an RGB composite's bands (#819).
    /// It charges [`budget::raster_bytes`], the single-plane charge plus
    /// [`budget::PLANE_BYTES_PER_PIXEL`] per further plane, against the same
    /// memory budget, queue and deadline.
    pub async fn acquire_raster_planes(
        slots: Arc<Semaphore>,
        width: u32,
        height: u32,
        planes: usize,
    ) -> Result<(Self, Arc<budget::RenderPermit>), ExecutionError> {
        Self::acquire_bytes_on(
            slots,
            WAITING.clone(),
            *TIMEOUT,
            budget::RENDER_MEMORY.clone(),
            budget::raster_bytes(width, height, planes),
        )
        .await
    }

    /// [`Self::acquire_raster_planes`] for a render that draws `layers`
    /// layers into one image, one at a time (a WMS GetMap with several
    /// `LAYERS`, #1181): `planes` is the most value planes one layer holds.
    /// It charges [`budget::layered_raster_bytes`], one layer's charge plus
    /// the RGBA image of the layers below, against the same memory budget
    /// and queue, and takes one CPU slot: the layers run in turn on one
    /// worker. Its deadline is the render deadline once per layer, so a
    /// list is not shed where each of its layers alone would be served.
    pub async fn acquire_layered_raster(
        slots: Arc<Semaphore>,
        width: u32,
        height: u32,
        planes: usize,
        layers: usize,
    ) -> Result<(Self, Arc<budget::RenderPermit>), ExecutionError> {
        Self::acquire_bytes_on(
            slots,
            WAITING.clone(),
            layered_timeout(*TIMEOUT, layers),
            budget::RENDER_MEMORY.clone(),
            budget::layered_raster_bytes(width, height, planes),
        )
        .await
    }

    /// Reserve `bytes` of memory, the caller's estimate of what the work
    /// holds, and a CPU slot, waiting as [`Self::acquire_raster`] does. An
    /// estimate over the whole budget is charged as the whole budget, so the
    /// work runs with no other render's memory reserved instead of never:
    /// for work whose size follows the data, a vector tile's encode (#1611),
    /// not the request.
    pub async fn acquire_memory(
        slots: Arc<Semaphore>,
        bytes: u64,
    ) -> Result<(Self, Arc<budget::RenderPermit>), ExecutionError> {
        let memory = budget::RENDER_MEMORY.clone();
        let charge = bytes.min(memory.capacity());
        Self::acquire_bytes_on(slots, WAITING.clone(), *TIMEOUT, memory, Some(charge)).await
    }

    #[cfg(test)]
    async fn acquire_raster_on(
        slots: Arc<Semaphore>,
        waiting: Arc<Semaphore>,
        timeout: Duration,
        memory: Arc<budget::RenderBudget>,
        width: u32,
        height: u32,
    ) -> Result<(Self, Arc<budget::RenderPermit>), ExecutionError> {
        Self::acquire_bytes_on(
            slots,
            waiting,
            timeout,
            memory,
            budget::raster_bytes(width, height, 1),
        )
        .await
    }

    /// Reserve `bytes` of output memory (from [`budget::raster_bytes`];
    /// `None` never fits), then a CPU slot.
    async fn acquire_bytes_on(
        slots: Arc<Semaphore>,
        waiting: Arc<Semaphore>,
        timeout: Duration,
        memory: Arc<budget::RenderBudget>,
        bytes: Option<u64>,
    ) -> Result<(Self, Arc<budget::RenderPermit>), ExecutionError> {
        let deadline = Instant::now() + timeout;
        // A request that can never fit must not occupy the waiting queue.
        if !memory.fits(bytes) {
            memory.reject_oversize();
            return Err(ExecutionError::Busy);
        }
        if let Some(reservation) = memory.try_reserve(bytes) {
            if let Ok(permit) = slots.clone().try_acquire_owned() {
                let job = Self {
                    permit,
                    deadline,
                    waiting,
                };
                return Ok((job, Arc::new(reservation)));
            }
        }
        let _queued = waiting.clone().try_acquire_owned().map_err(|_| {
            REJECTED.fetch_add(1, Ordering::Relaxed);
            ExecutionError::Busy
        })?;
        let reservation = tokio::time::timeout_at(deadline.into(), memory.reserve(bytes))
            .await
            .map_err(|_| {
                memory.reject_deadline();
                timeout_error(&TIMED_OUT_QUEUE)
            })?
            // The budget shrank below it while it waited (#1311): shed like
            // a request larger than the budget, not left to its deadline.
            .ok_or_else(|| {
                memory.reject_oversize();
                ExecutionError::Busy
            })?;
        let permit = tokio::time::timeout_at(deadline.into(), slots.acquire_owned())
            .await
            .map_err(|_| timeout_error(&TIMED_OUT_QUEUE))?
            .map_err(|_| ExecutionError::Busy)?;
        let job = Self {
            permit,
            deadline,
            waiting,
        };
        Ok((job, Arc::new(reservation)))
    }

    pub async fn acquire(slots: Arc<Semaphore>) -> Result<Self, ExecutionError> {
        Self::acquire_on(slots, WAITING.clone(), *TIMEOUT).await
    }

    /// 3D meshing legitimately takes longer than an interactive raster: it
    /// has a 30-second deadline, and waits for the content pool's `slots` in
    /// a bounded queue of its own, never in the raster render queue (#1610).
    pub async fn acquire_volume(slots: Arc<Semaphore>) -> Result<Self, ExecutionError> {
        Self::admit(
            slots,
            VOLUME_WAITING.clone(),
            Duration::from_secs(30),
            &VOLUME_REJECTED,
        )
        .await
    }

    /// WMS GetFeatureInfo's admission, for [`Self::run_query`]: the render
    /// slots and queue, no memory (one point), under its own deadline,
    /// `MC_FEATURE_INFO_TIMEOUT_MS` (10 s), instead of the render deadline
    /// (#1103). As for every job, the deadline starts here, so it bounds the
    /// wait for a slot and the query together.
    pub async fn acquire_feature_info(slots: Arc<Semaphore>) -> Result<Self, ExecutionError> {
        Self::acquire_on(slots, WAITING.clone(), *FEATURE_INFO_TIMEOUT).await
    }

    async fn acquire_on(
        slots: Arc<Semaphore>,
        waiting: Arc<Semaphore>,
        timeout: Duration,
    ) -> Result<Self, ExecutionError> {
        Self::admit(slots, waiting, timeout, &REJECTED).await
    }

    /// Take a slot, waiting for one in `waiting` until `timeout`; a full
    /// queue sheds at once and counts in `rejected`.
    async fn admit(
        slots: Arc<Semaphore>,
        waiting: Arc<Semaphore>,
        timeout: Duration,
        rejected: &AtomicU64,
    ) -> Result<Self, ExecutionError> {
        let deadline = Instant::now() + timeout;
        let permit = match slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                // Only actual waiters count; zero queue capacity still allows
                // immediately available CPU slots. RAII releases on disconnect.
                let _queued = waiting.clone().try_acquire_owned().map_err(|_| {
                    rejected.fetch_add(1, Ordering::Relaxed);
                    ExecutionError::Busy
                })?;
                tokio::time::timeout_at(deadline.into(), slots.acquire_owned())
                    .await
                    .map_err(|_| timeout_error(&TIMED_OUT_QUEUE))?
                    .map_err(|_| ExecutionError::Busy)?
            }
        };
        Ok(Self {
            permit,
            deadline,
            waiting,
        })
    }

    /// Run `work` on a blocking-pool thread of the calling runtime, as a
    /// render's `get_raster_tile` runs.
    pub async fn run<T: Send + 'static>(
        self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ExecutionError> {
        let deadline = self.deadline;
        let task = tokio::task::spawn_blocking(self.worker(work));
        join(task, deadline).await
    }

    /// Run a synchronous engine query, such as the EDR position query WMS
    /// GetFeatureInfo reads (#1064), with the slot and deadline of
    /// [`Self::run`], as a task on [`query_runtime`], never on the runtime
    /// that serves the request. `block_in_place` is valid there, and an
    /// engine that takes `Handle::current()`, as GRIB's field jobs and the
    /// `DataStore` bridge do, spawns onto the query runtime (root CLAUDE.md
    /// Critical Rule 7). api-edr runs its queries on the same runtime,
    /// under its own admission and deadline (#1103).
    pub async fn run_query<T: Send + 'static>(
        self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ExecutionError> {
        let deadline = self.deadline;
        let worker = self.worker(work);
        let task = query_runtime().spawn(async move { worker() });
        join(task, deadline).await
    }

    /// `work` as a worker: it owns the slot until it returns, runs under the
    /// absolute deadline, and never starts once that has passed. The slot
    /// sits where [`wait_without_slot`] finds it while `work` runs.
    fn worker<T>(
        self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> impl FnOnce() -> Result<T, ExecutionError> + Send + 'static {
        let Self {
            permit,
            deadline,
            waiting,
        } = self;
        move || {
            let _slot = RunningScope::enter(Running {
                permit,
                deadline,
                waiting,
            });
            let _scope = ds_core::deadline::enter(Some(deadline));
            if Instant::now() >= deadline {
                return Err(ExecutionError::Timeout);
            }
            Ok(work())
        }
    }
}

thread_local! {
    /// The slot of the job whose worker runs on this thread, from the
    /// worker's start to its return, for [`wait_without_slot`].
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
}

/// A running job's slot, and what it needs to take one again.
struct Running {
    permit: OwnedSemaphorePermit,
    deadline: Instant,
    waiting: Arc<Semaphore>,
}

/// Keeps a running job's slot in [`RUNNING`] and releases it, or the slot
/// taken in its place, when the worker returns or unwinds.
struct RunningScope(Option<Running>);

impl RunningScope {
    fn enter(running: Running) -> Self {
        Self(RUNNING.replace(Some(running)))
    }
}

impl Drop for RunningScope {
    fn drop(&mut self) {
        drop(RUNNING.replace(self.0.take()));
    }
}

/// Run `wait`, a blocking wait for work another job is doing, such as
/// another tile's build of a value both need (#1155), without holding this
/// job's render slot, so that work and other renders can use it meanwhile.
/// The job then takes a slot again, behind the renders already queued for
/// one, before this returns. Call it only around a wait that uses no CPU:
/// the slots bound the CPU renders use.
///
/// While it waits the job counts as a queued render, so the queue still
/// bounds the renders admitted at once. It keeps its memory reservation and
/// its deadline. With the queue full it keeps its slot and waits in it, as
/// it would without this call: a running job is never shed. Outside a
/// job's worker `wait` just runs.
///
/// `Err(DeadlineExceeded)` when the job's deadline passes before a slot
/// frees; `wait`'s result is dropped then.
pub fn wait_without_slot<T>(wait: impl FnOnce() -> T) -> Result<T, DataServerError> {
    let Some(running) = RUNNING.with_borrow_mut(Option::take) else {
        return Ok(wait());
    };
    let Ok(queued) = running.waiting.clone().try_acquire_owned() else {
        RUNNING.set(Some(running));
        return Ok(wait());
    };
    let Running {
        permit,
        deadline,
        waiting,
    } = running;
    let slots = permit.semaphore().clone();
    drop(permit);
    let output = wait();
    // The slots are never closed: a closed semaphore would end the job as
    // its deadline does.
    let permit = block_until(slots.acquire_owned(), deadline)
        .and_then(Result::ok)
        .ok_or(DataServerError::DeadlineExceeded)?;
    drop(queued);
    RUNNING.set(Some(Running {
        permit,
        deadline,
        waiting,
    }));
    Ok(output)
}

/// Poll `future` on this thread until it is ready or `deadline` passes,
/// parking between polls. Tokio's semaphore needs no runtime, only a waker;
/// `unconstrained` keeps a query-runtime worker's task budget from holding
/// the permit back.
fn block_until<F: Future>(future: F, deadline: Instant) -> Option<F::Output> {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(tokio::task::coop::unconstrained(future));
    loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return Some(output);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::park_timeout(deadline - now);
    }
}

/// The name of every [`query_runtime`] thread, its workers and its blocking
/// pool alike.
pub const QUERY_THREAD_NAME: &str = "mc-query";

/// How many workers [`query_runtime`] has: the available CPUs, two to
/// eight. api-edr admits this many queries at once.
pub fn query_workers() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2)
        .clamp(2, 8)
}

/// The one process-wide runtime synchronous engine queries run on, off the
/// runtime that serves requests (root CLAUDE.md Critical Rules 6 and 7,
/// #1103): api-edr's data queries, under its own admission and 30 s
/// deadline, and WMS GetFeatureInfo through [`RenderJob::run_query`], under
/// the render slots and `MC_FEATURE_INFO_TIMEOUT_MS`. Each API's admission
/// bounds how many queries it holds; a query waiting here for a worker
/// still counts against its own deadline, and is aborted when that expires
/// first. `block_in_place` is valid on its workers, and an engine that takes
/// `Handle::current()` spawns onto it. Its blocking pool serves the engines
/// that need a blocking thread (EDR cross-section trajectories).
pub fn query_runtime() -> &'static tokio::runtime::Handle {
    static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(query_workers())
            .thread_name(QUERY_THREAD_NAME)
            .enable_all()
            .build()
            .expect("query runtime")
    });
    RUNTIME.handle()
}

/// Await a worker `task` until `deadline`.
async fn join<T>(
    task: tokio::task::JoinHandle<Result<T, ExecutionError>>,
    deadline: Instant,
) -> Result<T, ExecutionError> {
    // abort only cancels tasks that have not started. Running work owns its
    // permit until completion, even after HTTP timeout or disconnection.
    let _abort = AbortOnDrop(task.abort_handle());
    let result = tokio::time::timeout_at(deadline.into(), task)
        .await
        .map_err(|_| timeout_error(&TIMED_OUT_RENDER))??;
    // Count at the request boundary, exactly once. Counting inside the
    // worker would race the outer timeout and could count one expiry twice.
    if matches!(&result, Err(ExecutionError::Timeout)) || Instant::now() >= deadline {
        return Err(timeout_error(&TIMED_OUT_RENDER));
    }
    result
}

/// Count one deadline expiry against its stage's counter.
fn timeout_error(stage: &AtomicU64) -> ExecutionError {
    stage.fetch_add(1, Ordering::Relaxed);
    ExecutionError::Timeout
}
struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A render of N layers gets the render deadline N times (#1181).
    #[test]
    fn layered_deadline_is_one_render_deadline_per_layer() {
        let second = Duration::from_secs(1);
        assert_eq!(layered_timeout(second, 0), second);
        assert_eq!(layered_timeout(second, 1), second);
        assert_eq!(layered_timeout(second, 5), 5 * second);
        assert_eq!(
            layered_timeout(second, usize::MAX),
            Duration::from_secs(u64::from(u32::MAX))
        );
    }

    async fn wait_until_queued(waiting: &Semaphore, available: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while waiting.available_permits() != available {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn raster_memory_wait_is_bounded_cancellable_and_does_not_hold_cpu() {
        let memory = Arc::new(budget::RenderBudget::new(budget::BYTES_PER_PIXEL));
        let held = memory.try_reserve(budget::raster_bytes(1, 1, 1)).unwrap();
        let slots = Arc::new(Semaphore::new(24));
        let waiting = Arc::new(Semaphore::new(1));
        let task = tokio::spawn(RenderJob::acquire_raster_on(
            slots.clone(),
            waiting.clone(),
            Duration::from_secs(2),
            memory.clone(),
            1,
            1,
        ));
        wait_until_queued(&waiting, 0).await;
        assert_eq!(slots.available_permits(), 24);
        assert!(matches!(
            RenderJob::acquire_raster_on(
                slots.clone(),
                waiting.clone(),
                Duration::from_secs(2),
                memory.clone(),
                1,
                1,
            )
            .await,
            Err(ExecutionError::Busy)
        ));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(waiting.available_permits(), 1);
        assert_eq!(memory.available(), 0);
        drop(held);
        assert_eq!(memory.available(), memory.capacity());
    }

    #[tokio::test]
    async fn timeline_burst_waits_for_memory_and_all_frames_complete() {
        // Production regression: 24 CPU slots but only six full-size frames
        // fit in output memory. Previously the other seven failed immediately.
        let memory = Arc::new(budget::RenderBudget::new(6 * budget::BYTES_PER_PIXEL));
        let slots = Arc::new(Semaphore::new(24));
        let waiting = Arc::new(Semaphore::new(72));
        let mut initial = Vec::new();
        for _ in 0..6 {
            initial.push(
                RenderJob::acquire_raster_on(
                    slots.clone(),
                    waiting.clone(),
                    Duration::from_secs(2),
                    memory.clone(),
                    1,
                    1,
                )
                .await
                .unwrap(),
            );
        }
        let mut tasks = Vec::new();
        for _ in 0..7 {
            let (slots, waiting, memory) = (slots.clone(), waiting.clone(), memory.clone());
            tasks.push(tokio::spawn(async move {
                let (job, reservation) = RenderJob::acquire_raster_on(
                    slots,
                    waiting,
                    Duration::from_secs(2),
                    memory,
                    1,
                    1,
                )
                .await
                .unwrap();
                job.run(move || {
                    let _reservation = reservation;
                    1
                })
                .await
                .unwrap()
            }));
        }
        wait_until_queued(&waiting, 65).await;
        for (job, reservation) in initial {
            assert_eq!(
                job.run(move || {
                    let _reservation = reservation;
                    1
                })
                .await
                .unwrap(),
                1
            );
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), 1);
        }
        assert_eq!(memory.available(), memory.capacity());
        assert_eq!(memory.rejected(), 0);
        assert_eq!(slots.available_permits(), 24);
        assert_eq!(waiting.available_permits(), 72);
    }

    /// #1311: a render queued for memory when the budget shrinks below
    /// its charge is shed at once as oversize, its queue place released,
    /// instead of waiting out its deadline.
    #[tokio::test]
    async fn a_render_budget_shrink_sheds_a_queued_render_that_cannot_fit() {
        let memory = Arc::new(budget::RenderBudget::new(4 * budget::BYTES_PER_PIXEL));
        let slots = Arc::new(Semaphore::new(1));
        let waiting = Arc::new(Semaphore::new(1));
        let held = memory.try_reserve(budget::raster_bytes(4, 1, 1)).unwrap();
        let queued = tokio::spawn(RenderJob::acquire_raster_on(
            slots.clone(),
            waiting.clone(),
            Duration::from_secs(30),
            memory.clone(),
            2,
            1,
        ));
        while waiting.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        memory.resize(budget::BYTES_PER_PIXEL);
        let shed = tokio::time::timeout(Duration::from_secs(10), queued)
            .await
            .expect("shed at once, not at its deadline")
            .unwrap();
        assert!(matches!(shed, Err(ExecutionError::Busy)));
        assert_eq!(
            (memory.rejected_oversize(), memory.rejected_deadline()),
            (1, 0)
        );
        assert_eq!(waiting.available_permits(), 1);
        drop(held);
    }

    #[tokio::test]
    async fn impossible_requests_and_memory_deadlines_release_admission() {
        let memory = Arc::new(budget::RenderBudget::new(budget::BYTES_PER_PIXEL));
        let slots = Arc::new(Semaphore::new(1));
        let waiting = Arc::new(Semaphore::new(1));
        assert!(matches!(
            RenderJob::acquire_raster_on(
                slots.clone(),
                waiting.clone(),
                Duration::from_secs(2),
                memory.clone(),
                2,
                1,
            )
            .await,
            Err(ExecutionError::Busy)
        ));
        assert_eq!(waiting.available_permits(), 1);
        // Shed at once, never queued: attributed apart from deadline expiries.
        assert_eq!(
            (memory.rejected_oversize(), memory.rejected_deadline()),
            (1, 0)
        );
        let held = memory.try_reserve(budget::raster_bytes(1, 1, 1)).unwrap();
        assert!(matches!(
            RenderJob::acquire_raster_on(
                slots.clone(),
                waiting.clone(),
                Duration::from_millis(10),
                memory.clone(),
                1,
                1,
            )
            .await,
            Err(ExecutionError::Timeout)
        ));
        assert_eq!(
            (memory.rejected_oversize(), memory.rejected_deadline()),
            (1, 1)
        );
        assert_eq!(memory.rejected(), 2);
        assert_eq!(waiting.available_permits(), 1);
        assert_eq!(slots.available_permits(), 1);
        drop(held);
        // A canceled CPU waiter must also release memory already reserved.
        let cpu = slots.clone().acquire_owned().await.unwrap();
        let task = tokio::spawn(RenderJob::acquire_raster_on(
            slots.clone(),
            waiting.clone(),
            Duration::from_secs(2),
            memory.clone(),
            1,
            1,
        ));
        wait_until_queued(&waiting, 0).await;
        assert_eq!(memory.available(), 0);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(memory.available(), memory.capacity());
        drop(cpu);
    }

    #[test]
    fn deadline_expiries_are_counted_once_by_stage() {
        const CHILD: &str = "MC_TEST_RENDER_DEADLINE_COUNTER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::deadline_expiries_are_counted_once_by_stage",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        // Process isolation makes the cumulative counter assertion independent
        // of timeout tests running concurrently elsewhere in this test binary.
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            // Expired waiting for a slot: the queue stage.
            assert!(matches!(
                RenderJob::acquire_on(
                    Arc::new(Semaphore::new(0)),
                    Arc::new(Semaphore::new(1)),
                    Duration::from_millis(10),
                )
                .await,
                Err(ExecutionError::Timeout)
            ));
            assert_eq!(
                (metrics().timed_out_queue, metrics().timed_out_render),
                (1, 0)
            );
            // Admitted, then expired before dispatch: the render stage.
            let before = metrics().timed_out_render;
            for completed in 1..=20 {
                let job = RenderJob::acquire_on(
                    Arc::new(Semaphore::new(1)),
                    Arc::new(Semaphore::new(0)),
                    Duration::ZERO,
                )
                .await
                .unwrap();
                assert!(matches!(
                    job.run(|| panic!("expired work ran")).await,
                    Err(ExecutionError::Timeout)
                ));
                assert_eq!(metrics().timed_out_render, before + completed);
            }
            assert_eq!(metrics().timed_out_queue, 1);
        });
    }

    #[test]
    fn render_phases_record_only_the_phases_that_ran() {
        let mut phases = RenderPhases::default();
        assert_eq!(phases.iter().count(), 0, "a hit runs no phase");
        phases.add(RenderPhase::Encode, Duration::from_millis(2));
        phases.add(RenderPhase::Queue, Duration::from_millis(1));
        phases.add(RenderPhase::Engine, Duration::ZERO);
        // Several layers add to one phase.
        phases.add(RenderPhase::Encode, Duration::from_millis(3));
        let recorded: Vec<_> = phases.iter().map(|(phase, _)| phase.as_str()).collect();
        assert_eq!(recorded, ["queue", "engine", "encode"]);
        assert_eq!(phases.get(RenderPhase::Assemble), None);
        assert_eq!(
            phases.get(RenderPhase::Encode),
            Some(Duration::from_millis(5))
        );
        let timing = RenderTiming::since("radar", RenderOutcome::Cold, Instant::now());
        assert_eq!(timing.phases, RenderPhases::default());
        assert_eq!(timing.with_phases(phases).phases, phases);
    }

    /// The phase and size labels come from fixed lists, and every image size
    /// the APIs admit has a class.
    #[test]
    fn image_labels_are_bounded() {
        let names = RenderPhase::ALL.map(RenderPhase::as_str);
        assert_eq!(
            names,
            ["queue", "engine", "colorize", "assemble", "palette", "encode"]
        );
        let class = |width, height| {
            RenderedImage {
                format: "png8",
                width,
                height,
            }
            .size_class()
        };
        for (width, height, expected) in [
            (0, 0, "0-0.3"),
            (512, 512, "0-0.3"),
            (300_001, 1, "0.3-1"),
            (1000, 1000, "0.3-1"),
            (1920, 1080, "1-2.5"),
            (2500, 2000, "2.5-5"),
            (3640, 1650, "5+"),
            (u32::MAX, u32::MAX, "5+"),
        ] {
            assert_eq!(class(width, height), expected, "{width}x{height}");
            assert!(RenderedImage::SIZE_CLASSES.contains(&expected));
        }
    }

    #[test]
    fn an_image_and_its_view_tiles_are_recorded_with_the_phases() {
        let mut phases = RenderPhases::default();
        let image = RenderedImage {
            format: "jpeg",
            width: 8,
            height: 8,
        };
        phases.add_image(image, None, Duration::from_millis(2));
        assert_eq!(phases.image, Some(image));
        assert_eq!(phases.get(RenderPhase::Palette), None);
        phases.add_image(image, Some(Duration::ZERO), Duration::from_millis(1));
        assert_eq!(phases.get(RenderPhase::Palette), Some(Duration::ZERO));
        assert_eq!(phases.view_tiles, None);
        let tiles = ViewTiles {
            cached: 3,
            colorized: 2,
            empty: 1,
        };
        phases.add_view_tiles(tiles);
        phases.add_view_tiles(tiles);
        assert_eq!(
            phases.view_tiles.unwrap().by_source(),
            [("cached", 6), ("colorized", 4), ("empty", 2)]
        );
    }

    /// Re-runs `test` alone in a child process and returns `true` in the
    /// parent: the slot count is process-global and fixed by its first read.
    fn ran_in_child(test: &str) -> bool {
        const CHILD: &str = "MC_TEST_RENDER_CONCURRENCY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .env_remove("MC_RENDER_QUEUE_CAPACITY")
            .status()
            .unwrap();
        assert!(status.success(), "{test} failed in its child process");
        true
    }

    #[test]
    fn configured_render_concurrency_sizes_slots_and_queue() {
        if ran_in_child("tests::configured_render_concurrency_sizes_slots_and_queue") {
            return;
        }
        assert_eq!(set_render_concurrency(3), Ok(()));
        assert_eq!(
            set_render_concurrency(3),
            Ok(()),
            "same value is idempotent"
        );
        assert_eq!(render_concurrency(), 3);
        assert_eq!(RENDER_SLOTS.available_permits(), 3);
        assert_eq!(metrics().capacity, 9, "queue defaults to 3x the slots");
        assert_eq!(set_render_concurrency(4), Err(3));
        assert_eq!(RENDER_SLOTS.available_permits(), 3);
    }

    #[test]
    fn render_concurrency_is_fixed_by_its_first_read() {
        if ran_in_child("tests::render_concurrency_is_fixed_by_its_first_read") {
            return;
        }
        let default = default_render_concurrency();
        assert_eq!(RENDER_SLOTS.available_permits(), default);
        assert_eq!(set_render_concurrency(default + 1), Err(default));
        assert_eq!(render_concurrency(), default);
    }

    /// GetFeatureInfo's deadline is `MC_FEATURE_INFO_TIMEOUT_MS`, 10 s by
    /// default, apart from the render deadline (#1103). Both are fixed by
    /// their first read, so each case runs in a child process of its own.
    #[test]
    fn feature_info_has_a_deadline_of_its_own() {
        const TEST: &str = "tests::feature_info_has_a_deadline_of_its_own";
        const CHILD: &str = "MC_TEST_FEATURE_INFO_DEADLINE_CHILD";
        let Some(case) = std::env::var_os(CHILD) else {
            for (case, render, feature_info) in
                [("default", None, None), ("set", Some("50"), Some("700"))]
            {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", TEST, "--nocapture"])
                    .env(CHILD, case);
                for (name, value) in [
                    ("MC_RENDER_TIMEOUT_MS", render),
                    ("MC_FEATURE_INFO_TIMEOUT_MS", feature_info),
                ] {
                    match value {
                        Some(value) => child.env(name, value),
                        None => child.env_remove(name),
                    };
                }
                assert!(child.status().unwrap().success(), "{TEST} {case}");
            }
            return;
        };
        let (render, feature_info) = if case == "default" {
            (3_000, 10_000)
        } else {
            (50, 700)
        };
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let slots = Arc::new(Semaphore::new(2));
            let start = Instant::now();
            for (job, millis) in [
                (RenderJob::acquire(slots.clone()).await.unwrap(), render),
                (
                    RenderJob::acquire_feature_info(slots.clone())
                        .await
                        .unwrap(),
                    feature_info,
                ),
            ] {
                let timeout = Duration::from_millis(millis);
                let budget = job.deadline - start;
                assert!(
                    timeout <= budget && budget < timeout + Duration::from_secs(1),
                    "{budget:?} for a {timeout:?} deadline"
                );
            }
        });
    }

    /// #1610: 3D content waiters hold no place in the raster render queue,
    /// and a full 3D queue sheds into its own counter. In a child process:
    /// both queues are process-wide.
    #[test]
    fn volume_waiters_use_a_queue_of_their_own() {
        if ran_in_child("tests::volume_waiters_use_a_queue_of_their_own") {
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let slots = Arc::new(Semaphore::new(0));
            let capacity = volume_queue_metrics().capacity;
            assert!(capacity >= 24);
            let waiters: Vec<_> = (0..capacity)
                .map(|_| tokio::spawn(RenderJob::acquire_volume(slots.clone())))
                .collect();
            tokio::time::timeout(Duration::from_secs(10), async {
                while volume_queue_metrics().queued < capacity {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("every waiter is in the volume queue");
            assert_eq!(metrics().queued, 0, "none in the raster queue");
            assert!(matches!(
                RenderJob::acquire_volume(slots.clone()).await,
                Err(ExecutionError::Busy)
            ));
            assert_eq!(volume_queue_metrics().rejected, 1);
            assert_eq!(metrics().rejected, 0);
            for waiter in &waiters {
                waiter.abort();
            }
            for waiter in waiters {
                assert!(waiter.await.unwrap_err().is_cancelled());
            }
            assert_eq!(volume_queue_metrics().queued, 0);
        });
    }

    #[tokio::test]
    async fn queue_overflow_sheds_immediately_and_disconnect_releases_waiter() {
        let slots = Arc::new(Semaphore::new(1));
        let held = slots.clone().acquire_owned().await.unwrap();
        let waiting = Arc::new(Semaphore::new(1));
        let task = tokio::spawn(RenderJob::acquire_on(
            slots.clone(),
            waiting.clone(),
            Duration::from_secs(5),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while waiting.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let result =
            RenderJob::acquire_on(slots.clone(), waiting.clone(), Duration::from_secs(5)).await;
        assert!(matches!(result, Err(ExecutionError::Busy)));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(waiting.available_permits(), 1);
        drop(held);
        let job = RenderJob::acquire_on(
            slots.clone(),
            Arc::new(Semaphore::new(0)),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(job.run(|| 42).await.unwrap(), 42);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn timeout_keeps_running_worker_permit_until_completion() {
        let slots = Arc::new(Semaphore::new(1));
        let memory = Arc::new(budget::RenderBudget::new(budget::BYTES_PER_PIXEL));
        let (job, reservation) = RenderJob::acquire_raster_on(
            slots.clone(),
            Arc::new(Semaphore::new(0)),
            Duration::from_millis(100),
            memory.clone(),
            1,
            1,
        )
        .await
        .unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(job.run(move || {
            let _reservation = reservation;
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(ds_core::deadline::check().is_err());
        }));
        started_rx.await.unwrap();
        assert!(matches!(task.await.unwrap(), Err(ExecutionError::Timeout)));
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(memory.available(), 0);
        release.send(()).unwrap();
        let _released = tokio::time::timeout(Duration::from_secs(2), slots.acquire())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(memory.available(), memory.capacity());
    }

    /// #1155: a job waiting for another job's work stands aside from its
    /// slot, so that work can run in it, then takes a slot again. Holding
    /// it, the one slot would leave the other job queued until the
    /// deadline. While it waits it counts as queued.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_waits_for_another_without_its_slot() {
        let slots = Arc::new(Semaphore::new(1));
        let waiting = Arc::new(Semaphore::new(2));
        let timeout = Duration::from_secs(2);
        let first = RenderJob::acquire_on(slots.clone(), waiting.clone(), timeout)
            .await
            .unwrap();
        let (built, wait) = std::sync::mpsc::channel();
        let first = tokio::spawn(first.run(move || {
            let value = wait_without_slot(|| wait.recv().unwrap());
            (value, ds_core::deadline::check())
        }));
        let second = RenderJob::acquire_on(slots.clone(), waiting.clone(), timeout)
            .await
            .unwrap();
        let queued = waiting.clone();
        let queued_while_building = second
            .run(move || {
                built.send(7).unwrap();
                queued.available_permits()
            })
            .await
            .unwrap();
        assert_eq!(queued_while_building, 1, "the waiting job counts as queued");
        let (value, deadline) = first.await.unwrap().unwrap();
        assert_eq!(value.unwrap(), 7);
        assert!(deadline.is_ok(), "the job keeps its deadline");
        assert_eq!(
            slots.available_permits(),
            1,
            "the slot taken again is freed"
        );
        assert_eq!(waiting.available_permits(), 2);
    }

    /// #1155: a job that cannot take a slot again by its deadline fails
    /// with the deadline, and releases the queue place it waited in. Here
    /// the wait itself takes the freed slot and keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn retaking_a_slot_ends_at_the_deadline() {
        let slots = Arc::new(Semaphore::new(1));
        let waiting = Arc::new(Semaphore::new(1));
        let timeout = Duration::from_millis(300);
        let job = RenderJob::acquire_on(slots.clone(), waiting.clone(), timeout)
            .await
            .unwrap();
        let taken = slots.clone();
        let (sent, result) = std::sync::mpsc::channel();
        let started = Instant::now();
        let outcome = job
            .run(move || {
                let result = wait_without_slot(|| taken.try_acquire_owned().expect("a free slot"));
                sent.send(result.map(drop)).unwrap();
            })
            .await;
        // The job ends past its deadline, which the join reports.
        assert!(matches!(outcome, Err(ExecutionError::Timeout)));
        let result = result.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(started.elapsed() >= timeout);
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(waiting.available_permits(), 1);
    }

    /// #1155: with the queue full a job keeps its slot while it waits and is
    /// never shed; outside a job the wait just runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_keeps_its_slot_when_the_queue_is_full() {
        let slots = Arc::new(Semaphore::new(1));
        let job = RenderJob::acquire_on(
            slots.clone(),
            Arc::new(Semaphore::new(0)),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let held = slots.clone();
        let free_while_waiting = job
            .run(move || wait_without_slot(|| held.available_permits()))
            .await
            .unwrap();
        assert_eq!(free_while_waiting.unwrap(), 0);
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(wait_without_slot(|| 5).unwrap(), 5);
    }

    /// A query runs on the query runtime, never on the caller's. On a
    /// current-thread caller, `block_in_place` would panic, and a task the
    /// work spawns on `Handle::current()`, as GRIB's field jobs do, would
    /// land on the caller (#1064).
    #[tokio::test(flavor = "current_thread")]
    async fn run_query_runs_engine_work_on_the_query_runtime() {
        let job = RenderJob::acquire_on(
            Arc::new(Semaphore::new(1)),
            Arc::new(Semaphore::new(0)),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let thread_name = || std::thread::current().name().map(str::to_owned);
        let (runtime, ran_on, spawned_on, deadline) = job
            .run_query(move || {
                let handle = tokio::runtime::Handle::current();
                let spawned_on = tokio::task::block_in_place(|| {
                    handle.block_on(
                        handle.spawn(async move { tokio::task::block_in_place(thread_name) }),
                    )
                })
                .unwrap();
                (
                    handle.id(),
                    thread_name(),
                    spawned_on,
                    ds_core::deadline::current(),
                )
            })
            .await
            .unwrap();
        assert_eq!(runtime, query_runtime().id());
        assert_ne!(runtime, tokio::runtime::Handle::current().id());
        assert_eq!(ran_on.as_deref(), Some(QUERY_THREAD_NAME));
        assert_eq!(spawned_on.as_deref(), Some(QUERY_THREAD_NAME));
        assert!(deadline.is_some(), "the work runs under the deadline");

        let expired = RenderJob::acquire_on(
            Arc::new(Semaphore::new(1)),
            Arc::new(Semaphore::new(0)),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(matches!(
            expired
                .run_query(|| panic!("expired work must not start"))
                .await,
            Err(ExecutionError::Timeout)
        ));
    }

    #[tokio::test]
    async fn queue_time_consumes_the_same_deadline_and_never_dispatches_expired_work() {
        let slots = Arc::new(Semaphore::new(0));
        let waiting = Arc::new(Semaphore::new(1));
        assert!(matches!(
            RenderJob::acquire_on(slots, waiting.clone(), Duration::from_millis(10)).await,
            Err(ExecutionError::Timeout)
        ));
        assert_eq!(waiting.available_permits(), 1);
        let job = RenderJob::acquire_on(Arc::new(Semaphore::new(1)), waiting, Duration::ZERO)
            .await
            .unwrap();
        assert!(matches!(
            job.run(|| panic!("expired work must not start")).await,
            Err(ExecutionError::Timeout)
        ));
    }
}
