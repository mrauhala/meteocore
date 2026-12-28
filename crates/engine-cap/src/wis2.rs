//! WIS2 push source: CAP alerts accumulated from Global Broker notifications.
//!
//! Unlike the directory and feed sources, which re-list everything on every
//! poll, WIS2 only ever tells us about *new* documents. The source therefore
//! keeps an in-memory accumulator of every alert seen, keyed by CAP
//! `(sender, identifier)`, and hands the catalog a snapshot of it. Two things the
//! pull sources get for free have to be explicit here:
//!
//! - **eviction** — an alert leaves the accumulator once every info's
//!   validity end (`<expires>`, else onset + `default_ttl`, else receipt +
//!   [`FALLBACK_LIFETIME`]) is more than `retention_grace` in the past, or when
//!   a `rel=deletion` notification names its `data_id`; past a hard
//!   `max_alerts` cap, not-yet-active alerts go first, then the lowest
//!   severity, then the oldest received (#805);
//! - **geometry** — MeteoAlarm's CAP documents are geocode-only, but its
//!   notifications carry a `rel=geometry` link to the exact zone polygon
//!   (one notification per alert × info × area, with 0-based `indexInfo` /
//!   `indexArea`). With `geometry_links` the polygon is fetched and attached
//!   to that area as a [`CapAreaHint`]; `bbox_fallback` uses the
//!   notification's own bbox for areas that still have none.
//!
//! Update / Cancel are applied **at ingest**: the identifiers an `Update` or
//! `Cancel` references are withdrawn from the accumulator immediately (with a
//! tombstone at the message's `pubtime`, so a late copy of the withdrawn
//! document from another Global Cache cannot resurrect it while a genuinely
//! newer re-issue can), and a `Cancel`/`Ack`/`Error` is never stored — a
//! non-renderable message has no validity of its own, and keeping it around
//! for the 7-day fallback would let it suppress a re-issued identifier long
//! after the alert it targeted was gone. `supersede::resolve_references`
//! runs on rebuilds for directory/feed sources; WIS2 does not reapply old
//! references after ingestion, since a newer publication may have reissued them.
//!
//! Every record is bound to the centre-id of the topic its notification
//! came on ([`Notification::centre`]), the one producer identity the WIS2
//! channel carries: a collection may subscribe several centres, or a `+`
//! centre level. A deletion withdraws only alerts the same centre published
//! under that `data_id`; an alert reusing a held `(sender, identifier)`
//! replaces it only from the centre that holds it; an Update/Cancel
//! withdraws only messages held from its own centre; and every tombstone
//! binds only its own centre's later notifications. A record restored from a
//! snapshot written before centres were recorded has none and belongs to
//! every centre, as it did, until its next revision records one.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use ds_core::feature::Geometry;
use ds_core::health::WarmupCause;
use ds_wis2::{Fetcher, Notification, Payload, Resolved};

use crate::catalog::{build_window, geometry_fingerprint};
use crate::parser::{parse_document, CapAlert, CapAreaHint, HintPart};
use crate::supersede::{
    accepts_status, is_renderable, references_withdrawn_by, AlertKey, MessageKey,
};

/// Alerts with no computable validity end are kept this long after receipt.
pub const FALLBACK_LIFETIME: Duration = Duration::days(7);
/// Largest `rel=geometry` document fetched (a single zone polygon).
const MAX_GEOMETRY_BYTES: usize = 4 * 1024 * 1024;
/// Notification `geometry` is a bbox; the fetched polygon must fit inside it
/// (with this tolerance in degrees) or the hint is discarded — guards against
/// mis-keyed `indexInfo`/`indexArea` on the producer side.
const HINT_BBOX_TOLERANCE_DEG: f64 = 0.05;

#[derive(Debug, Clone)]
pub struct Wis2SourceConfig {
    /// Collection id, for log lines.
    pub label: String,
    pub status_filter: Vec<String>,
    pub retention_grace: Duration,
    pub max_alerts: usize,
    pub geometry_links: bool,
    pub bbox_fallback: bool,
    pub default_ttl: Option<Duration>,
}

#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) alert: CapAlert,
    /// When the *current* content arrived — refreshed by every in-place
    /// revision, so the 7-day fallback lifetime and the `max_alerts` age
    /// order follow the source's latest affirmation, not first sighting.
    pub(crate) received: DateTime<Utc>,
    pub(crate) pubtime: DateTime<Utc>,
    /// The `data_id` whose document currently holds this alert's content. A
    /// `rel=deletion` withdraws the alert only when it names this one — a
    /// deletion of an older revision (superseded in place by a newer
    /// `data_id`) must not remove the newer content.
    pub(crate) current_data_id: String,
    /// The centre-id whose notification holds the current content: only
    /// that centre's notifications revise, delete or withdraw it. `None`
    /// for an alert restored from a snapshot written before centres were
    /// recorded, which every centre may act on until a revision records
    /// one.
    pub(crate) centre: Option<String>,
}

impl Entry {
    /// Whether `centre`'s notifications may act on this alert.
    fn owned_by(&self, centre: &str) -> bool {
        self.centre.as_deref().is_none_or(|c| c == centre)
    }
}

/// Ordering uses source publication time; retention uses receipt time so a
/// broker backlog does not immediately expire freshly received tombstones.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Tombstone {
    pub(crate) pubtime: DateTime<Utc>,
    pub(crate) received: DateTime<Utc>,
    /// Validity end of what was withdrawn, once known: until then, plus
    /// `retention_grace`, a copy delivered late would be a held alert again
    /// (#1612). `None` for a withdrawal of something not received yet, or
    /// without a validity end.
    pub(crate) valid_until: Option<DateTime<Utc>>,
}

/// A tombstone's key with the centre-id whose notification withdrew it: it
/// binds only that centre's later notifications. `None` for one restored
/// from a snapshot written before centres were recorded, which binds every
/// centre's, as it did when it was written.
pub(crate) type Scoped<K> = (Option<String>, K);

/// The newest withdrawal of `key` that binds `centre`'s notifications: its
/// own centre's, or one without a centre.
fn withdrawn_at<K: Eq + std::hash::Hash + Clone>(
    map: &HashMap<Scoped<K>, Tombstone>,
    centre: &str,
    key: &K,
) -> Option<DateTime<Utc>> {
    if map.is_empty() {
        return None;
    }
    let own = map.get(&(Some(centre.to_owned()), key.clone()));
    let any = map.get(&(None, key.clone()));
    own.into_iter().chain(any).map(|t| t.pubtime).max()
}

/// Everything the accumulator carries across a restart (#1000): the held
/// alerts with their hints, both tombstone maps, and when and why this
/// accumulator's fill began. The `data_id` index is derived from the
/// alerts, so it is rebuilt rather than stored. `crate::persist` encodes
/// it; [`Wis2CapSource::export`] / [`Wis2CapSource::restore`] move it in
/// and out under the accumulator lock.
#[derive(Debug, Clone, Default)]
pub(crate) struct AccumulatorState {
    pub(crate) entries: Vec<Entry>,
    pub(crate) tombstones: Vec<(Scoped<MessageKey>, Tombstone)>,
    pub(crate) data_tombstones: Vec<(Scoped<String>, Tombstone)>,
    /// See [`Wis2CapSource::filling_since`].
    pub(crate) filling_since: Option<DateTime<Utc>>,
    /// See [`Wis2CapSource::warmup_cause`].
    pub(crate) warmup_cause: WarmupCause,
}

/// What [`Wis2CapSource::restore`] kept and dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RestoreSummary {
    pub(crate) alerts: usize,
    /// Past validity end + `retention_grace` at restore time.
    pub(crate) expired: usize,
    /// Rejected by the current `status_filter`.
    pub(crate) filtered: usize,
    /// Hints the current `geometry_links` / `bbox_fallback` no longer allow.
    pub(crate) hints_dropped: usize,
    /// Over the parser's per-document budget (`parser::check_budget`): a
    /// snapshot an older build wrote may hold one.
    pub(crate) over_budget: usize,
    pub(crate) tombstones: usize,
}

/// `filling_since` sentinel: the subscription has not come up yet.
const NOT_FILLING: i64 = i64::MIN;

fn remember<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, Tombstone>,
    key: K,
    pubtime: DateTime<Utc>,
    valid_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    let t = map.entry(key).or_insert(Tombstone {
        pubtime,
        received: now,
        valid_until,
    });
    t.pubtime = t.pubtime.max(pubtime);
    t.received = now;
    t.valid_until = t.valid_until.max(valid_until);
}

/// A copy of what `key` withdrew arrived and states its validity end: keep
/// the tombstones that keep it out that long. Whether one was extended.
fn extend_tombstones<K: Eq + std::hash::Hash + Clone>(
    map: &mut HashMap<Scoped<K>, Tombstone>,
    centre: &str,
    key: &K,
    valid_until: Option<DateTime<Utc>>,
) -> bool {
    let mut extended = false;
    for scope in [Some(centre.to_owned()), None] {
        if let Some(t) = map.get_mut(&(scope, key.clone())) {
            extended |= valid_until > t.valid_until;
            t.valid_until = t.valid_until.max(valid_until);
        }
    }
    extended
}

/// Forget the tombstones that have nothing left to keep out: past an hour
/// (`grace` if longer) since receipt, and past the withdrawn alert's own
/// validity end plus `grace` where that is known.
fn prune_tombstones<K: Eq + std::hash::Hash + Clone>(
    map: &mut HashMap<K, Tombstone>,
    now: DateTime<Utc>,
    grace: Duration,
) {
    let lifetime = grace.max(Duration::hours(1));
    map.retain(|_, t| {
        t.received + lifetime >= now || t.valid_until.is_some_and(|end| end + grace >= now)
    });
    // Same cadence as the alert cap: bound retained withdrawal history even
    // for a feed that only sends cancellations/deletions of unknown objects.
    const MAX_TOMBSTONES: usize = 100_000;
    if map.len() > MAX_TOMBSTONES {
        let mut oldest: Vec<_> = map.iter().map(|(k, t)| (t.received, k.clone())).collect();
        oldest.sort_by_key(|(received, _)| *received);
        for (_, key) in oldest.into_iter().take(map.len() - MAX_TOMBSTONES) {
            map.remove(&key);
        }
    }
}

