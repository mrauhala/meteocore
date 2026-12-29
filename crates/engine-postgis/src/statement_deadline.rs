//! Statements end at the request deadline (#1500).
//!
//! An EDR query, a Features page of events and a WMS GetFeatureInfo pick
//! run on the shared query runtime under the request's absolute deadline,
//! [`ds_core::deadline::current`]. [`Checkouts::block_on`] runs an engine
//! call's statements on that thread (`block_in_place` over its runtime) and
//! races them against the deadline. Past it, the call answers
//! [`DataServerError::DeadlineExceeded`], logged once at WARN with the SQL
//! templates of the statements it stopped (never their binds), and the
//! database is told to stop them too. Before, only the role's
//! `statement_timeout` ended them, and the worker waited for it.
//!
//! A cancel request names a backend, not a statement, so:
//!
//! - Each connection's cancel token is kept from its checkout
//!   ([`Checkouts::get`]) until the call gives the connection back
//!   ([`Conn`]'s drop), and only the tokens still out at the deadline are
//!   used ([`Held`]). A connection back in the pool may be running another
//!   request's statement, which its cancel would stop.
//! - A connection whose token was used is discarded, never recycled: the
//!   cancel can arrive after its statement ended and stop the next one.
//!   Its socket closes, and its backend ends once the cancel reaches it.
//!
//! The cancels go out as tasks on the calling runtime, each bounded by
//! [`CANCEL_TIMEOUT`], so an unreachable server never holds the worker. On
//! the happy path a checkout only copies the connection's cancel token: no
//! round trip. Without a deadline nothing is tracked, and a call runs to
//! its end as before.
//!
//! A checkout waits for a free connection until the deadline, and never
//! longer than the pool's own wait timeout (`pool::POOL_WAIT_TIMEOUT`), which
//! is `ResourceExhausted`.
//!
//! ## Map-layer cache fills
//!
//! The map layers' strike-window and station-frame reads (`maps.rs`,
//! `station_map.rs`) fill caches other renders join, so a fill that ends a
//! little after the render that started it still serves that render's
//! retry. They run here too ([`Checkouts::for_fill`], on the thread of the
//! render that claimed the fill), under the render's request deadline:
//!
//! - Their waits for a fan-out permit ([`Checkouts::permit`]) and for a
//!   pooled connection end at the request deadline: `DeadlineExceeded`, and
//!   no fill starts a statement after it.
//! - A statement already running gets [`MAP_FILL_GRACE`] past the request
//!   deadline, then is stopped, canceled and its connection discarded as
//!   above. The render answers at its own deadline; the fill holds its
//!   render slot, permit and connection at most the grace longer, and a
//!   frame read within it lands in the cache for the retry.
//!
//! A frame whose read takes longer than the deadline and the grace is not
//! drawn: each retry reads it again and is stopped again, so the resources a
//! render holds stay bounded by its deadline plus the grace. Other renders
//! wait for a fill no longer than their own deadline
//! (`ByteBoundedCache::get_or_insert_with_until`).

use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use deadpool_postgres::Object;
use ds_core::error::DataServerError;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_postgres::{CancelToken, Row};

use crate::engine::map_pg_error;
use crate::pool::{checkout_error, DbPool};
use crate::query::{params_as_refs, BuiltQuery};
use crate::tls::Connector;

/// How long one cancel request may take to reach the server: it opens a
/// connection of its own, which a dead server would hold.
pub(crate) const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a map layer's cache fill may run its statements past the
/// request deadline of the render that started it (module docs): one
/// default render deadline. A render answered 503 at its deadline is retried
/// after `Retry-After: 1` and waits for the fill until its own deadline, so
/// a frame read within the grace serves the retry, while the fill holds its
/// render slot, fan-out permit and connection no longer than this past the
/// request that started it.
pub const MAP_FILL_GRACE: Duration = Duration::from_secs(3);

