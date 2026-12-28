//! WIS2 push source: station reports pushed as Global Broker notifications.
//!
//! Most SYNOP notifications carry the whole BUFR message inline
//! (`properties.content`, a few hundred bytes), so the common path never
//! touches HTTP; link-only producers are downloaded by the `ds-wis2`
//! pipeline under its policy. Every accepted payload is decoded and
//! ingested exactly like a scanned file; the `(station, time)` rows each
//! `data_id` produced are remembered for a bounded time so a `rel=deletion`
//! notification withdraws exactly those rows. A `data_id` is scoped to the
//! topic's centre-id ([`Notification::scoped`]): with several centres in
//! one collection, a deletion withdraws only the rows its own centre
//! recorded under that `data_id`.
//!
//! Runs from `BufrEngine::poll_loop` on the background runtime — the
//! pipeline is started here, never in the constructor.
//!
//! Warm-up (#1002): the store holds what arrived since it began filling
//! from empty, so a cold start serves a partial history; `/health` says so
//! ([`LiveStatus::WarmingUp`]) until it has filled for `[bufr.wis2]
//! warmup` (default: the shorter of the collection's `retention` and a
//! day, so a longer retention window is still incomplete when the warm-up
//! ends). The clock ([`WarmupClock`]) travels in the store snapshot
//! (`persist.rs`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
use ds_core::config::Wis2Config;
use ds_core::health::{LiveStatus, WarmupCause};
use ds_core::heap::{hash_table, HeapSize};
use ds_poll::{FirstTick, Shutdown};
use ds_wis2::{Notification, Resolved, Status, StatusSnapshot};

use crate::decode::{DecodeError, FailureKind};
use crate::engine::BufrEngine;
use crate::health::Health;

/// Centre-scoped `data_id` → rows it produced, remembered for deletions.
/// Bounded by count (a global feed is ~10 messages/s; 200 k ≈ 5 h).
const MAX_REMEMBERED: usize = 200_000;
/// Back-off between attempts to (re)start the broker pipeline after it
/// failed to start or ended on its own.
const RESPAWN_DELAY: Duration = Duration::from_secs(30);
/// Cadence of the per-centre decode-failure summary WARN.
const FAILURE_SUMMARY_INTERVAL: Duration = Duration::from_secs(3600);
/// Centre/kind pairs named in one summary line; the rest are totalled.
const FAILURE_SUMMARY_TOP: usize = 20;
/// What `LiveStatus::WarmingUp` counts.
const WARMUP_ITEMS: &str = "reports";

/// The warm-up clock (#1002): when the store began filling from empty —
/// set the first time the subscription is up, kept across reconnects and,
/// through the snapshot, across restarts — and why it is warming up.
/// `filling_since: None` = not started yet (still warming).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WarmupClock {
    pub(crate) filling_since: Option<DateTime<Utc>>,
    pub(crate) cause: WarmupCause,
}

pub struct Wis2Source {
    config: Wis2Config,
    stale_after: chrono::Duration,
    degrade_after: Duration,
    status: ArcSwap<Option<Arc<Status>>>,
    produced: Mutex<Produced>,
    /// `produced`'s `data_id`s and estimated heap bytes, set after every
    /// change (#1307), so `/metrics` never takes its lock.
    deletion_entries: AtomicU64,
    deletion_bytes: AtomicU64,
    /// `(centre, kind)` pairs already logged at WARN with a sample
    /// `data_id` — every further failure of that kind is counted only (a
    /// centre with an unsupported template would otherwise WARN on every
    /// report) and summarised hourly.
    warned: Mutex<HashSet<(String, FailureKind)>>,
    /// Failures per `(centre, kind)` since the last summary.
    failures: Mutex<HashMap<(String, FailureKind), u64>>,
    /// `[bufr.wis2] warmup`: how long after the store began filling from
    /// empty `/health` reports `WarmingUp`.
    warmup: chrono::Duration,
    clock: Mutex<WarmupClock>,
    /// Bumped when [`Self::mark_filling`] starts the clock: part of the
    /// state snapshot's revision, so a started clock is written even before
    /// the first report arrives.
    clock_changes: AtomicU64,
    /// The WCMP2 records notifications name (#1356).
    pub(crate) records: ds_wis2::RecordLearner,
}

/// Which `(station, time)` rows each `data_id` is responsible for, so a
/// `rel=deletion` withdraws exactly those. Every `data_id` here is scoped
/// to its notification's centre-id (`<centre>/<data_id>`,
/// [`Notification::scoped`]), so one centre's deletion never names another
/// centre's entry. The store keys rows by `(station, time)` alone and a
/// second `data_id` re-producing a key (an overlapping bulletin, a
/// correction re-issued under a new id, another centre reporting the same
/// station) replaces the row — so ownership is tracked per key and moves to
/// the latest producer: deleting the earlier, now-stale `data_id` leaves
/// the live row alone. Invariant: `owner[k] == d` ⇔ `k ∈ by_data_id[d]`.
#[derive(Default)]
struct Produced {
    by_data_id: HashMap<String, Vec<(String, DateTime<Utc>)>>,
    owner: HashMap<(String, DateTime<Utc>), String>,
    order: VecDeque<String>,
    /// Deleted `data_id`s: the resolver downloads concurrently, so a
    /// deletion can arrive before its document, which must then stay out
    /// (#1612). At most [`MAX_REMEMBERED`], oldest out first, for
    /// [`Wis2Source::tombstone_lifetime`] after receipt.
    tombstones: HashMap<String, Tombstone>,
    /// `tombstones` by receipt. A `data_id` deleted again has a later record
    /// as well; its earlier one then expires without effect.
    tombstone_order: VecDeque<(DateTime<Utc>, String)>,
    /// Heap the entries own (their strings and key lists), kept as they
    /// change: the variable part of [`Self::heap_bytes`].
    held: usize,
}

