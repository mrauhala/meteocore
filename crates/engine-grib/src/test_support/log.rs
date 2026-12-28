//! Log capture that keeps its lines whatever other tests do meanwhile.

use std::sync::{Arc, Mutex, Once};
use tracing::level_filters::LevelFilter;

/// Installs a global subscriber that enables nothing, once.
///
/// tracing decides whether an event is wanted once per callsite, when a
/// thread first reaches it. While the process has one subscriber it asks
/// only that thread's default, so a test with none reaching a callsite first
/// during a capture on another thread turns the callsite off for the
/// capture. With two it asks them all. This subscriber is that second one
/// for good, and its `OFF` hint keeps every callsite unreached until the
/// first capture's subscriber is in place (as `ds-storage`'s `JsonLog`,
/// #1414).
fn install_second_subscriber() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(LevelFilter::OFF)
                .finish(),
        )
        .expect("nothing else sets a global subscriber in these tests");
    });
}

/// Runs `run` with `subscriber` as this thread's default. Every test that
/// asserts on what is logged goes through here or [`capture`], never a bare
/// `with_default`: one alone would be the process's only subscriber.
pub fn with_subscriber<T>(
    subscriber: impl tracing::Subscriber + Send + Sync + 'static,
    run: impl FnOnce() -> T,
) -> T {
    install_second_subscriber();
    tracing::subscriber::with_default(subscriber, run)
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The result of `run`, and the lines this thread logs in it at `level` and
/// above, as JSON.
pub fn capture<T>(level: tracing::Level, run: impl FnOnce() -> T) -> (T, Vec<serde_json::Value>) {
    let log = LogBuffer::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .without_time()
        .with_max_level(level)
        .with_writer(move || writer.clone())
        .finish();
    let result = with_subscriber(subscriber, run);
    let bytes = log.0.lock().unwrap();
    let lines = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (result, lines)
}

/// A callsite another thread, with no subscriber, reaches first during a
/// capture is still captured.
#[test]
fn a_callsite_another_thread_reaches_first_is_captured() {
    fn log() {
        tracing::info!("reached");
    }
    let ((), lines) = capture(tracing::Level::INFO, || {
        std::thread::spawn(log).join().unwrap();
        log();
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["message"], "reached");
}
