//! The time a background read waits to be sent, kept apart from its fetch
//! budget.
//!
//! A host cut to one request, paced and paused, makes a poll's reads wait:
//! for their place in the background share, for a request permit, for a
//! `Retry-After` and for their turn. Counted against the 30 s of a HEAD,
//! that wait used it up, and every read of a poll timed out without having
//! been sent. So the budget of a background read starts when its first
//! request is sent, and the wait before it has its own limit,
//! [`QUEUE_LIMIT`]. From then on the clock runs on: the wait of a refused
//! request's retry is part of the budget, or a host that refuses everything
//! would hold a poll for each of its reads' ten retries.
//!
//! A read a request waits on, and one under a request deadline, has one
//! limit from the moment it is asked for, as it always had.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::Duration;

use tokio::time::Instant;

/// How long a background read waits to be sent. Sixteen HEADs at once, a
/// template probe's, take 32 s of turns at the longest pace, and a
/// `Retry-After` holds them for up to [`super::MAX_RETRY_AFTER`] before.
pub(crate) const QUEUE_LIMIT: Duration = Duration::from_secs(120);

tokio::task_local! {
    /// When the first request of the operation in progress was sent.
    static SENT: Arc<OnceLock<Instant>>;
}

/// The operation in progress sends a request now.
pub(super) fn sent() {
    let _ = SENT.try_with(|sent| sent.get_or_init(Instant::now).to_owned());
}

/// Which limit an operation ran into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expired {
    /// Its budget.
    Budget,
    /// [`QUEUE_LIMIT`]: none of its requests was sent.
    Unsent,
}

/// `operation`, limited to `budget` from its first request on, and to
/// [`QUEUE_LIMIT`] before it. The operation must run in this task, as every
/// read of a store does: the send is noted while it is polled.
pub(crate) async fn from_first_send<F: Future>(
    budget: Duration,
    operation: F,
) -> Result<F::Output, Expired> {
    let sent = Arc::new(OnceLock::new());
    let operation = SENT.scope(sent.clone(), operation);
    let end = tokio::time::sleep(QUEUE_LIMIT);
    tokio::pin!(operation, end);
    let mut started = false;
    std::future::poll_fn(|cx| {
        if let Poll::Ready(output) = operation.as_mut().poll(cx) {
            return Poll::Ready(Ok(output));
        }
        if let (false, Some(at)) = (started, sent.get()) {
            started = true;
            end.as_mut().reset(*at + budget);
        }
        end.as_mut().poll(cx).map(|()| {
            Err(match started {
                true => Expired::Budget,
                false => Expired::Unsent,
            })
        })
    })
    .await
}