/// A deletion's own `pubtime`, which a document must be newer than to be
/// served again, and when it was received.
#[derive(Clone, Copy)]
struct Tombstone {
    pubtime: DateTime<Utc>,
    received: DateTime<Utc>,
}

impl Produced {
    /// Remember that `data_id` was deleted at `pubtime`.
    fn bury(&mut self, data_id: &str, pubtime: DateTime<Utc>, now: DateTime<Utc>) {
        match self.tombstones.get_mut(data_id) {
            Some(t) => {
                t.pubtime = t.pubtime.max(pubtime);
                t.received = now;
            }
            None => {
                let id = data_id.to_owned();
                self.held += id.heap_size();
                let t = Tombstone {
                    pubtime,
                    received: now,
                };
                self.tombstones.insert(id, t);
            }
        }
        let id = data_id.to_owned();
        self.held += id.heap_size();
        self.tombstone_order.push_back((now, id));
        while self.tombstone_order.len() > MAX_REMEMBERED {
            self.drop_oldest_tombstone();
        }
    }

    /// Whether a document of `data_id` published at `pubtime` was deleted.
    fn is_buried(&self, data_id: &str, pubtime: DateTime<Utc>) -> bool {
        self.tombstones
            .get(data_id)
            .is_some_and(|t| pubtime <= t.pubtime)
    }

    /// Forget the deletions received before `cutoff`.
    fn expire_tombstones(&mut self, cutoff: DateTime<Utc>) {
        while self
            .tombstone_order
            .front()
            .is_some_and(|(received, _)| *received < cutoff)
        {
            self.drop_oldest_tombstone();
        }
    }

    fn drop_oldest_tombstone(&mut self) {
        let Some((received, id)) = self.tombstone_order.pop_front() else {
            return;
        };
        self.held -= id.heap_size();
        if self
            .tombstones
            .get(&id)
            .is_some_and(|t| t.received == received)
        {
            if let Some((key, _)) = self.tombstones.remove_entry(&id) {
                self.held -= key.heap_size();
            }
        }
    }

    /// Record that `data_id` now holds `keys`, taking each key over from
    /// whichever `data_id` produced it before.
    fn record(&mut self, data_id: String, keys: Vec<(String, DateTime<Utc>)>) {
        for k in &keys {
            let (key, owner) = (k.clone(), data_id.clone());
            let (key_bytes, owner_bytes) = (key.heap_size(), owner.heap_size());
            match self.owner.insert(key, owner) {
                // The map keeps its own key; only the owner changed.
                Some(prev) => {
                    self.held = self.held + owner_bytes - prev.heap_size();
                    if prev != data_id {
                        if let Some(list) = self.by_data_id.get_mut(&prev) {
                            let before = list.heap_size();
                            list.retain(|x| x != k);
                            self.held = self.held + list.heap_size() - before;
                        }
                    }
                }
                None => self.held += key_bytes + owner_bytes,
            }
        }
        match self.by_data_id.get_mut(&data_id) {
            Some(list) => {
                let before = list.heap_size();
                for k in keys {
                    if !list.contains(&k) {
                        list.push(k);
                    }
                }
                self.held = self.held + list.heap_size() - before;
            }
            None => {
                let id = data_id.clone();
                self.held += id.heap_size() + keys.heap_size() + data_id.heap_size();
                self.by_data_id.insert(id, keys);
                self.order.push_back(data_id);
                while self.order.len() > MAX_REMEMBERED {
                    if let Some(old) = self.order.pop_front() {
                        self.held -= old.heap_size();
                        self.forget(&old);
                    }
                }
            }
        }
    }

    /// Drop `data_id`'s bookkeeping, returning the keys it still owns.
    fn forget(&mut self, data_id: &str) -> Vec<(String, DateTime<Utc>)> {
        let Some((id, keys)) = self.by_data_id.remove_entry(data_id) else {
            return Vec::new();
        };
        self.held -= id.heap_size() + keys.heap_size();
        for k in &keys {
            if self.owner.get(k).is_some_and(|d| d == data_id) {
                if let Some((key, owner)) = self.owner.remove_entry(k) {
                    self.held -= key.heap_size() + owner.heap_size();
                }
            }
        }
        keys
    }

    /// `data_id`s remembered.
    fn len(&self) -> usize {
        self.by_data_id.len()
    }

    /// Estimated heap bytes of the index (#1307): the strings and key lists
    /// its entries own, both hash tables and the order queue's buffer.
    /// O(1).
    fn heap_bytes(&self) -> usize {
        self.held
            + hash_table::<(String, Vec<(String, DateTime<Utc>)>)>(self.by_data_id.capacity())
            + hash_table::<((String, DateTime<Utc>), String)>(self.owner.capacity())
            + self.order.capacity() * std::mem::size_of::<String>()
            + hash_table::<(String, Tombstone)>(self.tombstones.capacity())
            + self.tombstone_order.capacity() * std::mem::size_of::<(DateTime<Utc>, String)>()
    }
}

impl Wis2Source {
    pub fn new(
        config: Wis2Config,
        stale_after: chrono::Duration,
        warmup: chrono::Duration,
    ) -> Self {
        let degrade_after = Duration::from_secs(config.degrade_after_secs.max(1));
        Wis2Source {
            config,
            stale_after,
            degrade_after,
            status: ArcSwap::from_pointee(None),
            produced: Mutex::new(Produced::default()),
            deletion_entries: AtomicU64::new(0),
            deletion_bytes: AtomicU64::new(0),
            warned: Mutex::new(HashSet::new()),
            failures: Mutex::new(HashMap::new()),
            warmup,
            clock: Mutex::new(WarmupClock::default()),
            clock_changes: AtomicU64::new(0),
            records: ds_wis2::RecordLearner::default(),
        }
    }