/// The pooled connections one engine call checks out, under the calling
/// thread's request deadline if it runs under one. Build it on the thread
/// that runs the call ([`Self::current`]), and run the call's statements in
/// [`Self::block_on`].
pub(crate) struct Checkouts {
    /// `None` without a deadline: nothing is tracked.
    tracker: Option<Arc<Tracker>>,
    /// A map-layer cache fill's request deadline ([`Self::for_fill`]): its
    /// waits for a permit or a connection end there, before the tracker's
    /// deadline. `None` for a request call, whose waits end with the call.
    start_by: Option<Instant>,
}

/// One call's deadline and the connections it holds.
struct Tracker {
    deadline: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    held: Held<Cancel>,
    stopped: Stopped,
}

/// A held connection's cancel token, and how to reach its server.
struct Cancel {
    token: CancelToken,
    connector: Arc<Connector>,
}

/// The cancel tokens of the connections a call holds, from checkout until
/// it gives each back. Only a token still out is ever used: after
/// [`Self::expire`] took it, its connection is discarded when given back.
#[derive(Debug)]
struct Held<T> {
    next: u64,
    out: HashMap<u64, T>,
    expired: bool,
}

impl<T> Default for Held<T> {
    fn default() -> Self {
        Self {
            next: 0,
            out: HashMap::new(),
            expired: false,
        }
    }
}

impl<T> Held<T> {
    /// A connection checked out, holding `token`: its id for
    /// [`Self::give_back`]. One checked out after the deadline is never
    /// held, so it is discarded too.
    fn hold(&mut self, token: T) -> u64 {
        let id = self.next;
        self.next += 1;
        if !self.expired {
            self.out.insert(id, token);
        }
        id
    }

    /// Connection `id` given back: `true` when it may return to the pool,
    /// `false` when the deadline took its token and it must be discarded.
    fn give_back(&mut self, id: u64) -> bool {
        self.out.remove(&id).is_some()
    }

    /// The deadline: the tokens of every connection still out, to cancel.
    /// Each of those connections is discarded when given back.
    fn expire(&mut self) -> Vec<T> {
        self.expired = true;
        self.out.drain().map(|(_, token)| token).collect()
    }
}

/// What a call was doing when its deadline passed, for its log line.
#[derive(Debug, Default, PartialEq)]
struct Stopped {
    statements: usize,
    connection_waits: usize,
    /// The distinct SQL templates of `statements`, in the order stopped.
    templates: Vec<String>,
}

/// What an [`InFlight`] guard watches.
#[derive(Debug, Clone, Copy)]
enum Doing<'a> {
    /// Waiting for a pooled connection.
    Connection,
    /// A statement running, by its SQL template.
    Statement(&'a str),
}

/// Records what it watches as stopped when the deadline drops it before
/// [`Self::finish`]. Dropped for any other reason (a sibling's error ends
/// a fan-out), it records nothing.
struct InFlight<'a> {
    tracker: Option<&'a Tracker>,
    doing: Doing<'a>,
}

impl<'a> InFlight<'a> {
    fn new(tracker: Option<&'a Tracker>, doing: Doing<'a>) -> Self {
        Self { tracker, doing }
    }

    fn finish(mut self) {
        self.tracker = None;
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Some(tracker) = self.tracker {
            tracker.stopped(self.doing);
        }
    }
}

impl Tracker {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            state: Mutex::default(),
        }
    }

    /// The state, also after a panic elsewhere: a connection's drop must
    /// still decide whether it goes back to the pool.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hold(&self, cancel: Cancel) -> u64 {
        self.lock().held.hold(cancel)
    }

    fn give_back(&self, id: u64) -> bool {
        self.lock().held.give_back(id)
    }

    fn expire(&self) -> Vec<Cancel> {
        self.lock().held.expire()
    }

    fn stopped(&self, doing: Doing<'_>) {
        let mut state = self.lock();
        if !state.held.expired {
            return;
        }
        let stopped = &mut state.stopped;
        match doing {
            Doing::Connection => stopped.connection_waits += 1,
            Doing::Statement(sql) => {
                stopped.statements += 1;
                if !stopped.templates.iter().any(|t| t == sql) {
                    stopped.templates.push(sql.to_string());
                }
            }
        }
    }

    /// The deadline's one WARN: the templates of the statements it stopped,
    /// never their binds.
    fn log(&self, canceled: usize) {
        let state = self.lock();
        let stopped = &state.stopped;
        if stopped.statements > 0 {
            tracing::warn!(
                sql = %stopped.templates.join("\n;\n"),
                statements = stopped.statements,
                canceled,
                "postgis statements stopped at the request deadline; the database is told to cancel them"
            );
        } else {
            tracing::warn!(
                connection_waits = stopped.connection_waits,
                canceled,
                "postgis query reached the request deadline with no statement running"
            );
        }
    }
}