#[derive(Debug, Default)]
struct Accumulator {
    alerts: HashMap<AlertKey, Entry>,
    /// Full message identity, with the centre that withdrew it →
    /// withdrawal ordering and receipt-time retention.
    tombstones: HashMap<Scoped<MessageKey>, Tombstone>,
    /// Deleted `data_id`s, with the centre that deleted them.
    data_tombstones: HashMap<Scoped<String>, Tombstone>,
    /// data_id → identifiers whose *current* content that document holds (a
    /// document may carry several `<alert>`s). Invariant: exactly the
    /// `(entry.current_data_id, identifier)` pairs of `alerts` — every path
    /// that drops or re-homes an entry unindexes it, so the index cannot
    /// outgrow the alert set.
    data_id_index: HashMap<String, Vec<AlertKey>>,
}

impl ds_core::heap::HeapSize for Entry {
    fn heap_size(&self) -> usize {
        self.alert.heap_size() + self.current_data_id.heap_size() + self.centre.heap_size()
    }
}

impl ds_core::heap::HeapSize for Tombstone {
    fn heap_size(&self) -> usize {
        0
    }
}

impl Accumulator {
    /// The estimated heap the accumulator holds (#1307): its maps' tables,
    /// the held alerts with their hints (a part several areas share counted
    /// once), the tombstones and the `data_id` index.
    fn heap_bytes(&self) -> u64 {
        use ds_core::heap::HeapSize;
        let total = self.alerts.heap_size()
            + self.tombstones.heap_size()
            + self.data_tombstones.heap_size()
            + self.data_id_index.heap_size();
        let shared = crate::memory::shared_hint_bytes(self.alerts.values().map(|e| &e.alert));
        total.saturating_sub(shared) as u64
    }

    /// Drop `identifier` from `data_id`'s index entry (and the entry itself
    /// once empty).
    fn unindex(&mut self, data_id: &str, identifier: &AlertKey) {
        if let Some(idents) = self.data_id_index.get_mut(data_id) {
            idents.retain(|id| id != identifier);
            if idents.is_empty() {
                self.data_id_index.remove(data_id);
            }
        }
    }

    /// Remove an alert and its index entry; `Some(entry)` when it was held.
    fn remove_alert(&mut self, identifier: &AlertKey) -> Option<Entry> {
        let entry = self.alerts.remove(identifier)?;
        self.unindex(&entry.current_data_id, identifier);
        Some(entry)
    }
}

/// Ingest-side counters surfaced through `/metrics`.
#[derive(Debug, Default)]
pub struct Wis2SourceStats {
    pub documents_ingested: AtomicU64,
    pub documents_rejected: AtomicU64,
    pub deletions: AtomicU64,
    pub hints_attached: AtomicU64,
    pub hints_rejected: AtomicU64,
    pub evicted: AtomicU64,
    /// Of `evicted`, alerts still valid when the `max_alerts` cap removed
    /// them (#805): each is a warning missing from the map and `/items`.
    pub evicted_valid: AtomicU64,
    /// Whether the last snapshot had to evict still-valid alerts; the
    /// collection reports `degraded` meanwhile.
    pub over_capacity: AtomicBool,
    /// Identifiers withdrawn at ingest by an Update/Cancel `<references>`.
    pub superseded: AtomicU64,
    /// Alerts held right now (kept in step with the accumulator so
    /// `/metrics` never takes the accumulator lock from a request worker).
    pub held: AtomicUsize,
    /// The accumulator's estimated heap bytes as of the last rebuild
    /// ([`Wis2CapSource::snapshot`], #1307): computed there, where every
    /// held alert is walked anyway, never per `/metrics` scrape.
    pub heap_bytes: AtomicU64,
}

pub struct Wis2CapSource {
    cfg: Wis2SourceConfig,
    acc: Mutex<Accumulator>,
    dirty: AtomicBool,
    /// Bumped by every change to the accumulator, including evictions — the
    /// state snapshot (#1000) is rewritten only when it moved.
    revision: AtomicU64,
    /// Unix millis of [`Self::filling_since`], or [`NOT_FILLING`].
    filling_since: AtomicI64,
    /// [`Self::warmup_cause`] is [`WarmupCause::LongOutage`].
    after_outage: AtomicBool,
    /// Set by [`Self::seal`], under the accumulator lock: notifications
    /// are no longer applied.
    sealed: AtomicBool,
    /// The WCMP2 records notifications name (#1356).
    pub(crate) records: ds_wis2::RecordLearner,
    pub stats: Wis2SourceStats,
}

impl Wis2CapSource {
    pub fn new(cfg: Wis2SourceConfig) -> Self {
        Wis2CapSource {
            cfg,
            acc: Mutex::new(Accumulator::default()),
            dirty: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            filling_since: AtomicI64::new(NOT_FILLING),
            after_outage: AtomicBool::new(false),
            sealed: AtomicBool::new(false),
            records: ds_wis2::RecordLearner::default(),
            stats: Wis2SourceStats::default(),
        }
    }

    /// Whether anything changed since the last [`Self::take_dirty`].
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// Something changed: rebuild the catalog, rewrite the snapshot.
    fn touch(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.dirty.store(true, Ordering::Release);
    }

    /// The accumulator's change counter (see [`Self::touch`]).
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// When this accumulator began filling: the first time the broker
    /// subscription was up after a cold start, or after a restore that
    /// restarted the warm-up (a snapshot older than the warm-up). Carried
    /// across restarts by the snapshot, so a restart while still warming up
    /// does not reset — or skip — the warm-up (`CapEngine::live_health`).
    /// `None` until the subscription first comes up.
    pub fn filling_since(&self) -> Option<DateTime<Utc>> {
        match self.filling_since.load(Ordering::Acquire) {
            NOT_FILLING => None,
            millis => DateTime::from_timestamp_millis(millis),
        }
    }

    /// Why the current warm-up runs (see [`Self::filling_since`]): an empty
    /// start, or a restore after the server was down longer than the
    /// warm-up. Carried in the snapshot with the clock.
    pub fn warmup_cause(&self) -> WarmupCause {
        if self.after_outage.load(Ordering::Acquire) {
            WarmupCause::LongOutage
        } else {
            WarmupCause::ColdStart
        }
    }