    pub(crate) fn warmup(&self) -> chrono::Duration {
        self.warmup
    }

    pub(crate) fn warmup_clock(&self) -> WarmupClock {
        *self.clock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Restore the clock from a snapshot (`BufrEngine::new_with_state`).
    pub(crate) fn set_warmup_clock(&self, clock: WarmupClock) {
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = clock;
    }

    /// Start the warm-up clock at `now` unless it is running: the
    /// subscription is up, so the store is filling. Called from the poll
    /// loop's snapshot tick.
    pub(crate) fn mark_filling(&self, now: DateTime<Utc>) {
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        if clock.filling_since.is_none() {
            clock.filling_since = Some(now);
            self.clock_changes.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn clock_changes(&self) -> u64 {
        self.clock_changes.load(Ordering::Relaxed)
    }

    /// Move `from`'s deletion index here: the replaced engine's on a
    /// reload (#1036), so a `rel=deletion` of a report it received still
    /// withdraws it. Not in the state snapshot, so a restart loses it.
    pub(crate) fn take_deletions(&self, from: &Wis2Source) {
        let produced = {
            let mut from_produced = from.produced.lock().unwrap_or_else(|e| e.into_inner());
            let produced = std::mem::take(&mut *from_produced);
            from.publish_deletions(&from_produced);
            produced
        };
        let mut own = self.produced.lock().unwrap_or_else(|e| e.into_inner());
        *own = produced;
        self.publish_deletions(&own);
    }

    /// The deletion index's `(data_ids, estimated heap bytes)` as of its
    /// last change (#1307).
    pub(crate) fn deletion_index(&self) -> (u64, u64) {
        (
            self.deletion_entries.load(Ordering::Relaxed),
            self.deletion_bytes.load(Ordering::Relaxed),
        )
    }

    /// Keep `produced`'s size for [`Self::deletion_index`]; called under
    /// its lock after every change.
    fn publish_deletions(&self, produced: &Produced) {
        self.deletion_entries
            .store(produced.len() as u64, Ordering::Relaxed);
        self.deletion_bytes
            .store(produced.heap_bytes() as u64, Ordering::Relaxed);
    }

    /// Install a broker status without a pipeline (tests drive it by hand).
    #[cfg(test)]
    pub(crate) fn set_status(&self, status: Arc<Status>) {
        self.status.store(Arc::new(Some(status)));
    }

    /// `Ready`, or `WarmingUp` while the store is inside `warmup` of an
    /// empty start or of a restore after a long outage. `reports` = rows
    /// held.
    fn ready_or_warming(&self, reports: u64, now: DateTime<Utc>) -> LiveStatus {
        let clock = self.warmup_clock();
        let warm = clock
            .filling_since
            .and_then(|t| t.checked_add_signed(self.warmup))
            .is_some_and(|end| now >= end);
        if warm {
            LiveStatus::Ready
        } else {
            LiveStatus::WarmingUp {
                received: reports,
                items: WARMUP_ITEMS,
                cause: clock.cause,
            }
        }
    }

    pub fn config(&self) -> &Wis2Config {
        &self.config
    }

    pub fn status_snapshot(&self) -> Option<StatusSnapshot> {
        let guard = self.status.load();
        guard.as_ref().as_ref().map(|s| s.snapshot())
    }

    /// Ready once subscribed, the session is not down for longer than
    /// `degrade_after_secs`, and a notification has been accepted within
    /// `stale_after` (a quiet observation feed is not healthy — unlike a
    /// quiet warning feed) — and, past those, `WarmingUp` instead of Ready
    /// until the store has filled for `warmup` (a broker blip does not end
    /// a warm-up). `reports` = rows held, for the warm-up message.
    pub fn live_status(&self, health: &Health, reports: u64, now: DateTime<Utc>) -> LiveStatus {
        let guard = self.status.load();
        let Some(status) = guard.as_ref().as_ref() else {
            return LiveStatus::Degraded {
                reason: "connecting to WIS2 broker",
            };
        };
        let snap = status.snapshot();
        if !snap.connected {
            return match snap.disconnected_for_secs {
                Some(secs) if secs >= self.degrade_after.as_secs() => LiveStatus::Degraded {
                    reason: "WIS2 broker disconnected",
                },
                Some(_) if health.is_probed() => self.ready_or_warming(reports, now),
                _ => LiveStatus::Degraded {
                    reason: "connecting to WIS2 broker",
                },
            };
        }
        if !snap.subscribed {
            return LiveStatus::Degraded {
                reason: "WIS2 subscription not acknowledged",
            };
        }
        match snap.last_message_age_secs {
            None => {
                if health.is_probed() {
                    self.ready_or_warming(reports, now)
                } else {
                    LiveStatus::Degraded {
                        reason: "waiting for first WIS2 notification",
                    }
                }
            }
            Some(age) if age as i64 > self.stale_after.num_seconds() => LiveStatus::Degraded {
                reason: "no WIS2 notification within stale_after",
            },
            // Fresh notifications alone are not health: a topic whose every
            // payload fails to decode would otherwise stay green with nothing
            // served. `probed` flips on the first successfully decoded report.
            Some(_) if health.is_probed() => self.ready_or_warming(reports, now),
            Some(_) => LiveStatus::Degraded {
                reason: "no BUFR reports decoded from WIS2 yet",
            },
        }
    }

    /// Drive the subscription until `shutdown` fires. Called from
    /// `BufrEngine::poll_loop` (background runtime). If the pipeline cannot
    /// be started, or ends on its own (a non-transient subscriber error, a
    /// closed channel), it is respawned after [`RESPAWN_DELAY`] rather than
    /// leaving the collection frozen — an unchanged-config reload reuses
    /// this engine, so nothing else would restart it short of a process
    /// restart (the engine-cap `wis2_loop` pattern).
    pub async fn run(&self, engine: &BufrEngine, shutdown: &Shutdown) {
        let label = engine.collection_id().to_string();
        let mut snap = shutdown.ticker(BufrEngine::SNAPSHOT_INTERVAL, FirstTick::Skip);
        let mut prune = shutdown.ticker(BufrEngine::PRUNE_INTERVAL, FirstTick::Skip);
        let mut summary = shutdown.ticker(FAILURE_SUMMARY_INTERVAL, FirstTick::Skip);
        'session: loop {
            let pipeline_shutdown = Arc::new(Shutdown::new());
            // A panic below ends the subscription too: the restarted loop
            // makes its own.
            let _stop = ds_poll::ShutdownOnDrop(pipeline_shutdown.clone());
            let mut pipeline =
                match ds_wis2::spawn_pipeline(&self.config, &label, pipeline_shutdown.clone()) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!(
                            "[{label}] bufr/wis2: cannot start subscription: {e} — retrying in {}s",
                            RESPAWN_DELAY.as_secs()
                        );
                        if !shutdown.sleep(RESPAWN_DELAY).await {
                            break 'session;
                        }
                        continue 'session;
                    }
                };
            self.status.store(Arc::new(Some(pipeline.status.clone())));
            loop {
                // `biased` with the tickers ahead of the message arm: a QoS-1
                // backlog replay (channel continuously ready) must not starve
                // pruning and snapshots.
                tokio::select! {
                    biased;
                    _ = shutdown.wait() => {
                        pipeline_shutdown.shutdown();
                        break 'session;
                    }
                    _ = prune.tick() => engine.prune_now(),
                    _ = snap.tick() => {
                        if pipeline.status.is_subscribed() {
                            // Starts the warm-up clock of an empty start.
                            self.mark_filling(Utc::now());
                        }
                        engine.snapshot_if_dirty();
                        // At most every five minutes (the write policy);
                        // a blocking store call is fine on the poll
                        // runtime, the only place this loop runs.
                        engine.write_state(false);
                    }
                    _ = summary.tick() => self.log_failure_summary(&label),
                    r = pipeline.receiver.recv() => match r {
                        Some(r) => self.apply(engine, r),
                        None => {
                            tracing::warn!(
                                "[{label}] bufr/wis2: pipeline ended — restarting in {}s",
                                RESPAWN_DELAY.as_secs()
                            );
                            // Mark the session down so /health degrades while
                            // we wait, then respawn.
                            pipeline.status.set_disconnected();
                            pipeline_shutdown.shutdown();
                            if !shutdown.sleep(RESPAWN_DELAY).await {
                                break 'session;
                            }
                            continue 'session;
                        }
                    },
                }
            }
        }
        // The pipeline's own Shutdown is private to this loop so a reload can
        // never leave a subscriber behind.
    }

