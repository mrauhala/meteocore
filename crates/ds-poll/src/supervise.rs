//! Restarting a poll loop that panicked.

use std::any::Any;
use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::Shutdown;

/// The wait before the first restart; each further panic in a row doubles
/// it, up to [`BACKOFF_CAP`].
const BACKOFF_BASE: Duration = Duration::from_secs(5);
const BACKOFF_CAP: Duration = Duration::from_secs(300);

/// What a restarted loop must outlive, on top of two poll intervals, for
/// its panics to count as over: time for the poll itself, a slow scan of a
/// remote source included.
const STABLE_MARGIN: Duration = Duration::from_secs(600);

/// The longest panic message logged, in characters.
const MAX_MESSAGE_CHARS: usize = 500;

/// An engine's background poll loop, as [`supervise`] runs it.
pub trait PollLoop: Send + Sync + 'static {
    /// The collection the loop polls for, for the log and the metric.
    fn collection_id(&self) -> &str;

    /// The handle that stops the loop, which also counts its panics.
    fn lifecycle(&self) -> &Shutdown;

    /// The time between two polls.
    fn poll_interval(&self) -> Duration;

    /// The loop itself, until [`Self::lifecycle`] fires. Called again after
    /// a panic, on the state the panic left: a lock held over code that can
    /// panic must recover from poisoning, and a poll must not record work
    /// as done before it is published.
    fn run_poll_loop(&self) -> impl Future<Output = ()> + Send;
}

/// Run `engine`'s poll loop until it shuts down, starting it again after a
/// panic: at ERROR with the collection and the panic's message, after a
/// backoff that doubles with each panic in a row up to five minutes.
/// `on_panic` gets the collection id of each, for a metric. Spawn it on the
/// background poll runtime.
///
/// A file that always panics panics again on each restart; the backoff
/// bounds that, and [`Shutdown::consecutive_panics`] stays above 0
/// meanwhile, until a restarted loop has run for two poll intervals and ten
/// minutes.
pub async fn supervise<E: PollLoop>(engine: Arc<E>, on_panic: impl Fn(&str) + Send) {
    let lifecycle = engine.lifecycle();
    let id = engine.collection_id();
    let stable = engine
        .poll_interval()
        .saturating_mul(2)
        .saturating_add(STABLE_MARGIN);
    loop {
        let outcome = {
            let mut run = pin!(catch_panic(engine.run_poll_loop()));
            tokio::select! {
                biased;
                outcome = &mut run => outcome,
                _ = tokio::time::sleep(stable), if lifecycle.consecutive_panics() > 0 => {
                    lifecycle.panics.store(0, Ordering::Relaxed);
                    tracing::info!("[{id}] poll loop runs again after its panics");
                    run.await
                }
            }
        };
        let Err(message) = outcome else {
            return;
        };
        let panics = lifecycle.panics.fetch_add(1, Ordering::Relaxed) + 1;
        on_panic(id);
        if lifecycle.is_shutdown() {
            tracing::error!("[{id}] poll loop panicked while shutting down: {message}");
            return;
        }
        let delay = backoff(panics);
        tracing::error!(
            "[{id}] poll loop panicked, {panics} time(s) in a row: {message}. Serving the data \
             already loaded; polling again in {}s",
            delay.as_secs()
        );
        if !lifecycle.sleep(delay).await {
            return;
        }
    }
}

/// The wait after the `panics`th panic in a row.
fn backoff(panics: u32) -> Duration {
    let doublings = panics.saturating_sub(1).min(16);
    BACKOFF_BASE.saturating_mul(1 << doublings).min(BACKOFF_CAP)
}

/// `future`, or the message of the panic that ended it.
///
/// This needs `panic = "unwind"`, the default, which every profile of the
/// workspace's `Cargo.toml` keeps: under `panic = "abort"` a panic ends the
/// process and nothing here runs. The test below fails to finish then.
async fn catch_panic(future: impl Future<Output = ()>) -> Result<(), String> {
    let mut future = pin!(future);
    poll_fn(|cx| {
        // Unwind safe: a future that panicked is never polled again, and
        // what the engine shares with it is `PollLoop::run_poll_loop`'s
        // contract.
        match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(polled) => polled.map(Ok),
            Err(payload) => std::task::Poll::Ready(Err(message(payload.as_ref()))),
        }
    })
    .await
}