    /// The subscription is up: start the warm-up clock unless it already
    /// runs (a later reconnect does not restart it).
    pub fn mark_filling(&self, now: DateTime<Utc>) {
        if self
            .filling_since
            .compare_exchange(
                NOT_FILLING,
                now.timestamp_millis(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            // Persist the clock even if nothing else arrives.
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Whether `e` is past its validity end (else receipt +
    /// [`FALLBACK_LIFETIME`]) plus `retention_grace` at `now`.
    fn is_expired(&self, e: &Entry, now: DateTime<Utc>) -> bool {
        let end =
            validity_end(&e.alert, self.cfg.default_ttl).unwrap_or(e.received + FALLBACK_LIFETIME);
        end + self.cfg.retention_grace < now
    }

    /// Apply no further notifications (#1036): the engine is shut down, and
    /// its flush — or, on a reload, the engine that replaces it — takes
    /// what the accumulator holds now. Set under the accumulator lock, which
    /// every apply holds while it checks, so an apply lands either before
    /// the seal or not at all, never after a later [`Self::export`].
    pub(crate) fn seal(&self) {
        let _acc = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        self.sealed.store(true, Ordering::Relaxed);
    }

    /// A copy of everything a snapshot holds (#1000). Clones under the
    /// accumulator lock — geometry is `Arc`-shared — so the encoding and the
    /// file write happen outside it.
    pub(crate) fn export(&self) -> AccumulatorState {
        let acc = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        AccumulatorState {
            entries: acc.alerts.values().cloned().collect(),
            tombstones: acc
                .tombstones
                .iter()
                .map(|(k, t)| (k.clone(), *t))
                .collect(),
            data_tombstones: acc
                .data_tombstones
                .iter()
                .map(|(k, t)| (k.clone(), *t))
                .collect(),
            filling_since: self.filling_since(),
            warmup_cause: self.warmup_cause(),
        }
    }

    /// Replace the accumulator with a restored snapshot (#1000), applying
    /// the current config to it: alerts past validity + grace at `now`
    /// (expired while the server was down), those the `status_filter`
    /// rejects and those over the parser's per-document budget are
    /// dropped, so are hints `geometry_links` / `bbox_fallback`
    /// no longer allow; tombstones are pruned like on every rebuild. The
    /// `data_id` index is rebuilt from the alerts. `max_alerts` applies at
    /// the next rebuild, as always. The warm-up clock and its cause are
    /// taken as given: the caller decides whether the warm-up restarts.
    pub(crate) fn restore(&self, state: AccumulatorState, now: DateTime<Utc>) -> RestoreSummary {
        let mut summary = RestoreSummary::default();
        let mut acc = Accumulator::default();
        for mut entry in state.entries {
            if !accepts_status(&entry.alert, &self.cfg.status_filter) {
                summary.filtered += 1;
                continue;
            }
            if self.is_expired(&entry, now) {
                summary.expired += 1;
                continue;
            }
            // Checked alone, as the parser checks each alert of a document
            // too, so a restart keeps everything the parser accepted.
            if let Err(e) = crate::parser::check_budget(std::slice::from_ref(&entry.alert)) {
                tracing::warn!(
                    "[{}] cap/wis2: restored alert from {} dropped: {e}",
                    self.cfg.label,
                    entry.current_data_id
                );
                summary.over_budget += 1;
                continue;
            }
            for area in entry
                .alert
                .infos
                .iter_mut()
                .flat_map(|info| info.areas.iter_mut())
            {
                let allowed = area.hint_geometry.as_ref().map(|h| match h.source {
                    "bbox" => self.cfg.bbox_fallback,
                    _ => self.cfg.geometry_links,
                });
                if allowed == Some(false) {
                    area.hint_geometry = None;
                    summary.hints_dropped += 1;
                }
            }
            let key = AlertKey::of(&entry.alert);
            match acc.alerts.get(&key) {
                Some(held) if held.pubtime >= entry.pubtime => {}
                _ => {
                    acc.alerts.insert(key, entry);
                }
            }
        }
        for (key, entry) in &acc.alerts {
            acc.data_id_index
                .entry(entry.current_data_id.clone())
                .or_default()
                .push(key.clone());
        }
        acc.tombstones = state.tombstones.into_iter().collect();
        acc.data_tombstones = state.data_tombstones.into_iter().collect();
        prune_tombstones(&mut acc.tombstones, now, self.cfg.retention_grace);
        prune_tombstones(&mut acc.data_tombstones, now, self.cfg.retention_grace);
        summary.alerts = acc.alerts.len();
        summary.tombstones = acc.tombstones.len() + acc.data_tombstones.len();
        let mut held = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        *held = acc;
        self.stats.held.store(held.alerts.len(), Ordering::Relaxed);
        drop(held);
        self.filling_since.store(
            state
                .filling_since
                .map_or(NOT_FILLING, |t| t.timestamp_millis()),
            Ordering::Release,
        );
        self.after_outage.store(
            state.warmup_cause == WarmupCause::LongOutage,
            Ordering::Release,
        );
        self.touch();
        summary
    }

    /// Alerts currently held (before eviction). Lock-free: read from the
    /// request-serving runtime by `/metrics`.
    pub fn len(&self) -> usize {
        self.stats.held.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn index_len(&self) -> usize {
        self.acc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .data_id_index
            .len()
    }

    /// Test oracle for the `data_id_index` invariant: the index holds exactly
    /// the `(current_data_id, identifier)` pairs of the held alerts.
    #[cfg(test)]
    pub(crate) fn assert_index_consistent(&self) {
        let acc = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        let mut expected: Vec<(String, AlertKey)> = acc
            .alerts
            .iter()
            .map(|(id, e)| (e.current_data_id.clone(), id.clone()))
            .collect();
        expected.sort();
        let mut actual: Vec<(String, AlertKey)> = acc
            .data_id_index
            .iter()
            .flat_map(|(d, ids)| ids.iter().map(move |i| (d.clone(), i.clone())))
            .collect();
        actual.sort();
        assert_eq!(actual, expected, "data_id_index drifted from the alert set");
        assert!(
            acc.data_id_index.values().all(|v| !v.is_empty()),
            "empty index entry left behind"
        );
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Apply one resolved notification. `fetcher` is used for the optional
    /// `rel=geometry` hint download; `now` is injectable for tests.
    pub async fn apply(&self, r: Resolved, fetcher: &Fetcher, label: &str) {
        self.apply_at(r, fetcher, label, Utc::now()).await;
    }

    pub async fn apply_at(&self, r: Resolved, fetcher: &Fetcher, label: &str, now: DateTime<Utc>) {
        let hint = self.resolve_hint(&r, fetcher, label).await;
        self.apply_with_hint(r, hint, label, now);
    }

    /// The network half of [`Self::apply`]: download the `rel=geometry` hint
    /// this notification names (when `geometry_links` is on and there is a
    /// document to attach it to). Separated from the accumulator update so
    /// the engine can overlap several downloads and still apply
    /// notifications in arrival order.
    pub async fn resolve_hint(
        &self,
        r: &Resolved,
        fetcher: &Fetcher,
        label: &str,
    ) -> Option<(usize, usize, CapAreaHint)> {
        if self.cfg.geometry_links && r.payload.is_some() {
            self.fetch_hint(&r.notification, fetcher, label).await
        } else {
            None
        }
    }

    /// [`Self::apply_at`] with the `rel=geometry` hint already resolved
    /// (`(indexInfo, indexArea, hint)`); the network-free core, also used by
    /// tests.
    pub fn apply_with_hint(
        &self,
        r: Resolved,
        hint: Option<(usize, usize, CapAreaHint)>,
        label: &str,
        now: DateTime<Utc>,
    ) {
        let n = r.notification;
        // Every ordering decision here compares pubtimes: one stated past
        // the skew would order ahead of every later notification. The
        // pipeline's duplicate filter already drops it at receipt, which
        // is never later than `now`.
        if n.pubtime_ahead_of(now) {
            tracing::debug!(
                "[{label}] cap/wis2: {} ignored: pubtime {} is ahead of the clock",
                n.data_id,
                n.pubtime
            );
            return;
        }
        // A sealed source belongs to a replaced or removed collection.
        if !self.sealed.load(Ordering::Relaxed) {
            self.records.learn(&self.cfg.label, &n);
        }
        // The producer every decision below is bound to.
        let centre = n.centre();
        let Some(payload) = r.payload else {
            // Tombstone in pubtime space like every other ordering decision
            // here: a QoS-1 backlog replays a deletion and a later re-issue
            // within the same wall-clock instant, and the re-issue must win.
            self.delete(&n.data_id, centre, n.pubtime, now);
            return;
        };
        let alerts = match parse_payload(&payload, &n.data_id) {
            Ok(a) => a,
            Err(e) => {
                self.stats
                    .documents_rejected
                    .fetch_add(1, Ordering::Relaxed);
                tracing::warn!("[{label}] cap/wis2: {} rejected: {e}", n.data_id);
                return;
            }
        };
        // Which (info, area) the notification is about, when it says.
        let bbox_scope = match (n.extra_u64("indexInfo"), n.extra_u64("indexArea")) {
            (Some(i), Some(a)) => Some((i as usize, a as usize)),
            _ => None,
        };
        let bbox_hint = if self.cfg.bbox_fallback {
            n.geometry
                .as_ref()
                .and_then(|g| g.bbox())
                .map(|b| CapAreaHint::single(HintPart::Content(0), bbox_polygon(b), "bbox"))
        } else {
            None
        };

        // A notification's hints (`indexInfo`/`indexArea`, its bbox) describe
        // ONE alert. A document carrying several `<alert>`s makes them
        // ambiguous — the same (info, area) position exists in each — so
        // hints are only applied to single-alert documents.
        let (hint, bbox_hint, bbox_scope) = if alerts.len() == 1 {
            (hint, bbox_hint, bbox_scope)
        } else {
            if hint.is_some() || bbox_hint.is_some() {
                self.stats.hints_rejected.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    "[{label}] cap/wis2: {} carries {} alerts — geometry hints ignored (ambiguous)",
                    n.data_id,
                    alerts.len()
                );
            }
            (None, None, None)
        };
        let mut acc = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        if self.sealed.load(Ordering::Relaxed) {
            return;
        }
        if withdrawn_at(&acc.data_tombstones, centre, &n.data_id).is_some_and(|t| n.pubtime <= t) {
            let end = alerts
                .iter()
                .filter_map(|a| validity_end(a, self.cfg.default_ttl))
                .max();
            if extend_tombstones(&mut acc.data_tombstones, centre, &n.data_id, end) {
                // Only the snapshot is behind: no alert changed.
                self.revision.fetch_add(1, Ordering::AcqRel);
            }
            return;
        }
        let mut contributed: Vec<AlertKey> = Vec::new();
        for mut alert in alerts {
            // Filtering must precede duplicate selection and every withdrawal.
            if !accepts_status(&alert, &self.cfg.status_filter) {
                continue;
            }
            let identifier = AlertKey::of(&alert);
            let message = MessageKey::of(&alert);
            if withdrawn_at(&acc.tombstones, centre, &message).is_some_and(|t| n.pubtime <= t) {
                let end = validity_end(&alert, self.cfg.default_ttl);
                extend_tombstones(&mut acc.tombstones, centre, &message, end);
                continue;
            }
            // A held identifier belongs to the centre that holds it: another
            // centre's alert under it neither replaces it nor is held.
            let held = acc.alerts.get(&identifier);
            let foreign = held.is_some_and(|e| !e.owned_by(centre));
            let stale = held.is_some_and(|e| e.owned_by(centre) && e.pubtime > n.pubtime);
            if !stale {
                for withdrawn in references_withdrawn_by(&alert) {
                    // A delayed cancellation must not remove a newer reissue,
                    // another sender's message with the same identifier, or a
                    // message another centre holds.
                    let current = acc.alerts.get(&withdrawn.alert).is_some_and(|e| {
                        e.owned_by(centre)
                            && MessageKey::of(&e.alert) == withdrawn
                            && e.pubtime <= n.pubtime
                    });
                    let mut end = None;
                    if current {
                        end = acc
                            .remove_alert(&withdrawn.alert)
                            .and_then(|e| validity_end(&e.alert, self.cfg.default_ttl));
                        self.stats.superseded.fetch_add(1, Ordering::Relaxed);
                    }
                    remember(
                        &mut acc.tombstones,
                        (Some(centre.to_owned()), withdrawn),
                        n.pubtime,
                        end,
                        now,
                    );
                }
            }
            if !is_renderable(alert.msg_type.as_deref()) {
                self.stats
                    .documents_ingested
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if foreign {
                tracing::debug!(
                    "[{label}] cap/wis2: {} from {centre} ignored: alert '{}' is held from \
                     another centre",
                    n.data_id,
                    alert.identifier
                );
                continue;
            }
            // Attach this notification's hints to the freshly parsed
            // document BEFORE it meets the stored copy: `merge_hints` below
            // treats a bbox as replaceable and an exact polygon as final, so
            // attaching first is what lets (a) an exact hint held from an
            // earlier per-area notification beat this one's bbox and (b) a
            // newer revision's bbox replace the previous revision's — a
            // bbox attached only after the merge would find the old one
            // already carried forward and stick to it forever.
            if let Some((info_idx, area_idx, h)) = &hint {
                if let Some(area) = alert
                    .infos
                    .get_mut(*info_idx)
                    .and_then(|i| i.areas.get_mut(*area_idx))
                {
                    area.hint_geometry = Some(h.clone());
                    self.stats.hints_attached.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.stats.hints_rejected.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        "[{label}] cap/wis2: {} hint index ({info_idx},{area_idx}) out of range",
                        alert.identifier
                    );
                }
            }
            // Bbox fallback: scoped to the one area the notification
            // describes when it says which (MeteoAlarm's indexInfo /
            // indexArea); a notification for a whole document may fill every
            // geometry-less area. Never over the exact hint attached above.
            if let Some(b) = &bbox_hint {
                let targets: Vec<&mut crate::parser::CapArea> = match bbox_scope {
                    Some((i, a)) => alert
                        .infos
                        .get_mut(i)
                        .and_then(|info| info.areas.get_mut(a))
                        .into_iter()
                        .collect(),
                    None => alert
                        .infos
                        .iter_mut()
                        .flat_map(|info| info.areas.iter_mut())
                        .collect(),
                };
                for area in targets {
                    if area.hint_geometry.is_none() {
                        area.hint_geometry = Some(b.clone());
                    }
                }
            }
            let holds_current = match acc.alerts.get_mut(&identifier) {
                Some(existing) if existing.pubtime > n.pubtime => {
                    // Older revision arriving late: keep the newer document but
                    // still merge any per-area hints it carried. This document
                    // is not the current content, so it is not indexed for
                    // the identifier — a deletion naming it has nothing to
                    // withdraw.
                    merge_hints(&mut existing.alert, &alert);
                    false
                }
                Some(existing) => {
                    // Same or newer revision (MeteoAlarm sends one notification
                    // per area for the same XML): merge hints from the stored
                    // copy into the new one so earlier areas keep theirs.
                    merge_hints(&mut alert, &existing.alert);
                    let previous =
                        std::mem::replace(&mut existing.current_data_id, n.data_id.clone());
                    existing.alert = alert;
                    existing.pubtime = n.pubtime;
                    // Records the centre of an alert restored without one.
                    existing.centre = Some(centre.to_owned());
                    // The source just re-affirmed this alert: its fallback
                    // lifetime and max_alerts age restart here.
                    existing.received = now;
                    // The superseded revision's index entry is dead for this
                    // identifier: drop it now rather than letting a long-lived,
                    // often-revised alert accumulate one entry per revision.
                    if previous != n.data_id {
                        acc.unindex(&previous, &identifier);
                    }
                    true
                }
                None => {
                    acc.alerts.insert(
                        identifier.clone(),
                        Entry {
                            alert,
                            received: now,
                            pubtime: n.pubtime,
                            current_data_id: n.data_id.clone(),
                            centre: Some(centre.to_owned()),
                        },
                    );
                    true
                }
            };
            if holds_current {
                contributed.push(identifier);
            }
            self.stats
                .documents_ingested
                .fetch_add(1, Ordering::Relaxed);
        }
        if !contributed.is_empty() {
            // Re-applying the same data_id (a Global Cache copy, or the next
            // per-area notification for the same XML) must not duplicate
            // the identifiers already listed under it.
            let idents = acc.data_id_index.entry(n.data_id.clone()).or_default();
            for id in contributed {
                if !idents.contains(&id) {
                    idents.push(id);
                }
            }
        }
        self.stats.held.store(acc.alerts.len(), Ordering::Relaxed);
        drop(acc);
        self.touch();
    }

    /// `rel=deletion` from `centre`: withdraw the alerts this `data_id`'s
    /// document holds — but only where that document is still the *current*
    /// content, and that content came from `centre`. A deletion of a
    /// revision that was since replaced in place by a newer `data_id` only
    /// drops the stale index entry.
    fn delete(&self, data_id: &str, centre: &str, pubtime: DateTime<Utc>, now: DateTime<Utc>) {
        let mut acc = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        if self.sealed.load(Ordering::Relaxed) {
            return;
        }
        // The resolver downloads concurrently: deletion may finish before the
        // document. Remember it even when no identifier has been indexed yet.
        remember(
            &mut acc.data_tombstones,
            (Some(centre.to_owned()), data_id.to_owned()),
            pubtime,
            None,
            now,
        );
        self.touch();
        let identifiers = acc.data_id_index.get(data_id).cloned().unwrap_or_default();
        let mut removed = 0;
        for identifier in identifiers {
            let current = acc.alerts.get(&identifier).is_some_and(|e| {
                e.current_data_id == data_id && e.owned_by(centre) && e.pubtime <= pubtime
            });
            if current {
                let entry = acc.remove_alert(&identifier).unwrap();
                let end = validity_end(&entry.alert, self.cfg.default_ttl);
                let key = data_id.to_owned();
                extend_tombstones(&mut acc.data_tombstones, centre, &key, end);
                remember(
                    &mut acc.tombstones,
                    (Some(centre.to_owned()), MessageKey::of(&entry.alert)),
                    pubtime,
                    end,
                    now,
                );
                removed += 1;
            }
        }
        if removed > 0 {
            self.stats.deletions.fetch_add(removed, Ordering::Relaxed);
            self.stats.held.store(acc.alerts.len(), Ordering::Relaxed);
        }
    }

    /// Fetch the `rel=geometry` polygon named by a MeteoAlarm-style
    /// notification and return it keyed to `(indexInfo, indexArea)`. The
    /// hub's links are pre-signed and expire about an hour after
    /// publication, so this runs on arrival, never on a later rebuild.
    async fn fetch_hint(
        &self,
        n: &Notification,
        fetcher: &Fetcher,
        label: &str,
    ) -> Option<(usize, usize, CapAreaHint)> {
        let (info_idx, area_idx, href) = hint_key(n)?;
        let bytes = match fetcher.download(href).await {
            Ok(b) => b,
            Err(e) => {
                self.stats.hints_rejected.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    "[{label}] cap/wis2: geometry link for {} failed: {e}",
                    n.data_id
                );
                return None;
            }
        };
        match hint_from_bytes(n, &bytes) {
            Ok(h) => Some((info_idx, area_idx, h)),
            Err(why) => {
                self.stats.hints_rejected.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    "[{label}] cap/wis2: geometry hint for {} ignored: {why}",
                    n.data_id
                );
                None
            }
        }
    }

    /// The alerts currently in force, after eviction. Called by
    /// `Source::load` on every catalog rebuild.
    pub fn snapshot(&self, now: DateTime<Utc>) -> Vec<CapAlert> {
        let mut acc = self.acc.lock().unwrap_or_else(|e| e.into_inner());
        let grace = self.cfg.retention_grace;
        let default_ttl = self.cfg.default_ttl;
        let mut expired: HashSet<AlertKey> = acc
            .alerts
            .iter()
            .filter(|(_, e)| self.is_expired(e, now))
            .map(|(id, _)| id.clone())
            .collect();
        // Hard cap (#805): what matters least goes first — alerts whose
        // onset is still ahead, then the lowest severity, and only then the
        // oldest received. An active Extreme or Severe warning never goes
        // before a Minor one.
        let live = acc.alerts.len() - expired.len();
        let over = live.saturating_sub(self.cfg.max_alerts);
        if over > 0 {
            let mut ranked: Vec<(bool, u8, DateTime<Utc>, &AlertKey)> = acc
                .alerts
                .iter()
                .filter(|(id, _)| !expired.contains(*id))
                .map(|(id, e)| {
                    let (active, severity) = eviction_rank(&e.alert, default_ttl, now);
                    (active, severity, e.received, id)
                })
                .collect();
            ranked.sort();
            let capped: Vec<AlertKey> = ranked
                .into_iter()
                .take(over)
                .map(|(_, _, _, id)| id.clone())
                .collect();
            expired.extend(capped);
            self.stats
                .evicted_valid
                .fetch_add(over as u64, Ordering::Relaxed);
            tracing::warn!(
                "[{}] cap/wis2: {live} valid alerts exceed max_alerts {}; evicted {over} \
                 (not yet active and lowest severity first)",
                self.cfg.label,
                self.cfg.max_alerts
            );
        }
        self.stats.over_capacity.store(over > 0, Ordering::Relaxed);
        let evicted = expired.len();
        for id in &expired {
            acc.remove_alert(id);
        }
        if evicted > 0 {
            self.stats
                .evicted
                .fetch_add(evicted as u64, Ordering::Relaxed);
            // Not `touch()`: this rebuild already reflects the eviction; only
            // the snapshot is behind.
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        prune_tombstones(&mut acc.tombstones, now, grace);
        prune_tombstones(&mut acc.data_tombstones, now, grace);
        self.stats.held.store(acc.alerts.len(), Ordering::Relaxed);
        self.stats
            .heap_bytes
            .store(acc.heap_bytes(), Ordering::Relaxed);
        acc.alerts.values().map(|e| e.alert.clone()).collect()
    }
}

/// The `(indexInfo, indexArea, href)` a MeteoAlarm-style notification keys
/// its `rel=geometry` link to; `None` when the notification carries no usable
/// hint.
pub fn hint_key(n: &Notification) -> Option<(usize, usize, &str)> {
    let link = n.link("geometry")?;
    if !link
        .media_type
        .as_deref()
        .map(|t| t.contains("json"))
        .unwrap_or(true)
    {
        return None;
    }
    let info_idx = n.extra_u64("indexInfo")? as usize;
    let area_idx = n.extra_u64("indexArea")? as usize;
    Some((info_idx, area_idx, link.href.as_str()))
}

/// Turn a downloaded `rel=geometry` document into a hint, rejecting anything
/// that is not a polygon or that lies outside the notification's own bbox
/// (a mis-keyed `indexInfo`/`indexArea` on the producer side would otherwise
/// paint the wrong zone).
pub fn hint_from_bytes(n: &Notification, bytes: &[u8]) -> Result<CapAreaHint, &'static str> {
    if bytes.len() > MAX_GEOMETRY_BYTES {
        return Err("geometry document over the size cap");
    }
    let geometry = parse_geometry_document(bytes).ok_or("not a GeoJSON polygon")?;
    if let (Some(nb), Some(gb)) = (n.geometry.as_ref().and_then(|g| g.bbox()), geometry.bbox()) {
        let t = HINT_BBOX_TOLERANCE_DEG;
        if gb[0] < nb[0] - t || gb[1] < nb[1] - t || gb[2] > nb[2] + t || gb[3] > nb[3] + t {
            return Err("polygon lies outside the notification bbox");
        }
    }
    // MeteoAlarm publishes one notification per geocode of an area
    // (`indexFeature`); the part key lets the zones of one area union and a
    // redelivery of the same zone replace rather than duplicate.
    let part = match n.extra_u64("indexFeature") {
        Some(i) => HintPart::Feature(i),
        None => HintPart::Content(geometry_fingerprint(&geometry)),
    };
    Ok(CapAreaHint::single(part, geometry, "notification"))
}

/// Carry per-area hints from `from` into `into`. Precedence per area: an
/// exact `notification` hint (either side) beats any bbox; two exact hints
/// union their parts (one notification per zone of a multi-zone area),
/// `into` — the side being kept, i.e. the newer revision — winning a part
/// both carry; between two bboxes `into` wins.
fn merge_hints(into: &mut CapAlert, from: &CapAlert) {
    for (i, info) in into.infos.iter_mut().enumerate() {
        for (a, area) in info.areas.iter_mut().enumerate() {
            let Some(h) = from
                .infos
                .get(i)
                .and_then(|fi| fi.areas.get(a))
                .and_then(|fa| fa.hint_geometry.as_ref())
            else {
                continue;
            };
            match &mut area.hint_geometry {
                None => area.hint_geometry = Some(h.clone()),
                Some(mine) if mine.source == "bbox" => {
                    if h.source != "bbox" {
                        area.hint_geometry = Some(h.clone());
                    }
                }
                Some(mine) => {
                    if h.source != "bbox" {
                        let shed = mine.absorb(h);
                        if shed > 0 {
                            tracing::debug!(
                                "cap/wis2: {} info {i} area {a}: {shed} geometry part(s) over the \
                                 {} cap dropped",
                                into.identifier,
                                crate::parser::MAX_HINT_PARTS
                            );
                        }
                    }
                }
            }
        }
    }
}

/// How much an alert matters to the `max_alerts` cap, ascending: whether
/// any info is already in force at `now` (its window has started; an info
/// with no start counts as started), and its highest severity code (0
/// Unknown … 4 Extreme). Evictions take the smallest first.
fn eviction_rank(
    alert: &CapAlert,
    default_ttl: Option<Duration>,
    now: DateTime<Utc>,
) -> (bool, u8) {
    let active = alert.infos.iter().any(|info| {
        build_window(alert, info, default_ttl)
            .start
            .is_none_or(|s| s <= now)
    });
    let severity = alert
        .infos
        .iter()
        .map(|info| crate::catalog::severity_code(info.severity.as_deref()) as u8)
        .max()
        .unwrap_or(0);
    (active, severity)
}

/// Latest validity end over an alert's infos (`None` when no info has one).
fn validity_end(alert: &CapAlert, default_ttl: Option<Duration>) -> Option<DateTime<Utc>> {
    alert
        .infos
        .iter()
        .filter_map(|info| build_window(alert, info, default_ttl).end)
        .max()
}

fn parse_payload(payload: &Payload, data_id: &str) -> Result<Vec<CapAlert>, String> {
    let xml = match std::str::from_utf8(&payload.bytes) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(e) => {
            tracing::warn!("cap/wis2: '{data_id}' is not valid UTF-8 ({e}) — parsing lossily");
            String::from_utf8_lossy(&payload.bytes)
        }
    };
    let alerts = parse_document(&xml).map_err(|e| e.to_string())?;
    if alerts.is_empty() {
        return Err("no <alert> element".into());
    }
    Ok(alerts)
}

/// Parse a GeoJSON `Feature` / bare geometry / one-feature `FeatureCollection`
/// into a polygonal [`Geometry`].
fn parse_geometry_document(bytes: &[u8]) -> Option<Geometry> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let g = match v.get("type").and_then(|t| t.as_str())? {
        "Feature" => v.get("geometry")?,
        "FeatureCollection" => v.get("features")?.as_array()?.first()?.get("geometry")?,
        _ => &v,
    };
    let geom = crate::geocode::parse_geometry(g)?;
    matches!(
        geom,
        Geometry::Polygon { .. } | Geometry::MultiPolygon { .. }
    )
    .then_some(geom)
}

fn bbox_polygon(b: [f64; 4]) -> Geometry {
    Geometry::Polygon {
        exterior: vec![
            [b[0], b[1]],
            [b[2], b[1]],
            [b[2], b[3]],
            [b[0], b[3]],
            [b[0], b[1]],
        ],
        holes: Vec::new(),
    }
}

/// Notification builders shared by the crate's unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use chrono::TimeZone;
    use ds_wis2::PayloadSource;