    pub(crate) fn apply(&self, engine: &BufrEngine, r: Resolved) {
        let n = r.notification;
        self.records.learn(engine.collection_id(), &n);
        // The deletion index's key: a deletion acts only on what the same
        // centre recorded under its data_id.
        let data_id = n.scoped(&n.data_id);
        let now = Utc::now();
        let Some(payload) = r.payload else {
            self.delete(engine, &data_id, n.pubtime, now);
            return;
        };
        if self.is_deleted(&data_id, n.pubtime, now) {
            tracing::debug!(
                "[{}] bufr/wis2: {data_id} skipped: its deletion arrived first",
                engine.collection_id()
            );
            return;
        }
        engine.health.files_total.fetch_add(1, Ordering::Relaxed);
        let outcome = match engine.ingest_bytes_keyed(&payload.bytes, &n.data_id, now) {
            Ok(o) => o,
            Err(e) => {
                self.record_failure(engine, &n, &e);
                return;
            }
        };
        for e in &outcome.failed {
            self.record_failure(engine, &n, e);
        }
        if let Some(ceiling) = outcome.value_ceiling {
            tracing::warn!(
                "[{}] bufr/wis2: a payload on '{}' decodes to more than {ceiling} values; its \
                 remaining messages are counted as failed",
                engine.collection_id(),
                n.topic
            );
        }
        // Ready only once this feed has produced a report the decoder
        // understood — a payload that failed (or a bulletin whose every
        // message failed) proves nothing about the pipeline.
        if outcome.decoded_reports > 0 {
            engine.health.mark_probed();
        }
        let keys = outcome.keys;
        if keys.is_empty() {
            return;
        }
        self.record_produced(data_id, keys);
    }

    /// Remember the rows `data_id` (centre-scoped) produced, for its
    /// deletion.
    pub(crate) fn record_produced(&self, data_id: String, keys: Vec<(String, DateTime<Utc>)>) {
        let mut produced = self.produced.lock().unwrap_or_else(|e| e.into_inner());
        produced.record(data_id, keys);
        self.publish_deletions(&produced);
    }

    /// Count a failure for the hourly per-centre summary, and WARN the
    /// first one of each `(centre, kind)` with its `data_id` — a sample to
    /// fetch from a Global Cache. A centre whose payloads hit a decoder gap
    /// (#693, #1008) would otherwise log every message.
    fn record_failure(&self, engine: &BufrEngine, n: &Notification, e: &DecodeError) {
        let centre = n.centre_id.clone().unwrap_or_default();
        let kind = e.kind();
        *self
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((centre.clone(), kind))
            .or_default() += 1;
        let first = self
            .warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((centre.clone(), kind));
        if first {
            let kind = kind.label();
            tracing::warn!(
                "[{}] bufr/wis2: {centre} payload {} not decoded ({kind}: {e}) — \
                 further {kind} failures from {centre} are counted only",
                engine.collection_id(),
                n.data_id
            );
        }
    }

