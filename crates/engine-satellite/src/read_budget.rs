//! Shared admission for the scans being downloaded and decoded (#1614),
//! separate from the scan and block caches, which hold what stays.
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

pub(crate) use ds_executor::budget::{ByteBudget as Budget, BytePermit as Permit};

/// Scan-read budget in bytes, `MC_SATELLITE_READ_MEMORY_MB` (default 1024
/// MiB), shared by every satellite collection. Charged per scan before its
/// first file is fetched, from the listed size ([`scan_bytes`]), until the
/// scan is decoded. A request's download of an evicted scan that does not
/// fit fails at once with `ResourceExhausted`: HTTP 503 in every API. The
/// poll's downloads take the background half ([`background`]).
pub(crate) static BUDGET: LazyLock<Arc<Budget>> = LazyLock::new(|| {
    let (bytes, source) = ds_cache::plan::env_bytes("MC_SATELLITE_READ_MEMORY_MB", 1024);
    let budget = Arc::new(Budget::new(bytes));
    budget.register(
        "satellite_read",
        ds_cache::plan::Scope::Engine("satellite"),
        source,
    );
    budget
});

/// (reserved bytes, capacity bytes, rejected admissions).
pub fn metrics() -> (u64, u64, u64) {
    BUDGET.metrics()
}

/// The transient peak of reading a scan whose files are listed at `files`
/// bytes together: each file as it arrives and the copy the reader keeps.
/// The first is gone before the decode, whose overview and one row of
/// blocks fit in its place. `grid` is what recognising the grid inflates
/// besides ([`crate::mercator::GMGSI_ARRAY_BYTES`]).
pub(crate) fn scan_bytes(files: u64, grid: u64) -> u64 {
    files.saturating_mul(2).saturating_add(grid)
}

/// How long the poll waits for room before it leaves a new scan to the next
/// poll: other collections' ingests hold the background half for the
/// seconds a download takes.
const BUSY_WAIT: Duration = Duration::from_secs(10);
const BUSY_RETRY: Duration = Duration::from_millis(50);

/// Room for a download of the poll's, in the half of `budget` background
/// work may hold; `None` when requests or other polls hold it. A scan
/// larger than that half takes all of it: refused for its size it would
/// never be served, so on a small budget the polls read one at a time.
pub(crate) fn background(budget: &Arc<Budget>, bytes: u64) -> Option<Permit> {
    budget.try_reserve_background(bytes.min(budget.background_limit()))
}

/// [`background`], waiting up to [`BUSY_WAIT`] for room. Called from a poll
/// loop's worker, which `block_in_place` hands over while it waits: the
/// downloads that hold the room are driven by the same runtime.
pub(crate) fn background_wait(budget: &Arc<Budget>, bytes: u64) -> Option<Permit> {
    if let Some(permit) = background(budget, bytes) {
        return Some(permit);
    }
    let wait = || {
        let until = Instant::now() + BUSY_WAIT;
        loop {
            std::thread::sleep(BUSY_RETRY);
            if let Some(permit) = background(budget, bytes) {
                return Some(permit);
            }
            if Instant::now() >= until {
                return None;
            }
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(wait)
        }
        _ => wait(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The poll never takes the half kept for requests, and a scan larger
    /// than its own half is read alone, never refused for good.
    #[test]
    fn the_poll_reads_within_the_background_half() {
        let budget = Arc::new(Budget::new(100));
        let one = background(&budget, 30).unwrap();
        assert!(background(&budget, 30).is_none(), "past half");
        drop(one);
        let large = background(&budget, 500).expect("alone");
        assert_eq!(large.bytes(), 50);
        assert!(background(&budget, 1).is_none());
        assert!(budget.reserve(50).is_ok(), "the requests' half");
        assert_eq!(budget.metrics().2, 0, "the poll's refusals are not counted");
    }

    /// A poll finding the half taken waits for it rather than leave the
    /// scan to the next poll.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_poll_waits_for_room() {
        let budget = Arc::new(Budget::new(100));
        let held = background(&budget, 50).unwrap();
        // On the one worker, which the wait must hand over for this to run.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held);
        });
        let waiting = budget.clone();
        let permit = tokio::spawn(async move { background_wait(&waiting, 50) })
            .await
            .unwrap();
        assert!(permit.is_some());
    }
}