    /// `at(0)` = 2026-09-12T07:40:00Z.
    pub(crate) fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_789_200_000 + secs, 0).unwrap()
    }

    /// A MeteoAlarm-topic notification for `data_id` published at
    /// `at(pub_secs)`, carrying `xml` inline — or, with `None`, a
    /// `rel=deletion`.
    pub(crate) fn resolved(data_id: &str, pub_secs: i64, xml: Option<String>) -> Resolved {
        resolved_from("eu-eumetnet-warnings", data_id, pub_secs, xml)
    }

    /// [`resolved`] on `centre`'s topic.
    pub(crate) fn resolved_from(
        centre: &str,
        data_id: &str,
        pub_secs: i64,
        xml: Option<String>,
    ) -> Resolved {
        let n = Notification {
            topic: format!("cache/a/wis2/{centre}/data/core/weather/advisories-warnings"),
            centre_id: Some(centre.into()),
            id: format!("id-{data_id}-{pub_secs}"),
            data_id: data_id.into(),
            pubtime: at(pub_secs),
            datetime: None,
            start_datetime: None,
            end_datetime: None,
            geometry: None,
            integrity: None,
            content: None,
            links: if xml.is_none() {
                vec![ds_wis2::Link {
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
        };
        Resolved {
            notification: n,
            payload: xml.map(|x| Payload {
                bytes: x.into_bytes().into(),
                source: PayloadSource::Inline,
                media_type: None,
                verified: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{at, resolved, resolved_from};
    use super::*;
    use chrono::TimeZone;
    use ds_wis2::{DownloadPolicy, Status};
    use std::sync::Arc;

    fn fetcher() -> Fetcher {
        Fetcher::new(
            DownloadPolicy::new(vec![]),
            1 << 20,
            Arc::new(Status::new()),
        )
        .unwrap()
    }

    fn cfg() -> Wis2SourceConfig {
        Wis2SourceConfig {
            label: "test".into(),
            status_filter: vec!["Actual".into()],
            retention_grace: Duration::hours(1),
            max_alerts: 100,
            geometry_links: false,
            bbox_fallback: false,
            default_ttl: None,
        }
    }

    /// `expires = ""` omits `<expires>` (no computable validity end).
    fn cap_xml(identifier: &str, msg_type: &str, refs: &str, expires: &str) -> String {
        let refs = if refs.is_empty() {
            String::new()
        } else {
            format!("<references>{refs}</references>")
        };
        let expires = if expires.is_empty() {
            String::new()
        } else {
            format!("<expires>{expires}</expires>")
        };
        format!(
            r#"<?xml version="1.0"?><alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
<identifier>{identifier}</identifier><sender>t@x</sender><sent>2026-09-12T10:00:00+00:00</sent>
<status>Actual</status><msgType>{msg_type}</msgType><scope>Public</scope>{refs}
<info><language>en-GB</language><category>Met</category><event>Rain</event><urgency>Immediate</urgency>
<severity>Moderate</severity><certainty>Likely</certainty>{expires}
<area><areaDesc>Zone</areaDesc><geocode><valueName>NUTS3</valueName><value>MK006</value></geocode></area></info></alert>"#
        )
    }

    #[tokio::test]
    async fn accumulates_newest_per_identifier_and_evicts_after_expiry() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        src.apply_at(
            resolved(
                "d2",
                5,
                Some(cap_xml("B", "Alert", "", "2026-09-12T11:00:00+00:00")),
            ),
            &f,
            "t",
            at(5),
        )
        .await;
        assert!(src.take_dirty());
        assert!(!src.take_dirty());
        assert_eq!(src.len(), 2);

        // At 10:30Z both are live; at 12:30Z B is past expiry + 1 h grace.
        let t1030 = Utc.with_ymd_and_hms(2026, 9, 12, 10, 30, 0).unwrap();
        let t1230 = Utc.with_ymd_and_hms(2026, 9, 12, 12, 30, 0).unwrap();
        assert_eq!(src.snapshot(t1030).len(), 2);
        let snap = src.snapshot(t1230);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].identifier, "A");
        assert_eq!(src.stats.evicted.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn deletion_tombstones_and_stale_duplicate_cannot_resurrect() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        src.apply_at(resolved("d1", 10, None), &f, "t", at(10))
            .await;
        assert_eq!(src.len(), 0);
        assert_eq!(src.stats.deletions.load(Ordering::Relaxed), 1);
        // A copy from another Global Cache with the pre-deletion pubtime.
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(11),
        )
        .await;
        assert_eq!(src.len(), 0);
        // A genuinely newer re-issue revives it.
        src.apply_at(
            resolved("d9", 20, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(20),
        )
        .await;
        assert_eq!(src.len(), 1);
    }

    /// A withdrawn alert's copy delivered after the duplicate filter forgot
    /// it stays out for as long as the alert would have been held, whether
    /// it was cancelled or deleted, and whichever arrived first.
    #[test]
    fn a_withdrawn_alert_stays_out_until_it_would_have_expired() {
        // `at(0)` is 07:40Z; the alerts expire at 20:00Z, held to 21:00Z.
        let expires = "2026-09-12T20:00:00+00:00";
        let end = Utc.with_ymd_and_hms(2026, 9, 12, 20, 0, 0).unwrap();
        let alert = |now| ("d-a", 0, Some(cap_xml("A", "Alert", "", expires)), now);
        // The Cancel states no expiry of its own.
        let cancel = |now| {
            let refs = "t@x,A,2026-09-12T10:00:00+00:00";
            ("d-x", 10, Some(cap_xml("X", "Cancel", refs, "")), now)
        };
        let deletion = |now| ("d-a", 10, None, now);
        for (case, first, second) in [
            ("cancelled", alert(at(0)), cancel(at(10))),
            ("deleted", alert(at(0)), deletion(at(10))),
            ("cancelled first", cancel(at(10)), alert(at(11))),
            ("deleted first", deletion(at(10)), alert(at(11))),
        ] {
            let src = Wis2CapSource::new(cfg());
            let apply = |(data_id, published, xml, now): (&str, i64, Option<String>, _)| {
                src.apply_with_hint(resolved(data_id, published, xml), None, "t", now);
            };
            apply(first);
            apply(second);
            assert_eq!(src.len(), 0, "{case}");
            for now in [
                at(2 * 3600),
                end - Duration::minutes(1),
                end + Duration::minutes(59),
            ] {
                src.snapshot(now);
                apply(alert(now));
                assert_eq!(src.len(), 0, "{case}: redelivered at {now}");
            }
            // Past it the withdrawal is forgotten.
            src.snapshot(end + Duration::minutes(61));
            let state = src.export();
            assert!(
                state.tombstones.is_empty() && state.data_tombstones.is_empty(),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn deletion_of_a_superseded_revision_keeps_the_newer_content() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        // Revision d1, then an in-place correction d2 for the same identifier.
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        src.apply_at(
            resolved("d2", 10, Some(cap_xml("A", "Update", "", far))),
            &f,
            "t",
            at(10),
        )
        .await;
        assert_eq!(src.len(), 1);
        // A late deletion of the stale d1 must not touch the d2 content.
        src.apply_at(resolved("d1", 20, None), &f, "t", at(20))
            .await;
        assert_eq!(src.len(), 1);
        assert_eq!(src.stats.deletions.load(Ordering::Relaxed), 0);
        // Deleting the current revision does withdraw it.
        src.apply_at(resolved("d2", 30, None), &f, "t", at(30))
            .await;
        assert_eq!(src.len(), 0);
        assert_eq!(src.stats.deletions.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn cancel_withdraws_at_ingest_and_is_never_stored() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        src.apply_at(
            resolved(
                "d2",
                10,
                Some(cap_xml(
                    "C",
                    "Cancel",
                    "t@x,A,2026-09-12T10:00:00+00:00",
                    far,
                )),
            ),
            &f,
            "t",
            at(10),
        )
        .await;
        // The original is gone and the Cancel itself was not kept.
        assert_eq!(src.len(), 0);
        assert!(src.snapshot(at(11)).is_empty());
        assert_eq!(src.stats.superseded.load(Ordering::Relaxed), 1);
        // A late Global Cache copy of the cancelled document (older pubtime)
        // does not resurrect it …
        src.apply_at(
            resolved("d1-copy", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(12),
        )
        .await;
        assert_eq!(src.len(), 0);
        // … but a genuinely re-issued A (newer pubtime) does come back.
        src.apply_at(
            resolved("d3", 20, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(20),
        )
        .await;
        assert_eq!(src.len(), 1);
    }

    /// The centre whose topic carries an alert, and another centre the
    /// same collection subscribes to.
    const OWN: &str = "eu-eumetnet-warnings";
    const OTHER: &str = "xx-other";

    fn event_of(src: &Wis2CapSource, identifier: &str) -> Option<String> {
        src.snapshot(at(0))
            .into_iter()
            .find(|a| a.identifier == identifier)
            .and_then(|a| a.infos[0].event.clone())
    }

    /// A deletion withdraws only alerts its own centre published under
    /// that `data_id`, and its tombstone binds only that centre.
    #[test]
    fn a_deletion_withdraws_only_alerts_its_own_centre_published() {
        let src = Wis2CapSource::new(cfg());
        let far = "2026-09-13T00:00:00+00:00";
        let apply = |r, now| src.apply_with_hint(r, None, "t", now);
        apply(
            resolved_from(OWN, "d1", 0, Some(cap_xml("A", "Alert", "", far))),
            at(0),
        );
        apply(resolved_from(OTHER, "d1", 10, None), at(10));
        assert_eq!(src.len(), 1, "another centre's deletion leaves the alert");
        assert_eq!(src.stats.deletions.load(Ordering::Relaxed), 0);
        // Nor does its tombstone stop the owner's documents under d1.
        apply(
            resolved_from(OWN, "d1", 5, Some(cap_xml("B", "Alert", "", far))),
            at(11),
        );
        assert_eq!(src.len(), 2);
        apply(resolved_from(OWN, "d1", 20, None), at(20));
        assert_eq!(src.len(), 0, "the owner's deletion withdraws both");
        assert_eq!(src.stats.deletions.load(Ordering::Relaxed), 2);
        src.assert_index_consistent();
    }

    /// An alert reusing a held `(sender, identifier)` replaces it only from
    /// the centre that holds it, whatever `pubtime` it states; the owner's
    /// own revisions and deletions keep working.
    #[test]
    fn a_held_identifier_is_revised_only_by_its_centre() {
        let src = Wis2CapSource::new(cfg());
        let far = "2026-09-13T00:00:00+00:00";
        let apply = |r, now| src.apply_with_hint(r, None, "t", now);
        let rain = cap_xml("A", "Alert", "", far);
        apply(resolved_from(OWN, "d1", 0, Some(rain.clone())), at(0));
        let other = rain.replace("<event>Rain</event>", "<event>Other</event>");
        apply(resolved_from(OTHER, "d9", 30, Some(other)), at(30));
        assert_eq!(event_of(&src, "A").as_deref(), Some("Rain"));
        assert_eq!(
            src.index_len(),
            1,
            "another centre's data_id is not indexed"
        );
        src.assert_index_consistent();

        let revised = rain.replace("<event>Rain</event>", "<event>Heavy rain</event>");
        apply(resolved_from(OWN, "d2", 10, Some(revised)), at(31));
        assert_eq!(event_of(&src, "A").as_deref(), Some("Heavy rain"));
        apply(resolved_from(OWN, "d2", 40, None), at(40));
        assert_eq!(src.len(), 0);
        src.assert_index_consistent();
    }

    /// An Update/Cancel withdraws only messages held from its own centre,
    /// and its tombstone binds only that centre's later notifications.
    #[test]
    fn references_withdraw_only_messages_held_from_the_same_centre() {
        let src = Wis2CapSource::new(cfg());
        let far = "2026-09-13T00:00:00+00:00";
        let apply = |r, now| src.apply_with_hint(r, None, "t", now);
        let cancel = |reference: &str| {
            cap_xml(
                "C",
                "Cancel",
                &format!("t@x,{reference},2026-09-12T10:00:00+00:00"),
                far,
            )
        };
        apply(
            resolved_from(OWN, "d1", 0, Some(cap_xml("A", "Alert", "", far))),
            at(0),
        );
        apply(resolved_from(OTHER, "d2", 10, Some(cancel("A"))), at(10));
        assert_eq!(src.len(), 1, "another centre's Cancel leaves the alert");
        assert_eq!(src.stats.superseded.load(Ordering::Relaxed), 0);
        // Another centre's Cancel arriving first does not stop the
        // owner's document either.
        apply(resolved_from(OTHER, "d3", 10, Some(cancel("B"))), at(11));
        apply(
            resolved_from(OWN, "d4", 5, Some(cap_xml("B", "Alert", "", far))),
            at(12),
        );
        assert_eq!(src.len(), 2);
        // The owner's own Cancel withdraws its alert.
        apply(resolved_from(OWN, "d5", 20, Some(cancel("A"))), at(20));
        assert_eq!(src.len(), 1);
        assert_eq!(src.stats.superseded.load(Ordering::Relaxed), 1);
        assert!(event_of(&src, "A").is_none());
        src.assert_index_consistent();
    }

    /// A notification stating a `pubtime` past the skew is not applied, so
    /// it cannot order ahead of the centre's later notifications.
    #[test]
    fn a_pubtime_past_the_skew_is_not_applied() {
        let src = Wis2CapSource::new(cfg());
        let far = "2026-09-13T00:00:00+00:00";
        let ahead = ds_wis2::notification::MAX_PUBTIME_SKEW.num_seconds() + 1;
        let apply = |r, now| src.apply_with_hint(r, None, "t", now);
        apply(
            resolved_from(OWN, "d1", ahead, Some(cap_xml("A", "Alert", "", far))),
            at(0),
        );
        assert_eq!(src.len(), 0);
        apply(
            resolved_from(OWN, "d1", 0, Some(cap_xml("A", "Alert", "", far))),
            at(1),
        );
        apply(resolved_from(OWN, "d1", 2 + ahead, None), at(1));
        assert_eq!(src.len(), 1, "a deletion past the skew is not applied");
        // A revision at the receipt time replaces it as usual.
        let revised = cap_xml("A", "Alert", "", far)
            .replace("<event>Rain</event>", "<event>Heavy rain</event>");
        apply(resolved_from(OWN, "d2", 2, Some(revised)), at(2));
        assert_eq!(event_of(&src, "A").as_deref(), Some("Heavy rain"));
    }

    #[tokio::test]
    async fn multi_alert_document_is_fully_reachable_by_deletion() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        let two = format!(
            "{}{}",
            cap_xml("A", "Alert", "", far),
            cap_xml("B", "Alert", "", far).replacen("<?xml version=\"1.0\"?>", "", 1)
        );
        src.apply_at(resolved("d1", 0, Some(two)), &f, "t", at(0))
            .await;
        assert_eq!(src.len(), 2);
        src.apply_at(resolved("d1", 5, None), &f, "t", at(5)).await;
        assert_eq!(src.len(), 0);
        assert_eq!(src.stats.deletions.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn hints_are_ignored_on_multi_alert_documents() {
        let mut c = cfg();
        c.bbox_fallback = true;
        let src = Wis2CapSource::new(c);
        let far = "2026-09-13T00:00:00+00:00";
        let two = format!(
            "{}{}",
            cap_xml("A", "Alert", "", far),
            cap_xml("B", "Alert", "", far).replacen("<?xml version=\"1.0\"?>", "", 1)
        );
        let mut r = resolved("d1", 0, Some(two));
        r.notification.geometry = Some(ds_wis2::Geometry::Polygon(vec![
            [20.5, 41.4],
            [20.5, 42.2],
            [21.2, 42.2],
            [21.2, 41.4],
            [20.5, 41.4],
        ]));
        r.notification
            .extra
            .insert("indexInfo".into(), serde_json::Value::from(0u64));
        r.notification
            .extra
            .insert("indexArea".into(), serde_json::Value::from(0u64));
        let exact = CapAreaHint::single(
            HintPart::Content(0),
            bbox_polygon([1.0, 1.0, 2.0, 2.0]),
            "notification",
        );
        src.apply_with_hint(r, Some((0, 0, exact)), "t", at(0));
        let snap = src.snapshot(at(1));
        assert_eq!(snap.len(), 2);
        for a in &snap {
            for info in &a.infos {
                for area in &info.areas {
                    assert!(area.hint_geometry.is_none(), "{} got a hint", a.identifier);
                }
            }
        }
        assert_eq!(src.stats.hints_rejected.load(Ordering::Relaxed), 1);
        assert_eq!(src.stats.hints_attached.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn backlog_replay_reissue_after_deletion_survives() {
        // A reconnect drains a QoS-1 backlog: deletion (pubtime T) and a
        // genuine re-issue (T+30 s) are processed at the same wall-clock
        // instant, long after both were published.
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        let wall = at(3600);
        src.apply_at(resolved("d1", 100, None), &f, "t", wall).await;
        assert_eq!(src.len(), 0);
        src.apply_at(
            resolved("d2", 130, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            wall,
        )
        .await;
        assert_eq!(
            src.len(),
            1,
            "re-issue newer than the deletion must survive"
        );
        // …while a copy published before the deletion still cannot return.
        src.apply_at(
            resolved("d1-copy", 50, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            wall,
        )
        .await;
        let snap = src.snapshot(wall);
        assert_eq!(snap.len(), 1);
    }

    #[tokio::test]
    async fn revisions_do_not_leak_index_entries() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        for i in 0..50 {
            src.apply_at(
                resolved(
                    &format!("rev-{i}"),
                    i,
                    Some(cap_xml("A", "Update", "", far)),
                ),
                &f,
                "t",
                at(i),
            )
            .await;
        }
        assert_eq!(src.len(), 1);
        assert_eq!(
            src.index_len(),
            1,
            "only the current revision stays indexed"
        );
        // The current revision is still deletable.
        src.apply_at(resolved("rev-49", 60, None), &f, "t", at(60))
            .await;
        assert_eq!(src.len(), 0);
        assert_eq!(src.index_len(), 0);
    }

    #[tokio::test]
    async fn index_tracks_current_content_under_churn() {
        // Every path that adds, re-homes or drops an alert keeps
        // `data_id_index` equal to the (current_data_id, identifier) pairs.
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        let two = format!(
            "{}{}",
            cap_xml("A", "Alert", "", far),
            cap_xml("B", "Alert", "", far).replacen("<?xml version=\"1.0\"?>", "", 1)
        );
        // One document holding A and B.
        src.apply_at(resolved("d1", 10, Some(two.clone())), &f, "t", at(10))
            .await;
        src.assert_index_consistent();
        // A Global Cache copy of the same data_id must not double-list A/B.
        src.apply_at(resolved("d1", 10, Some(two)), &f, "t", at(11))
            .await;
        src.assert_index_consistent();
        assert_eq!(src.index_len(), 1);
        // An OLDER revision of A arriving late is not indexed (d1 stays
        // current for A).
        src.apply_at(
            resolved("d0", 5, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(12),
        )
        .await;
        src.assert_index_consistent();
        assert_eq!(src.index_len(), 1);
        // A newer revision re-homes A to d2; d1 keeps only B.
        src.apply_at(
            resolved("d2", 20, Some(cap_xml("A", "Update", "", far))),
            &f,
            "t",
            at(20),
        )
        .await;
        src.assert_index_consistent();
        assert_eq!(src.index_len(), 2);
        // An Update withdrawing B by reference unindexes it from d1.
        src.apply_at(
            resolved(
                "d3",
                30,
                Some(cap_xml(
                    "C",
                    "Update",
                    "t@x,B,2026-09-12T10:00:00+00:00",
                    far,
                )),
            ),
            &f,
            "t",
            at(30),
        )
        .await;
        src.assert_index_consistent();
        assert_eq!(src.len(), 2); // A, C
        assert_eq!(src.index_len(), 2); // d2, d3
                                        // A Cancel withdrawing C (the Cancel itself is never stored).
        src.apply_at(
            resolved(
                "d4",
                40,
                Some(cap_xml(
                    "X",
                    "Cancel",
                    "t@x,C,2026-09-12T10:00:00+00:00",
                    far,
                )),
            ),
            &f,
            "t",
            at(40),
        )
        .await;
        src.assert_index_consistent();
        assert_eq!(src.len(), 1);
        assert_eq!(src.index_len(), 1);
        // Expiry eviction unindexes without a full sweep.
        src.apply_at(
            resolved(
                "d5",
                50,
                Some(cap_xml("E", "Alert", "", "2026-09-12T11:00:00+00:00")),
            ),
            &f,
            "t",
            at(50),
        )
        .await;
        src.assert_index_consistent();
        let t1230 = Utc.with_ymd_and_hms(2026, 9, 12, 12, 30, 0).unwrap();
        assert_eq!(src.snapshot(t1230).len(), 1);
        src.assert_index_consistent();
        assert_eq!(src.index_len(), 1);
        // And the survivor is still deletable through its current data_id.
        src.apply_at(resolved("d2", 60, None), &f, "t", at(60))
            .await;
        src.assert_index_consistent();
        assert_eq!(src.len(), 0);
        assert_eq!(src.index_len(), 0);
    }

    #[tokio::test]
    async fn in_place_revision_refreshes_received() {
        // No <expires>, no default_ttl: lifetime = received + 7 d. A source
        // that keeps re-issuing the alert must keep it alive past 7 days
        // from first sighting.
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let day = 86_400;
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", ""))),
            &f,
            "t",
            at(0),
        )
        .await;
        src.apply_at(
            resolved("d2", 5 * day, Some(cap_xml("A", "Update", "", ""))),
            &f,
            "t",
            at(5 * day),
        )
        .await;
        assert_eq!(src.snapshot(at(10 * day)).len(), 1, "re-affirmed at day 5");
        assert!(
            src.snapshot(at(13 * day)).is_empty(),
            "gone 7 d after day 5"
        );
        src.assert_index_consistent();
    }

    #[tokio::test]
    async fn max_alerts_evicts_least_recently_affirmed() {
        // A revised alert is "younger" than one first seen later.
        let mut c = cfg();
        c.max_alerts = 2;
        let src = Wis2CapSource::new(c);
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        src.apply_at(
            resolved("a1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        src.apply_at(
            resolved("b1", 1, Some(cap_xml("B", "Alert", "", far))),
            &f,
            "t",
            at(1),
        )
        .await;
        src.apply_at(
            resolved("a2", 2, Some(cap_xml("A", "Update", "", far))),
            &f,
            "t",
            at(2),
        )
        .await;
        src.apply_at(
            resolved("c1", 3, Some(cap_xml("C", "Alert", "", far))),
            &f,
            "t",
            at(3),
        )
        .await;
        let mut ids: Vec<String> = src
            .snapshot(at(100))
            .into_iter()
            .map(|a| a.identifier)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["A", "C"]);
        src.assert_index_consistent();
    }

    /// One `<info>` with an explicit severity and onset.
    fn cap_xml_rated(identifier: &str, severity: &str, onset: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
<identifier>{identifier}</identifier><sender>t@x</sender><sent>2026-09-12T07:00:00+00:00</sent>
<status>Actual</status><msgType>Alert</msgType><scope>Public</scope>
<info><language>en-GB</language><category>Met</category><event>Wind</event><urgency>Immediate</urgency>
<severity>{severity}</severity><certainty>Likely</certainty><onset>{onset}</onset>
<expires>2026-09-13T00:00:00+00:00</expires>
<area><areaDesc>Zone</areaDesc><geocode><valueName>NUTS3</valueName><value>MK006</value></geocode></area></info></alert>"#
        )
    }

    /// Over `max_alerts`, the cap takes what matters least (#805): a
    /// warning whose onset is still ahead before an active one, then the
    /// lowest severity, and only then the oldest received — never an
    /// active Extreme warning before a Minor one. Each still-valid
    /// eviction is counted, and the source reports over capacity until it
    /// fits again.
    #[tokio::test]
    async fn max_alerts_evicts_future_then_least_severe_before_oldest() {
        let mut c = cfg();
        c.max_alerts = 2;
        let src = Wis2CapSource::new(c);
        let f = fetcher();
        // `at(0)` is 2026-09-12T08:00Z; onsets before it are active.
        let active = "2026-09-12T07:30:00+00:00";
        let future = "2026-09-12T20:00:00+00:00";
        for (i, (id, severity, onset)) in [
            ("extreme-oldest", "Extreme", active),
            ("minor", "Minor", active),
            ("severe-upcoming", "Severe", future),
        ]
        .iter()
        .enumerate()
        {
            src.apply_at(
                resolved(
                    &format!("d{i}"),
                    i as i64,
                    Some(cap_xml_rated(id, severity, onset)),
                ),
                &f,
                "t",
                at(i as i64),
            )
            .await;
        }
        let ids = |alerts: Vec<CapAlert>| {
            let mut ids: Vec<String> = alerts.into_iter().map(|a| a.identifier).collect();
            ids.sort();
            ids
        };
        // The upcoming warning goes first, though it is the newest.
        assert_eq!(ids(src.snapshot(at(100))), ["extreme-oldest", "minor"]);
        assert_eq!(src.stats.evicted_valid.load(Ordering::Relaxed), 1);
        assert!(src.stats.over_capacity.load(Ordering::Relaxed));

        // Among active warnings the Minor one goes, not the oldest Extreme.
        src.apply_at(
            resolved("d3", 3, Some(cap_xml_rated("moderate", "Moderate", active))),
            &f,
            "t",
            at(3),
        )
        .await;
        assert_eq!(ids(src.snapshot(at(100))), ["extreme-oldest", "moderate"]);
        assert_eq!(src.stats.evicted_valid.load(Ordering::Relaxed), 2);

        // Within the cap again: no longer over capacity.
        assert_eq!(src.snapshot(at(101)).len(), 2);
        assert!(!src.stats.over_capacity.load(Ordering::Relaxed));
        src.assert_index_consistent();
    }

    #[tokio::test]
    async fn max_alerts_evicts_oldest_received() {
        let mut c = cfg();
        c.max_alerts = 2;
        let src = Wis2CapSource::new(c);
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        for (i, id) in ["A", "B", "C"].iter().enumerate() {
            src.apply_at(
                resolved(
                    &format!("d{i}"),
                    i as i64,
                    Some(cap_xml(id, "Alert", "", far)),
                ),
                &f,
                "t",
                at(i as i64),
            )
            .await;
        }
        let mut ids: Vec<String> = src
            .snapshot(at(100))
            .into_iter()
            .map(|a| a.identifier)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["B", "C"]);
    }

    #[tokio::test]
    async fn bad_document_is_rejected_and_counted() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        src.apply_at(resolved("d1", 0, Some("<not-cap/>".into())), &f, "t", at(0))
            .await;
        assert_eq!(src.len(), 0);
        assert_eq!(src.stats.documents_rejected.load(Ordering::Relaxed), 1);
    }

    /// A revision over the parser's per-document budget is rejected and
    /// counted like any document that does not parse; the copy held stays.
    #[tokio::test]
    async fn document_over_its_budget_is_rejected_and_counted() {
        let src = Wis2CapSource::new(cfg());
        let f = fetcher();
        let far = "2026-09-13T00:00:00+00:00";
        src.apply_at(
            resolved("d1", 0, Some(cap_xml("A", "Alert", "", far))),
            &f,
            "t",
            at(0),
        )
        .await;
        let copied = format!(
            "<description>{}</description>{}</info>",
            "x".repeat(16 * 1024),
            "<area></area>".repeat(1_600)
        );
        let revision = cap_xml("A", "Alert", "", far).replace("</info>", &copied);
        src.apply_at(resolved("d2", 1, Some(revision)), &f, "t", at(1))
            .await;
        assert_eq!(src.stats.documents_rejected.load(Ordering::Relaxed), 1);
        let held = src.snapshot(at(2));
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].infos[0].areas.len(), 1);
        src.assert_index_consistent();
    }

    #[tokio::test]
    async fn bbox_fallback_attaches_polygon_to_geocode_only_area() {
        let mut c = cfg();
        c.bbox_fallback = true;
        let src = Wis2CapSource::new(c);
        let f = fetcher();
        let mut r = resolved(
            "d1",
            0,
            Some(cap_xml("A", "Alert", "", "2026-09-13T00:00:00+00:00")),
        );
        r.notification.geometry = Some(ds_wis2::Geometry::Polygon(vec![
            [20.5, 41.4],
            [20.5, 42.2],
            [21.2, 42.2],
            [21.2, 41.4],
            [20.5, 41.4],
        ]));
        src.apply_at(r, &f, "t", at(0)).await;
        let snap = src.snapshot(at(1));
        let hint = snap[0].infos[0].areas[0].hint_geometry.as_ref().unwrap();
        assert_eq!(hint.source, "bbox");
        assert_eq!(hint.bbox(), Some([20.5, 41.4, 21.2, 42.2]));
    }

    #[tokio::test]
    async fn bbox_fallback_follows_the_latest_revision_but_never_an_exact_hint() {
        let mut c = cfg();
        c.bbox_fallback = true;
        let src = Wis2CapSource::new(c);
        let far = "2026-09-13T00:00:00+00:00";
        let with_bbox = |data_id: &str, pub_secs: i64, msg_type: &str, b: [f64; 4]| {
            let mut r = resolved(data_id, pub_secs, Some(cap_xml("A", msg_type, "", far)));
            r.notification.geometry = Some(ds_wis2::Geometry::Polygon(vec![
                [b[0], b[1]],
                [b[0], b[3]],
                [b[2], b[3]],
                [b[2], b[1]],
                [b[0], b[1]],
            ]));
            r
        };
        let hint_of = |src: &Wis2CapSource, t: i64| {
            src.snapshot(at(t))[0].infos[0].areas[0]
                .hint_geometry
                .clone()
                .unwrap()
        };
        // Revision 1 with bbox B1.
        src.apply_with_hint(
            with_bbox("d1", 0, "Alert", [20.0, 40.0, 21.0, 41.0]),
            None,
            "t",
            at(0),
        );
        assert_eq!(hint_of(&src, 1).bbox(), Some([20.0, 40.0, 21.0, 41.0]));
        // Revision 2 republishes the area with a corrected extent B2: it
        // must replace B1, not be blocked by it.
        src.apply_with_hint(
            with_bbox("d2", 10, "Update", [22.0, 42.0, 23.0, 43.0]),
            None,
            "t",
            at(10),
        );
        let h = hint_of(&src, 11);
        assert_eq!(h.source, "bbox");
        assert_eq!(h.bbox(), Some([22.0, 42.0, 23.0, 43.0]));
        // A late copy of the older revision (B1) does not roll it back.
        src.apply_with_hint(
            with_bbox("d1", 0, "Alert", [20.0, 40.0, 21.0, 41.0]),
            None,
            "t",
            at(12),
        );
        assert_eq!(hint_of(&src, 13).bbox(), Some([22.0, 42.0, 23.0, 43.0]));
        // An exact polygon from a per-area notification beats every bbox …
        let exact = CapAreaHint::single(
            HintPart::Content(0),
            bbox_polygon([22.1, 42.1, 22.9, 42.9]),
            "notification",
        );
        src.apply_with_hint(
            with_bbox("d2", 10, "Update", [22.0, 42.0, 23.0, 43.0]),
            Some((0, 0, exact)),
            "t",
            at(20),
        );
        assert_eq!(hint_of(&src, 21).source, "notification");
        // … including a later bbox-only revision of the same document.
        src.apply_with_hint(
            with_bbox("d3", 30, "Update", [24.0, 44.0, 25.0, 45.0]),
            None,
            "t",
            at(30),
        );
        let h = hint_of(&src, 31);
        assert_eq!(h.source, "notification");
        assert_eq!(h.bbox(), Some([22.1, 42.1, 22.9, 42.9]));
    }

    #[tokio::test]
    async fn per_feature_hints_union_and_a_corrected_feature_replaces_its_part() {
        // One area, two hub features (indexFeature 0 and 1): the hints
        // union; a redelivery of feature 1 with a corrected polygon replaces
        // that part only.
        let src = Wis2CapSource::new(cfg());
        let far = "2026-09-13T00:00:00+00:00";
        let hint = |feature: u64, b: [f64; 4]| {
            CapAreaHint::single(HintPart::Feature(feature), bbox_polygon(b), "notification")
        };
        let doc = || resolved("d1", 0, Some(cap_xml("A", "Alert", "", far)));
        src.apply_with_hint(
            doc(),
            Some((0, 0, hint(1, [10.0, 60.0, 11.0, 61.0]))),
            "t",
            at(0),
        );
        src.apply_with_hint(
            doc(),
            Some((0, 0, hint(0, [12.0, 62.0, 13.0, 63.0]))),
            "t",
            at(1),
        );
        let h = src.snapshot(at(2))[0].infos[0].areas[0]
            .hint_geometry
            .clone()
            .unwrap();
        assert_eq!(h.parts.len(), 2);
        assert_eq!(h.bbox(), Some([10.0, 60.0, 13.0, 63.0]));
        // Corrected feature 1.
        src.apply_with_hint(
            doc(),
            Some((0, 0, hint(1, [10.5, 60.5, 11.5, 61.5]))),
            "t",
            at(3),
        );
        let h = src.snapshot(at(4))[0].infos[0].areas[0]
            .hint_geometry
            .clone()
            .unwrap();
        assert_eq!(h.parts.len(), 2, "replaced, not stacked");
        assert_eq!(h.bbox(), Some([10.5, 60.5, 13.0, 63.0]));
        // A late older revision cannot roll a part back.
        src.apply_with_hint(
            resolved("d0", -5, Some(cap_xml("A", "Alert", "", far))),
            Some((0, 0, hint(1, [10.0, 60.0, 11.0, 61.0]))),
            "t",
            at(5),
        );
        let h = src.snapshot(at(6))[0].infos[0].areas[0]
            .hint_geometry
            .clone()
            .unwrap();
        assert_eq!(h.bbox(), Some([10.5, 60.5, 13.0, 63.0]));
    }

    #[test]
    fn hint_parts_are_capped_shedding_fingerprint_parts_first() {
        use crate::parser::MAX_HINT_PARTS;
        let mut h = CapAreaHint::single(
            HintPart::Feature(0),
            bbox_polygon([0.0, 0.0, 1.0, 1.0]),
            "notification",
        );
        // A producer without indexFeature that keeps redrawing the outline.
        for i in 0..(MAX_HINT_PARTS as u64 + 50) {
            let jitter = i as f64 * 1e-4;
            let other = CapAreaHint::single(
                HintPart::Content(1 + i),
                bbox_polygon([10.0 + jitter, 10.0, 11.0, 11.0]),
                "notification",
            );
            h.absorb(&other);
        }
        assert_eq!(h.parts.len(), MAX_HINT_PARTS);
        assert!(
            h.parts.contains_key(&HintPart::Feature(0)),
            "feature-indexed parts survive; fingerprint parts are shed first"
        );
    }

    #[test]
    fn geometry_document_shapes() {
        let feature = br#"{"type":"Feature","properties":{},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]]]}}"#;
        assert!(matches!(
            parse_geometry_document(feature),
            Some(Geometry::Polygon { .. })
        ));
        let bare = br#"{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,0]]]]}"#;
        assert!(matches!(
            parse_geometry_document(bare),
            Some(Geometry::MultiPolygon { .. })
        ));
        let point = br#"{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]}}"#;
        assert!(parse_geometry_document(point).is_none());
        assert!(parse_geometry_document(b"nope").is_none());
    }
}