impl Checkouts {
    /// The calling thread's request deadline, if it runs under one.
    pub(crate) fn current() -> Self {
        Self::until(ds_core::deadline::current())
    }

    fn until(deadline: Option<Instant>) -> Self {
        Self {
            tracker: deadline.map(|deadline| Arc::new(Tracker::new(deadline))),
            start_by: None,
        }
    }

    /// A map layer's cache fill on the calling thread (module docs): its
    /// waits end at the thread's request deadline, its statements
    /// [`MAP_FILL_GRACE`] after it. Without a deadline, as [`Self::current`]:
    /// nothing is tracked and the fill runs to its end.
    ///
    /// For a fill whose statements run one at a time on one connection: a
    /// wait it ends early drops nothing the deadline would have to cancel.
    pub(crate) fn for_fill() -> Self {
        Self::fill_until(ds_core::deadline::current(), MAP_FILL_GRACE)
    }

    fn fill_until(deadline: Option<Instant>, grace: Duration) -> Self {
        match deadline {
            None => Self::until(None),
            Some(deadline) => Self {
                tracker: Some(Arc::new(Tracker::new(deadline + grace))),
                start_by: Some(deadline),
            },
        }
    }

    /// `wait`, for a permit or a connection, ended at a fill's request
    /// deadline (`DeadlineExceeded`). A request call's waits end with it.
    async fn before_start<T>(&self, wait: impl Future<Output = T>) -> Result<T, DataServerError> {
        match self.start_by {
            None => Ok(wait.await),
            Some(at) => tokio::time::timeout_at(at.into(), wait)
                .await
                .map_err(|_| DataServerError::DeadlineExceeded),
        }
    }

    /// One of `limiter`'s permits (a pool key's fan-out limiter), waited for
    /// as [`Self::get`] waits for a connection. Take it before the
    /// connection, as every holder of the limiter does.
    pub(crate) async fn permit<'a>(
        &self,
        limiter: &'a Semaphore,
    ) -> Result<SemaphorePermit<'a>, DataServerError> {
        self.before_start(limiter.acquire())
            .await?
            .map_err(|_| DataServerError::Engine("fanout limiter closed".into()))
    }

    /// A pooled connection for this call. A failed checkout is the opaque
    /// 500, as before, and one the pool's wait timeout ended the 503
    /// ([`checkout_error`]); the deadline ends a wait for one first.
    pub(crate) async fn get(&self, pool: &DbPool) -> Result<Conn, DataServerError> {
        let waiting = InFlight::new(self.tracker.as_deref(), Doing::Connection);
        let object = self
            .before_start(pool.get())
            .await?
            .map_err(checkout_error)?;
        waiting.finish();
        let slot = self.tracker.as_ref().map(|tracker| {
            let cancel = Cancel {
                token: object.cancel_token(),
                connector: Arc::clone(pool.connector()),
            };
            (Arc::clone(tracker), tracker.hold(cancel))
        });
        Ok(Conn {
            object: Some(object),
            slot,
        })
    }

    /// Run `work`, the call's statements, on this thread to its end or the
    /// deadline (module docs). Without a deadline, to its end.
    pub(crate) fn block_on<T>(
        &self,
        work: impl Future<Output = Result<T, DataServerError>>,
    ) -> Result<T, DataServerError> {
        let Some(tracker) = &self.tracker else {
            return block_on_async(work);
        };
        // A fill starts nothing past its request deadline either.
        if Instant::now() >= self.start_by.unwrap_or(tracker.deadline) {
            tracker.log(0);
            return Err(DataServerError::DeadlineExceeded);
        }
        let runtime = tokio::runtime::Handle::try_current().ok();
        block_on_async(async {
            let tokens = {
                let work = std::pin::pin!(work);
                if let Ok(result) = tokio::time::timeout_at(tracker.deadline.into(), work).await {
                    return result;
                }
                // Taken before `work` drops at the end of this block, so
                // every connection it still holds is discarded, not
                // recycled, and every statement it stopped is recorded.
                tracker.expire()
            };
            tracker.log(tokens.len());
            cancel(tokens, runtime.as_ref()).await;
            Err(DataServerError::DeadlineExceeded)
        })
    }
}