/// A panic's message, cut to [`MAX_MESSAGE_CHARS`]. A payload that is no
/// string is not printed.
fn message(payload: &(dyn Any + Send)) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    text.chars().take(MAX_MESSAGE_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FirstTick;
    use std::sync::atomic::AtomicU32;
    use std::sync::Mutex;
    use tokio::time::Instant;

    const INTERVAL: Duration = Duration::from_secs(60);

    /// An engine whose first `panicking` polls panic.
    struct Fake {
        shutdown: Shutdown,
        panicking: u32,
        polls: Mutex<Vec<Instant>>,
        counted: AtomicU32,
    }

    impl Fake {
        fn new(panicking: u32) -> Arc<Self> {
            Arc::new(Self {
                shutdown: Shutdown::new(),
                panicking,
                polls: Mutex::default(),
                counted: AtomicU32::new(0),
            })
        }

        fn polls(&self) -> Vec<Instant> {
            self.polls.lock().unwrap().clone()
        }

        fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
            let counting = self.clone();
            tokio::spawn(supervise(self.clone(), move |id| {
                assert_eq!(id, "fake");
                counting.counted.fetch_add(1, Ordering::Relaxed);
            }))
        }
    }

    impl PollLoop for Fake {
        fn collection_id(&self) -> &str {
            "fake"
        }
        fn lifecycle(&self) -> &Shutdown {
            &self.shutdown
        }
        fn poll_interval(&self) -> Duration {
            INTERVAL
        }
        async fn run_poll_loop(&self) {
            let mut ticker = self.shutdown.ticker(INTERVAL, FirstTick::Immediate);
            while ticker.tick().await {
                let polls = {
                    let mut polls = self.polls.lock().unwrap();
                    polls.push(Instant::now());
                    polls.len()
                };
                if polls as u32 <= self.panicking {
                    panic!("malformed file {polls}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_poll_that_panics_once_is_polled_again() {
        let engine = Fake::new(1);
        let start = Instant::now();
        let task = engine.spawn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(engine.polls().len(), 1);
        assert_eq!(engine.shutdown.consecutive_panics(), 1);

        tokio::time::sleep(Duration::from_secs(70)).await;
        let polls: Vec<u64> = engine
            .polls()
            .iter()
            .map(|at| (*at - start).as_secs())
            .collect();
        assert_eq!(polls, [0, 5, 65], "restarted, then at the interval");
        assert_eq!(engine.shutdown.consecutive_panics(), 1, "not yet stable");

        tokio::time::sleep(INTERVAL * 2 + STABLE_MARGIN).await;
        assert_eq!(engine.shutdown.consecutive_panics(), 0);
        assert_eq!(engine.counted.load(Ordering::Relaxed), 1);
        engine.shutdown.shutdown();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_panics_back_off_to_the_cap() {
        let engine = Fake::new(u32::MAX);
        let task = engine.spawn();
        tokio::time::sleep(Duration::from_secs(1500)).await;
        let polls = engine.polls();
        let waits: Vec<u64> = polls.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
        assert_eq!(engine.shutdown.consecutive_panics(), polls.len() as u32);
        assert_eq!(engine.counted.load(Ordering::Relaxed), polls.len() as u32);
        engine.shutdown.shutdown();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_the_backoff_ends_the_supervisor() {
        let engine = Fake::new(u32::MAX);
        let task = engine.spawn();
        tokio::time::sleep(Duration::from_secs(400)).await;
        let polls = engine.polls().len();
        let fired = Instant::now();
        engine.shutdown.shutdown();
        task.await.unwrap();
        assert_eq!(fired.elapsed(), Duration::ZERO);
        assert_eq!(engine.polls().len(), polls, "no poll on the way out");
    }

    #[test]
    fn the_message_is_the_panics_and_bounded() {
        assert_eq!(message(&"plain"), "plain");
        assert_eq!(message(&String::from("formatted 1")), "formatted 1");
        assert_eq!(message(&42_u8), "no message");
        assert_eq!(
            message(&"å".repeat(2000)).chars().count(),
            MAX_MESSAGE_CHARS
        );
    }

    #[test]
    fn a_dropped_guard_fires_its_shutdown() {
        let shutdown = Arc::new(Shutdown::new());
        drop(crate::ShutdownOnDrop(shutdown.clone()));
        assert!(shutdown.is_shutdown());
    }
}