    /// WARN the failures counted since the last summary, by centre and
    /// kind, largest first — the per-centre attribution the
    /// `bufr_decode_failures_total{kind}` metric deliberately leaves out.
    fn log_failure_summary(&self, label: &str) {
        let failures =
            std::mem::take(&mut *self.failures.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(line) = failure_summary(failures) {
            tracing::warn!(
                "[{label}] bufr/wis2: decode failures in the last {} min: {line}",
                FAILURE_SUMMARY_INTERVAL.as_secs() / 60
            );
        }
    }

    /// How long a deletion is remembered: the duplicate filter's window,
    /// at least an hour, since the document may still wait for a download
    /// behind others.
    fn tombstone_lifetime(&self) -> chrono::Duration {
        let hour = chrono::Duration::hours(1);
        // Validated at load.
        ds_core::datetime::parse_iso8601_duration(&self.config.dedup_window)
            .map_or(hour, |window| window.max(hour))
    }

    /// Whether `data_id` (centre-scoped) was deleted at or after `pubtime`.
    fn is_deleted(&self, data_id: &str, pubtime: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        let mut produced = self.produced.lock().unwrap_or_else(|e| e.into_inner());
        produced.expire_tombstones(now - self.tombstone_lifetime());
        self.publish_deletions(&produced);
        produced.is_buried(data_id, pubtime)
    }

    fn delete(
        &self,
        engine: &BufrEngine,
        data_id: &str,
        pubtime: DateTime<Utc>,
        now: DateTime<Utc>,
    ) {
        let keys = {
            let mut produced = self.produced.lock().unwrap_or_else(|e| e.into_inner());
            produced.expire_tombstones(now - self.tombstone_lifetime());
            produced.bury(data_id, pubtime, now);
            let keys = produced.forget(data_id);
            self.publish_deletions(&produced);
            keys
        };
        if !keys.is_empty() {
            let n = engine.remove_reports(&keys);
            tracing::debug!(
                "[{}] bufr/wis2: deletion of {data_id} removed {n} report(s)",
                engine.collection_id()
            );
        }
    }
}

/// `"124 total — it-meteoam truncated=120, cy-dom not_bufr=4, … (+N more:
/// M)"`, largest first, or `None` when nothing failed.
fn failure_summary(failures: HashMap<(String, FailureKind), u64>) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    let mut rows: Vec<_> = failures.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total: u64 = rows.iter().map(|(_, n)| n).sum();
    let mut line = rows
        .iter()
        .take(FAILURE_SUMMARY_TOP)
        .map(|((centre, kind), n)| format!("{centre} {}={n}", kind.label()))
        .collect::<Vec<_>>()
        .join(", ");
    if rows.len() > FAILURE_SUMMARY_TOP {
        let rest: u64 = rows[FAILURE_SUMMARY_TOP..].iter().map(|(_, n)| n).sum();
        line.push_str(&format!(
            " (+{} more: {rest})",
            rows.len() - FAILURE_SUMMARY_TOP
        ));
    }
    Some(format!("{total} total — {line}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Source;
    use ds_core::config::BufrConfig;
    use ds_core::edr_engine::EdrEngine;
    use ds_wis2::{Link, Notification, Payload, PayloadSource};

    fn engine() -> BufrEngine {
        BufrEngine::new(
            &BufrConfig {
                data_path: None,
                wis2: Some(Wis2Config {
                    topics: vec![
                        "cache/a/wis2/se-smhi/data/core/weather/surface-based-observations/synop"
                            .into(),
                    ],
                    warmup: Some("PT1H".into()),
                    ..Wis2Config::default()
                }),
                poll_interval_secs: 60,
                retention: "P36500D".into(),
                max_stations: 100,
                stale_after: "PT2H".into(),
                position_radius_km: 25.0,
                builtin_parameters: true,
                parameters: vec![],
                map: None,
            },
            "obs-wis2-test",
        )
        .unwrap()
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/bufr-synop/").to_string() + name,
        )
        .unwrap()
    }

    fn resolved(data_id: &str, bytes: Option<Vec<u8>>) -> Resolved {
        resolved_from("se-smhi", data_id, bytes)
    }

    /// [`resolved`] on `centre`'s topic.
    fn resolved_from(centre: &str, data_id: &str, bytes: Option<Vec<u8>>) -> Resolved {
        Resolved {
            notification: Notification {
                topic: format!(
                    "cache/a/wis2/{centre}/data/core/weather/surface-based-observations/synop"
                ),
                centre_id: Some(centre.into()),
                id: format!("id-{data_id}"),
                data_id: data_id.into(),
                pubtime: Utc::now(),
                datetime: None,
                start_datetime: None,
                end_datetime: None,
                geometry: None,
                integrity: None,
                content: None,
                links: if bytes.is_none() {
                    vec![Link {
                        rel: "deletion".into(),
                        href: "https://x/y".into(),
                        media_type: None,
                        length: None,
                    }]
                } else {
                    vec![]
                },
                metadata_id: None,
                wigos_station_identifier: None,
                global_cache: None,
                extra: Default::default(),
            },
            payload: bytes.map(|b| Payload {
                bytes: b.into(),
                source: PayloadSource::Inline,
                media_type: None,
                verified: Some(true),
            }),
        }
    }

    #[test]
    fn constructor_is_offline_and_reports_connecting() {
        let e = engine();
        assert!(e.is_wis2());
        assert!(!e.is_loaded());
        assert!(e.wis2_status().is_none());
        assert_eq!(
            e.live_health(),
            Some(LiveStatus::Degraded {
                reason: "connecting to WIS2 broker"
            })
        );
        assert!(e.wis2_config().is_some());
        assert_eq!(e.get_locations().unwrap().len(), 0);
    }

    #[test]
    fn apply_ingests_and_deletion_withdraws_exactly_that_report() {
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        src.apply(
            &e,
            resolved(
                "se-smhi/a",
                Some(fixture("synop_se-smhi_20260912T0800Z.bufr")),
            ),
        );
        src.apply(
            &e,
            resolved(
                "za/b",
                Some(fixture("synop_za-weathersa_20260912T0800Z.bufr")),
            ),
        );
        assert!(e.is_loaded());
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 2);
        assert_eq!(e.health.files_total.load(Ordering::Relaxed), 2);

        // A garbage payload is counted, not fatal.
        src.apply(&e, resolved("junk", Some(b"not bufr".to_vec())));
        assert_eq!(e.health.decode_failures(FailureKind::NotBufr), 1);
        assert_eq!(e.health.decode_failures_total(), 1);

        // Deleting the SMHI data_id removes only its row.
        src.apply(&e, resolved("se-smhi/a", None));
        e.snapshot_if_dirty();
        let ids: Vec<String> = e
            .get_locations()
            .unwrap()
            .iter()
            .map(|l| l.id.clone())
            .collect();
        assert_eq!(ids, vec!["0-20000-0-68155"]);
        // Unknown / repeated deletion is a no-op.
        let before = e.get_locations().unwrap();
        src.apply(&e, resolved("se-smhi/a", None));
        src.apply(&e, resolved("never-seen", None));
        e.snapshot_if_dirty();
        let after = e.get_locations().unwrap();
        assert_eq!(after.len(), 1);
        // Nothing changed, nothing was rebuilt: every request shares the one
        // snapshot (#1083).
        assert!(std::sync::Arc::ptr_eq(&before, &after));
        assert_eq!(
            after.by_id("0-20000-0-68155").unwrap().id,
            "0-20000-0-68155"
        );
    }