/// A pooled connection a call holds: back to the pool when dropped, unless
/// the call's deadline canceled it, which discards it.
pub(crate) struct Conn {
    object: Option<Object>,
    /// The call's tracker and this connection's id there; `None` without a
    /// deadline.
    slot: Option<(Arc<Tracker>, u64)>,
}

impl Deref for Conn {
    type Target = Object;

    fn deref(&self) -> &Object {
        self.object.as_ref().expect("a held connection")
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let Some(object) = self.object.take() else {
            return;
        };
        if let Some((tracker, id)) = &self.slot {
            if !tracker.give_back(*id) {
                // Its cancel is on the way: never back to the pool. Dropping
                // the wrapper ends its connection task and closes the socket.
                drop(Object::take(object));
                return;
            }
        }
        drop(object);
    }
}

impl Conn {
    /// `statement`, a future running `q` on this connection, watched so the
    /// deadline's log names `q`'s template if it stops it.
    pub(crate) async fn run<T>(&self, q: &BuiltQuery, statement: impl Future<Output = T>) -> T {
        let running = InFlight::new(
            self.slot.as_ref().map(|(tracker, _)| &**tracker),
            Doing::Statement(&q.sql),
        );
        let out = statement.await;
        running.finish();
        out
    }

    /// `q`'s rows; a database error through [`map_pg_error`].
    pub(crate) async fn rows(&self, q: &BuiltQuery) -> Result<Vec<Row>, DataServerError> {
        self.run(q, self.object().query(&q.sql, &params_as_refs(&q.params)))
            .await
            .map_err(|e| map_pg_error(e, q))
    }

    /// `q`'s row, if any; a database error through [`map_pg_error`].
    pub(crate) async fn row_opt(&self, q: &BuiltQuery) -> Result<Option<Row>, DataServerError> {
        self.run(
            q,
            self.object().query_opt(&q.sql, &params_as_refs(&q.params)),
        )
        .await
        .map_err(|e| map_pg_error(e, q))
    }

    fn object(&self) -> &Object {
        self
    }
}

/// Send each cancel as a task on `runtime`, so the worker returns at once;
/// outside any runtime (the throwaway one of [`block_on_async`] would drop
/// the tasks) wait for them, each bounded by [`CANCEL_TIMEOUT`].
async fn cancel(tokens: Vec<Cancel>, runtime: Option<&tokio::runtime::Handle>) {
    let sends = tokens.into_iter().map(|cancel| async move {
        let sent = cancel.connector.cancel(&cancel.token);
        match tokio::time::timeout(CANCEL_TIMEOUT, sent).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(
                error = ?e,
                "postgis: a cancel request at the request deadline failed"
            ),
            Err(_) => tracing::warn!(
                timeout_secs = CANCEL_TIMEOUT.as_secs(),
                "postgis: a cancel request at the request deadline timed out"
            ),
        }
    });
    match runtime {
        Some(runtime) => {
            for send in sends {
                drop(runtime.spawn(send));
            }
        }
        None => {
            futures::future::join_all(sends).await;
        }
    }
}