    /// What a full walk of the index finds its entries own: what
    /// `Produced::held` keeps incrementally.
    fn walked(p: &Produced) -> usize {
        p.by_data_id
            .iter()
            .map(|(id, keys)| id.heap_size() + keys.heap_size())
            .sum::<usize>()
            + p.owner
                .iter()
                .map(|(key, owner)| key.heap_size() + owner.heap_size())
                .sum::<usize>()
            + p.order.iter().map(HeapSize::heap_size).sum::<usize>()
            + p.tombstones.keys().map(HeapSize::heap_size).sum::<usize>()
            + p.tombstone_order
                .iter()
                .map(|(_, id)| id.heap_size())
                .sum::<usize>()
    }

    /// Deletions are remembered for their lifetime from the last receipt,
    /// and at most `MAX_REMEMBERED` of them.
    #[test]
    fn tombstones_are_bounded_in_time_and_number() {
        let t = |secs: i64| DateTime::from_timestamp(1_789_200_000 + secs, 0).unwrap();
        let mut p = Produced::default();
        p.bury("c/a", t(0), t(0));
        p.bury("c/b", t(0), t(5));
        p.bury("c/a", t(-3), t(10));
        assert_eq!(p.held, walked(&p));
        assert!(p.is_buried("c/a", t(0)) && !p.is_buried("c/a", t(1)));
        p.expire_tombstones(t(6));
        assert!(p.is_buried("c/a", t(0)), "received again at 10");
        assert!(!p.is_buried("c/b", t(0)));
        assert_eq!(p.held, walked(&p));
        p.expire_tombstones(t(11));
        assert_eq!((p.held, p.tombstones.len()), (0, 0));
        for i in 0..MAX_REMEMBERED + 2 {
            p.bury(&format!("c/{i}"), t(0), t(0));
        }
        assert_eq!(p.tombstones.len(), MAX_REMEMBERED);
        assert!(!p.is_buried("c/1", t(0)) && p.is_buried("c/2", t(0)));

        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        assert_eq!(src.tombstone_lifetime(), chrono::Duration::hours(1));
    }

    /// The deletion index's estimate (#1307) follows records, take-overs of
    /// a key by a later `data_id` and deletions, as a full walk would.
    #[test]
    fn deletion_index_bytes_follow_every_change() {
        let t = |h: u32| {
            use chrono::TimeZone;
            Utc.with_ymd_and_hms(2026, 10, 27, h, 0, 0).unwrap()
        };
        let keys = |ids: &[&str], h| -> Vec<(String, DateTime<Utc>)> {
            ids.iter().map(|id| (id.to_string(), t(h))).collect()
        };
        let mut p = Produced::default();
        assert_eq!((p.len(), p.heap_bytes()), (0, 0));
        p.record(
            "wis2/a".into(),
            keys(&["0-20000-0-02598", "0-20000-0-02974"], 6),
        );
        p.record(
            "wis2/b".into(),
            keys(&["0-20000-0-02974", "0-20000-0-01001"], 6),
        );
        p.record(
            "wis2/a".into(),
            keys(&["0-20000-0-02598", "0-20000-0-03005"], 7),
        );
        assert_eq!(p.held, walked(&p));
        assert_eq!(p.len(), 2);
        let full = p.heap_bytes();
        assert!(full > p.held);
        assert_eq!(p.forget("wis2/b").len(), 2);
        assert_eq!(p.held, walked(&p));
        assert!(p.heap_bytes() < full);
        p.forget("wis2/a");
        // Only the order queue's strings are left until they reach its front.
        assert_eq!(p.held, "wis2/a".len() + "wis2/b".len());
        assert_eq!(p.held, walked(&p));

        // The source publishes the index's size after each change.
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        assert_eq!(e.store_memory().deletion_index, Some((0, 0)));
        src.apply(
            &e,
            resolved(
                "se-smhi/a",
                Some(fixture("synop_se-smhi_20260912T0800Z.bufr")),
            ),
        );
        let (entries, bytes) = e.store_memory().deletion_index.unwrap();
        assert_eq!(entries, 1);
        assert_eq!(bytes, src.produced.lock().unwrap().heap_bytes() as u64);
        src.apply(&e, resolved("se-smhi/a", None));
        assert_eq!(e.store_memory().deletion_index.unwrap().0, 0);
    }