/// The sync ↔ async bridge: `block_in_place` over the calling runtime,
/// which the query runtime's workers and `spawn_blocking` threads allow.
fn block_on_async<F, T>(fut: F) -> T
where
    F: Future<Output = T>,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => {
            // No current runtime — spin up a temporary one. Used in unit
            // tests outside tokio, never in production where the query
            // runtime always provides one.
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime")
                .block_on(fut)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Sets its flag when dropped.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Only a connection still out at the deadline is canceled, and only
    /// such a connection is discarded: one given back first goes to the
    /// pool and its token is never used, since another request may be
    /// running a statement on it by then.
    #[test]
    fn only_connections_still_held_are_canceled_and_discarded() {
        let mut held = Held::default();
        let returned = held.hold("returned");
        let running = held.hold("running");
        let idle = held.hold("idle");
        assert!(held.give_back(returned), "back to the pool");
        let mut canceled = held.expire();
        canceled.sort();
        assert_eq!(canceled, ["idle", "running"]);
        assert!(!held.give_back(running), "discarded");
        assert!(!held.give_back(idle), "discarded");
        // Checked out after the deadline: discarded, never canceled.
        let late = held.hold("late");
        assert!(held.expire().is_empty());
        assert!(!held.give_back(late));
    }

    #[test]
    fn without_a_deadline_a_call_runs_to_its_end() {
        let checkouts = Checkouts::until(None);
        let result = checkouts.block_on(async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok(7)
        });
        assert_eq!(result.unwrap(), 7);
        assert!(checkouts.tracker.is_none(), "nothing is tracked");
    }

    #[test]
    fn a_call_done_before_its_deadline_answers() {
        let checkouts = Checkouts::until(Some(Instant::now() + Duration::from_secs(30)));
        let result = checkouts.block_on(async {
            let tracker = checkouts.tracker.as_deref();
            let running = InFlight::new(tracker, Doing::Statement("SELECT 1"));
            tokio::time::sleep(Duration::from_millis(10)).await;
            running.finish();
            Ok(7)
        });
        assert_eq!(result.unwrap(), 7);
        let tracker = checkouts.tracker.as_deref().unwrap();
        assert!(!tracker.lock().held.expired);
        assert_eq!(tracker.lock().stopped, Stopped::default());
    }

    /// At the deadline the call is `DeadlineExceeded` at once, its work
    /// dropped before it returns, with the statement it stopped recorded
    /// for the log and a statement a sibling ended earlier left out.
    #[test]
    fn the_deadline_ends_a_call_and_names_what_it_stopped() {
        let checkouts = Checkouts::until(Some(Instant::now() + Duration::from_millis(50)));
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let result: Result<(), _> = checkouts.block_on(async {
            let tracker = checkouts.tracker.as_deref();
            let _flag = DropFlag(Arc::clone(&dropped));
            // Dropped before the deadline, as a sibling's error drops one.
            drop(InFlight::new(tracker, Doing::Statement("SELECT early")));
            let _running = InFlight::new(tracker, Doing::Statement("SELECT pg_sleep(60)"));
            let _again = InFlight::new(tracker, Doing::Statement("SELECT pg_sleep(60)"));
            let _waiting = InFlight::new(tracker, Doing::Connection);
            std::future::pending().await
        });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(dropped.load(Ordering::SeqCst), "the work is dropped");
        let tracker = checkouts.tracker.as_deref().unwrap();
        assert_eq!(
            tracker.lock().stopped,
            Stopped {
                statements: 2,
                connection_waits: 1,
                templates: vec!["SELECT pg_sleep(60)".into()],
            }
        );
    }

    /// A call that starts past its deadline never runs its work.
    #[test]
    fn a_call_past_its_deadline_does_not_start() {
        let checkouts = Checkouts::until(Some(Instant::now()));
        let polled = Arc::new(AtomicBool::new(false));
        let result: Result<(), _> = checkouts.block_on({
            let polled = Arc::clone(&polled);
            async move {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            }
        });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(!polled.load(Ordering::SeqCst));
    }

    /// A request call's wait for a connection ends with the call at its
    /// deadline, recorded for the log, so the deadline also cancels and
    /// discards what the call's other branches hold.
    #[test]
    fn a_request_waits_for_a_connection_until_its_deadline() {
        let full = crate::pool::test_pool(0, None);
        let checkouts = Checkouts::until(Some(Instant::now() + Duration::from_millis(50)));
        let started = Instant::now();
        let result = checkouts.block_on(async { checkouts.get(&full).await.map(drop) });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(started.elapsed() < Duration::from_secs(5));
        let tracker = checkouts.tracker.as_deref().unwrap();
        assert!(tracker.lock().held.expired, "the deadline ended it");
        assert_eq!(tracker.lock().stopped.connection_waits, 1);
    }

    /// The pool's wait timeout ends a checkout no deadline ends first: the
    /// retryable 503.
    #[test]
    fn a_checkout_waits_no_longer_than_the_pool_wait_timeout() {
        let full = crate::pool::test_pool(0, Some(Duration::from_millis(20)));
        for checkouts in [
            Checkouts::until(None),
            Checkouts::until(Some(Instant::now() + Duration::from_secs(30))),
        ] {
            let started = Instant::now();
            let result = checkouts.block_on(async { checkouts.get(&full).await.map(drop) });
            assert!(
                matches!(result, Err(DataServerError::ResourceExhausted)),
                "{result:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    /// A map-layer fill waits for a connection and for a fan-out permit
    /// until its request deadline, not into the grace: no fill starts a
    /// statement past the request that started it.
    #[test]
    fn a_fill_waits_for_a_connection_or_permit_no_longer_than_its_request_deadline() {
        let full = crate::pool::test_pool(0, None);
        let no_permit = Semaphore::new(0);
        let grace = Duration::from_secs(30);
        let deadline = || Some(Instant::now() + Duration::from_millis(50));

        let checkouts = Checkouts::fill_until(deadline(), grace);
        let started = Instant::now();
        let result = checkouts.block_on(async { checkouts.get(&full).await.map(drop) });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "not into the grace"
        );

        let checkouts = Checkouts::fill_until(deadline(), grace);
        let started = Instant::now();
        let result = checkouts.block_on(async { checkouts.permit(&no_permit).await.map(drop) });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "not into the grace"
        );
    }

    /// A fill's statement runs on past the request deadline for the grace,
    /// so a read that ends within it fills the cache, and no further: then
    /// it is stopped as a request's is.
    #[test]
    fn a_fill_runs_its_statements_into_the_grace_and_no_further() {
        let grace = Duration::from_millis(200);
        let checkouts =
            Checkouts::fill_until(Some(Instant::now() + Duration::from_millis(20)), grace);
        let result = checkouts.block_on(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(7)
        });
        assert_eq!(result.unwrap(), 7, "a read ending within the grace");

        let deadline = Instant::now() + Duration::from_millis(20);
        let checkouts = Checkouts::fill_until(Some(deadline), grace);
        let result: Result<(), _> = checkouts.block_on(async {
            let tracker = checkouts.tracker.as_deref();
            let _running = InFlight::new(tracker, Doing::Statement("SELECT pg_sleep(60)"));
            std::future::pending().await
        });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        let now = Instant::now();
        assert!(now >= deadline + grace, "the statement ran into the grace");
        assert!(now < deadline + grace + Duration::from_secs(5));
        let tracker = checkouts.tracker.as_deref().unwrap();
        assert_eq!(tracker.lock().stopped.statements, 1);
    }

    /// A fill claimed at or past its request deadline starts nothing; one
    /// without a deadline tracks nothing.
    #[test]
    fn a_fill_past_its_request_deadline_does_not_start() {
        let checkouts = Checkouts::fill_until(Some(Instant::now()), Duration::from_secs(30));
        let polled = Arc::new(AtomicBool::new(false));
        let result: Result<(), _> = checkouts.block_on({
            let polled = Arc::clone(&polled);
            async move {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            }
        });
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(!polled.load(Ordering::SeqCst));

        let unbounded = Checkouts::fill_until(None, Duration::from_secs(30));
        assert!(unbounded.tracker.is_none() && unbounded.start_by.is_none());
    }

    /// On the query runtime the call returns at the deadline: the bridge
    /// is `block_in_place` over the worker's runtime, which keeps driving
    /// the timer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_deadline_ends_a_call_on_a_runtime_worker() {
        let started = Instant::now();
        let result: Result<(), _> = tokio::spawn(async {
            let _deadline =
                ds_core::deadline::enter(Some(Instant::now() + Duration::from_millis(50)));
            Checkouts::current().block_on(std::future::pending())
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(DataServerError::DeadlineExceeded)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