    #[test]
    fn deletion_of_a_superseded_data_id_leaves_the_replacing_row_alone() {
        // Two data_ids produce the same (station, time): the second replaces
        // the row and takes ownership; deleting the first must not remove it.
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        let smhi = fixture("synop_se-smhi_20260912T0800Z.bufr");
        src.apply(&e, resolved("first", Some(smhi.clone())));
        src.apply(&e, resolved("second", Some(smhi.clone())));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 1);
        {
            // Keyed by the centre-scoped data_id.
            let p = src.produced.lock().unwrap();
            assert!(p.by_data_id["se-smhi/first"].is_empty());
            assert_eq!(p.by_data_id["se-smhi/second"].len(), 1);
        }
        src.apply(&e, resolved("first", None));
        e.snapshot_if_dirty();
        assert_eq!(
            e.get_locations().unwrap().len(),
            1,
            "the live row belongs to 'second'"
        );
        src.apply(&e, resolved("second", None));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 0);
        assert!(src.produced.lock().unwrap().owner.is_empty());

        // The other order: deleting the owner removes the row; the stale
        // data_id's deletion is then a no-op.
        src.apply(&e, resolved("a", Some(smhi.clone())));
        src.apply(&e, resolved("b", Some(smhi)));
        src.apply(&e, resolved("b", None));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 0);
        src.apply(&e, resolved("a", None));
        assert!(src.produced.lock().unwrap().by_data_id.is_empty());
    }

    /// Several centres feed one collection: a deletion withdraws only the
    /// rows its own centre recorded under that `data_id`, however the other
    /// centre's notification names it.
    #[test]
    fn a_deletion_withdraws_only_what_its_own_centre_recorded() {
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        let smhi = fixture("synop_se-smhi_20260912T0800Z.bufr");
        src.apply(&e, resolved_from("se-smhi", "obs/a", Some(smhi.clone())));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 1);

        src.apply(&e, resolved_from("fi-fmi", "obs/a", None));
        e.snapshot_if_dirty();
        assert_eq!(
            e.get_locations().unwrap().len(),
            1,
            "another centre's deletion of the data_id leaves the row"
        );
        assert_eq!(src.produced.lock().unwrap().len(), 1);

        src.apply(&e, resolved_from("se-smhi", "obs/a", None));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 0);
        assert!(src.produced.lock().unwrap().by_data_id.is_empty());

        // A second centre reporting the same (station, time) takes the row
        // over, as a second data_id does: the first centre's deletion then
        // leaves it, the owner's removes it.
        src.apply(&e, resolved_from("se-smhi", "obs/a", Some(smhi.clone())));
        src.apply(&e, resolved_from("fi-fmi", "obs/b", Some(smhi)));
        src.apply(&e, resolved_from("se-smhi", "obs/a", None));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 1);
        src.apply(&e, resolved_from("fi-fmi", "obs/b", None));
        e.snapshot_if_dirty();
        assert_eq!(e.get_locations().unwrap().len(), 0);
    }

    /// The resolver can deliver a deletion before its document's download
    /// ends: the document then stays out, for its own centre and up to the
    /// deletion's `pubtime`.
    #[test]
    fn a_deletion_that_arrives_first_keeps_its_document_out() {
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        let smhi = fixture("synop_se-smhi_20260912T0800Z.bufr");
        let t0 = Utc::now();
        let at = |centre: &str, secs: i64, bytes: Option<Vec<u8>>| {
            let mut r = resolved_from(centre, "obs/a", bytes);
            r.notification.pubtime = t0 + chrono::Duration::seconds(secs);
            r
        };
        let held = || {
            e.snapshot_if_dirty();
            e.get_locations().unwrap().len()
        };
        src.apply(&e, at("se-smhi", 10, None));
        src.apply(&e, at("se-smhi", 0, Some(smhi.clone())));
        assert_eq!(held(), 0, "the deleted document stays out");
        // Another cache's copy of it, too.
        src.apply(&e, at("se-smhi", 10, Some(smhi.clone())));
        assert_eq!(held(), 0);
        // Another centre's document of that data_id is another document.
        src.apply(&e, at("fi-fmi", 0, Some(smhi.clone())));
        assert_eq!(held(), 1);
        src.apply(&e, at("fi-fmi", 1, None));
        assert_eq!(held(), 0);
        // Published again after its deletion, it is served.
        src.apply(&e, at("se-smhi", 20, Some(smhi)));
        assert_eq!(held(), 1);
    }

    #[test]
    fn failure_summary_orders_by_count_and_bounds_the_line() {
        assert_eq!(failure_summary(HashMap::new()), None);
        let mut f = HashMap::new();
        f.insert(("cy-dom".to_string(), FailureKind::NotBufr), 4);
        f.insert(("it-meteoam".to_string(), FailureKind::Truncated), 120);
        assert_eq!(
            failure_summary(f).as_deref(),
            Some("124 total — it-meteoam truncated=120, cy-dom not_bufr=4")
        );
        let many: HashMap<_, _> = (0..FAILURE_SUMMARY_TOP as u64 + 3)
            .map(|i| ((format!("c{i:02}"), FailureKind::Invalid), 100 - i))
            .collect();
        let line = failure_summary(many).unwrap();
        assert_eq!(line.matches("invalid=").count(), FAILURE_SUMMARY_TOP);
        assert!(line.ends_with(" (+3 more: 237)"), "{line}");
    }

    #[test]
    fn undecodable_payload_does_not_probe_and_warns_once_per_centre() {
        // A valid BUFR message whose first descriptor is the unassigned
        // 3-63-255: `decode()` yields one per-message failure, no reports.
        let mut bad = fixture("synop_se-smhi_20260912T0800Z.bufr");
        let s3 = 8 + u32::from_be_bytes([0, bad[8], bad[9], bad[10]]) as usize;
        bad[s3 + 7] = 0xFF;
        bad[s3 + 8] = 0xFF;
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        src.apply(&e, resolved("se-smhi/bad1", Some(bad.clone())));
        src.apply(&e, resolved("se-smhi/bad2", Some(bad)));
        src.apply(&e, resolved("se-smhi/junk", Some(b"not bufr".to_vec())));
        assert!(
            !e.is_loaded(),
            "failures alone must not mark the feed probed"
        );
        assert_eq!(e.health.files_total.load(Ordering::Relaxed), 3);
        assert_eq!(e.health.decode_failures_total(), 3);
        assert_eq!(e.health.decode_failures(FailureKind::UnknownDescriptor), 2);
        assert_eq!(e.health.decode_failures(FailureKind::NotBufr), 1);
        // Two kinds from one centre: one warning each, however many repeat.
        assert_eq!(src.warned.lock().unwrap().len(), 2);
        // Every failure is counted for the hourly summary, which drains.
        {
            let failures = src.failures.lock().unwrap();
            assert_eq!(
                failures[&("se-smhi".to_string(), FailureKind::UnknownDescriptor)],
                2
            );
        }
        src.log_failure_summary("test");
        assert!(src.failures.lock().unwrap().is_empty());
        // One decoded report flips it.
        src.apply(
            &e,
            resolved(
                "se-smhi/good",
                Some(fixture("synop_se-smhi_20260912T0800Z.bufr")),
            ),
        );
        assert!(e.is_loaded());
    }

    /// #1043: a NIL bulletin is the centre's word that it has no report to
    /// send. It is counted on its own, never as a decode failure: no WARN,
    /// nothing for the hourly summary. It decodes no report either, so it
    /// does not mark the feed probed.
    #[test]
    fn nil_bulletin_is_neither_a_failure_nor_a_warning() {
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        src.apply(&e, resolved("cy/nil", Some(b"NIL".to_vec())));
        src.apply(&e, resolved("cy/nil-crlf", Some(b"NIL\r\r\n".to_vec())));
        assert_eq!(e.health.files_total.load(Ordering::Relaxed), 2);
        assert_eq!(e.health.nil_bulletins_total.load(Ordering::Relaxed), 2);
        assert_eq!(e.health.decode_failures_total(), 0);
        assert!(src.warned.lock().unwrap().is_empty());
        assert!(src.failures.lock().unwrap().is_empty());
        assert!(src.produced.lock().unwrap().by_data_id.is_empty());
        assert!(!e.is_loaded());
        // Other text without BUFR magic is still a `not_bufr` failure.
        src.apply(&e, resolved("cy/text", Some(b"NIL=".to_vec())));
        assert_eq!(e.health.decode_failures(FailureKind::NotBufr), 1);
        assert_eq!(src.warned.lock().unwrap().len(), 1);
    }

    #[test]
    fn live_status_state_machine() {
        let e = engine();
        let Source::Wis2(src) = e.source() else {
            panic!()
        };
        // Warm: the store began filling longer than `warmup` (PT1H) ago.
        src.mark_filling(Utc::now() - chrono::Duration::hours(2));
        let status = Arc::new(Status::new());
        src.status.store(Arc::new(Some(status.clone())));
        // Connected but no SUBACK yet.
        status.set_connected();
        assert_eq!(
            src.live_status(&e.health, 0, Utc::now()),
            LiveStatus::Degraded {
                reason: "WIS2 subscription not acknowledged"
            }
        );
        status.set_subscribed();
        assert_eq!(
            src.live_status(&e.health, 0, Utc::now()),
            LiveStatus::Degraded {
                reason: "waiting for first WIS2 notification"
            }
        );
        // Notifications flowing but nothing decoded yet is not Ready.
        status.record_accepted(1);
        assert_eq!(
            src.live_status(&e.health, 0, Utc::now()),
            LiveStatus::Degraded {
                reason: "no BUFR reports decoded from WIS2 yet"
            }
        );
        e.health.mark_probed();
        assert_eq!(src.live_status(&e.health, 0, Utc::now()), LiveStatus::Ready);
        // A short disconnect keeps serving; a long one degrades.
        status.set_disconnected();
        assert_eq!(src.live_status(&e.health, 0, Utc::now()), LiveStatus::Ready);
        let long = Wis2Source::new(
            Wis2Config {
                degrade_after_secs: 1,
                ..src.config.clone()
            },
            chrono::Duration::hours(2),
            src.warmup(),
        );
        long.status.store(Arc::new(Some(status.clone())));
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(
            long.live_status(&e.health, 0, Utc::now()),
            LiveStatus::Degraded {
                reason: "WIS2 broker disconnected"
            }
        );
        // Stale feed: reconnect, but the last message is older than stale_after.
        status.set_connected();
        status.set_subscribed();
        let stale = Wis2Source::new(
            src.config.clone(),
            chrono::Duration::seconds(0),
            src.warmup(),
        );
        stale.status.store(Arc::new(Some(status.clone())));
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(
            stale.live_status(&e.health, 0, Utc::now()),
            LiveStatus::Degraded {
                reason: "no WIS2 notification within stale_after"
            }
        );
    }
}
