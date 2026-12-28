//! Duplicate suppression.
//!
//! The Global Brokers relay every notification once per Global Cache that
//! mirrored the object (six copies observed in 2026), and a consumer that
//! subscribes to both `origin/` and `cache/` sees the producer's copy too. The
//! WIS2 Guide's rule: identical `data_id` ⇒ same object, keep the message with
//! the latest `pubtime`, remember what you processed for at least an hour.
//!
//! Two keys are tracked: the message `id` (exact re-delivery, e.g. a QoS-1
//! redelivery after a reconnect) and `data_id` → newest `pubtime` seen.
//! Both are scoped to the topic's centre-id ([`Notification::scoped`]): the
//! Global Caches republish a centre's notification under that centre's
//! topic, so its copies still collapse, while a notification on another
//! centre's topic naming the same `data_id` neither suppresses those copies
//! nor is suppressed by them. A `pubtime` more than
//! [`crate::notification::MAX_PUBTIME_SKEW`] past receipt is refused before
//! anything is recorded ([`Verdict::FuturePubtime`]), so it cannot order
//! ahead of the centre's later notifications of that object.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use ds_core::heap::{btree, hash_table};

use crate::Notification;

/// Hard cap on remembered `data_id`s regardless of the window — bounds memory
/// on a firehose subscription (`cache/a/wis2/+/…`): at the cap, with
/// ~100-character `data_id`s and uuid message ids, each scoped to its
/// centre-id, about 140 MB ([`Dedup::heap_bytes`]).
pub const MAX_ENTRIES: usize = 200_000;

#[derive(Debug)]
pub struct Dedup {
    window: Duration,
    /// Centre-scoped data_id → newest pubtime accepted + the sequence
    /// number of its current expiry record.
    by_data_id: HashMap<String, (DateTime<Utc>, u64)>,
    /// Insertion order by *receipt* time for window pruning (a data_id is
    /// re-queued with a fresh sequence number when a newer pubtime replaces
    /// it; the stale record is then ignored when it expires).
    expiry: BTreeMap<(DateTime<Utc>, u64), String>,
    seq: u64,
    /// Centre-scoped message ids.
    ids: HashSet<String>,
    id_expiry: BTreeMap<(DateTime<Utc>, u64), String>,
    /// Capacity of every string the four collections hold, kept as they
    /// change: the variable part of [`Self::heap_bytes`].
    string_bytes: usize,
}

/// Why [`Dedup::accept`] refused a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    /// Same message `id` already processed (broker redelivery).
    DuplicateId,
    /// Same `data_id` from the same centre with an equal or newer
    /// `pubtime` already processed (another Global Cache's copy, or an
    /// out-of-order older revision).
    DuplicateData,
    /// `pubtime` more than [`crate::notification::MAX_PUBTIME_SKEW`] past
    /// receipt. Nothing is recorded.
    FuturePubtime,
}

impl Dedup {
    pub fn new(window: Duration) -> Self {
        Dedup {
            window,
            by_data_id: HashMap::new(),
            expiry: BTreeMap::new(),
            seq: 0,
            ids: HashSet::new(),
            id_expiry: BTreeMap::new(),
            string_bytes: 0,
        }
    }

    /// Decide whether `n` is new. Accepting records it. `now` is the receipt
    /// time (injectable for tests).
    pub fn accept_at(&mut self, n: &Notification, now: DateTime<Utc>) -> Verdict {
        self.prune(now);
        if n.pubtime_ahead_of(now) {
            return Verdict::FuturePubtime;
        }
        let id = n.scoped(&n.id);
        if self.ids.contains(&id) {
            return Verdict::DuplicateId;
        }
        let data_id = n.scoped(&n.data_id);
        if let Some((seen, _)) = self.by_data_id.get(&data_id) {
            if *seen >= n.pubtime {
                return Verdict::DuplicateData;
            }
        }
        self.seq = self.seq.wrapping_add(1);
        let key = (now, self.seq);
        let copy = self.held(&id);
        self.ids.insert(copy);
        let id = self.owned(id);
        let replaced = self.id_expiry.insert(key, id);
        self.track_replaced(replaced);
        match self.by_data_id.get_mut(&data_id) {
            // The map keeps its own key: only the value changes.
            Some(entry) => *entry = (n.pubtime, self.seq),
            None => {
                let copy = self.held(&data_id);
                self.by_data_id.insert(copy, (n.pubtime, self.seq));
            }
        }
        let data_id = self.owned(data_id);
        let replaced = self.expiry.insert(key, data_id);
        self.track_replaced(replaced);
        while self.by_data_id.len() > MAX_ENTRIES {
            let Some(((_, seq), oldest)) = self.expiry.pop_first() else {
                break;
            };
            self.string_bytes -= oldest.capacity();
            self.remove_if_current(&oldest, seq);
        }
        while self.ids.len() > MAX_ENTRIES {
            let Some((_, id)) = self.id_expiry.pop_first() else {
                break;
            };
            self.string_bytes -= id.capacity();
            self.remove_id(&id);
        }
        Verdict::Accept
    }

    pub fn accept(&mut self, n: &Notification) -> Verdict {
        self.accept_at(n, Utc::now())
    }

    /// Number of centre-scoped `data_id`s currently remembered.
    pub fn len(&self) -> usize {
        self.by_data_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_data_id.is_empty()
    }

    /// Estimated heap bytes of everything remembered: the strings (each
    /// `data_id` and message id is held twice, in its map and its expiry
    /// record), the two hash tables and the two expiry B-trees. O(1).
    pub fn heap_bytes(&self) -> u64 {
        let bytes = self.string_bytes
            + hash_table::<(String, (DateTime<Utc>, u64))>(self.by_data_id.capacity())
            + hash_table::<String>(self.ids.capacity())
            + btree::<(DateTime<Utc>, u64), String>(self.expiry.len())
            + btree::<(DateTime<Utc>, u64), String>(self.id_expiry.len());
        bytes as u64
    }

    /// A copy of `s` to hold, counted in [`Self::heap_bytes`].
    fn held(&mut self, s: &str) -> String {
        self.owned(s.to_owned())
    }

    /// `s`, now held: counted in [`Self::heap_bytes`].
    fn owned(&mut self, s: String) -> String {
        self.string_bytes += s.capacity();
        s
    }

    /// Account for the string an expiry insert replaced (a sequence number
    /// that wrapped onto a live record).
    fn track_replaced(&mut self, replaced: Option<String>) {
        if let Some(old) = replaced {
            self.string_bytes -= old.capacity();
        }
    }

    fn remove_id(&mut self, id: &str) {
        if let Some(removed) = self.ids.take(id) {
            self.string_bytes -= removed.capacity();
        }
    }

    /// Drop `data_id` only if `seq` is its current record — a later re-queue
    /// (newer pubtime) owns the entry and keeps it alive.
    fn remove_if_current(&mut self, data_id: &str, seq: u64) {
        if self.by_data_id.get(data_id).map(|e| e.1) == Some(seq) {
            if let Some((key, _)) = self.by_data_id.remove_entry(data_id) {
                self.string_bytes -= key.capacity();
            }
        }
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        let cutoff = now - self.window;
        while let Some(entry) = self.expiry.first_entry() {
            if entry.key().0 >= cutoff {
                break;
            }
            let seq = entry.key().1;
            let data_id = entry.remove();
            self.string_bytes -= data_id.capacity();
            self.remove_if_current(&data_id, seq);
        }
        while let Some(entry) = self.id_expiry.first_entry() {
            if entry.key().0 >= cutoff {
                break;
            }
            let id = entry.remove();
            self.string_bytes -= id.capacity();
            self.remove_id(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn n(id: &str, data_id: &str, pub_secs: i64) -> Notification {
        Notification {
            topic: "cache/a/wis2/x/data".into(),
            centre_id: Some("x".into()),
            id: id.into(),
            data_id: data_id.into(),
            pubtime: Utc.timestamp_opt(1_700_000_000 + pub_secs, 0).unwrap(),
            datetime: None,
            start_datetime: None,
            end_datetime: None,
            geometry: None,
            integrity: None,
            content: None,
            links: vec![],
            metadata_id: None,
            wigos_station_identifier: None,
            global_cache: None,
            extra: Default::default(),
        }
    }

    /// [`n`] on `centre`'s topic.
    fn from(centre: &str, id: &str, data_id: &str, pub_secs: i64) -> Notification {
        Notification {
            topic: format!("cache/a/wis2/{centre}/data"),
            centre_id: Some(centre.into()),
            ..n(id, data_id, pub_secs)
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + secs, 0).unwrap()
    }

    /// A notification on one centre's topic naming another centre's
    /// `data_id`, sent first with a later `pubtime`, leaves that centre's
    /// notification and its cache copies to be judged on their own; each
    /// centre's copies still collapse.
    #[test]
    fn duplicates_are_suppressed_per_centre() {
        let mut d = Dedup::new(Duration::hours(1));
        assert_eq!(
            d.accept_at(&from("fi-fmi", "f1", "d1", 600), at(0)),
            Verdict::Accept
        );
        assert_eq!(
            d.accept_at(&from("se-smhi", "s1", "d1", 0), at(1)),
            Verdict::Accept
        );
        assert_eq!(
            d.accept_at(&from("se-smhi", "s2", "d1", 0), at(2)),
            Verdict::DuplicateData
        );
        assert_eq!(
            d.accept_at(&from("fi-fmi", "f2", "d1", 600), at(3)),
            Verdict::DuplicateData
        );
        // Message ids are scoped the same way.
        assert_eq!(
            d.accept_at(&from("se-smhi", "f1", "d2", 0), at(4)),
            Verdict::Accept
        );
        assert_eq!(
            d.accept_at(&from("se-smhi", "f1", "d3", 0), at(5)),
            Verdict::DuplicateId
        );
        assert_eq!(d.len(), 3);
    }

    /// A `pubtime` past the skew is refused and leaves nothing behind: the
    /// centre's genuine notification and its copies are judged as if it
    /// never came.
    #[test]
    fn a_pubtime_past_the_skew_is_refused_and_not_recorded() {
        let skew = crate::notification::MAX_PUBTIME_SKEW.num_seconds();
        let mut d = Dedup::new(Duration::hours(1));
        assert_eq!(
            d.accept_at(&n("far", "d1", 100 * 365 * 86_400), at(0)),
            Verdict::FuturePubtime
        );
        assert_eq!(
            d.accept_at(&n("ahead", "d1", skew + 1), at(0)),
            Verdict::FuturePubtime
        );
        assert!(d.is_empty() && d.ids.is_empty());
        assert_eq!(d.heap_bytes(), 0);
        assert_eq!(d.accept_at(&n("m1", "d1", 0), at(1)), Verdict::Accept);
        assert_eq!(
            d.accept_at(&n("m2", "d1", 0), at(2)),
            Verdict::DuplicateData
        );
        // Up to the skew ahead is still a notification like any other.
        assert_eq!(d.accept_at(&n("m3", "d1", skew), at(3)), Verdict::Accept);
    }

    #[test]
    fn six_cache_copies_collapse_to_one_and_newer_pubtime_wins() {
        let mut d = Dedup::new(Duration::hours(1));
        assert_eq!(d.accept_at(&n("m1", "d1", 0), at(0)), Verdict::Accept);
        for i in 2..=6 {
            assert_eq!(
                d.accept_at(&n(&format!("m{i}"), "d1", 0), at(i)),
                Verdict::DuplicateData
            );
        }
        // Same message id again = redelivery.
        assert_eq!(d.accept_at(&n("m1", "d1", 0), at(7)), Verdict::DuplicateId);
        // Older revision arriving late is dropped; a newer one is accepted.
        assert_eq!(
            d.accept_at(&n("m7", "d1", -5), at(8)),
            Verdict::DuplicateData
        );
        assert_eq!(d.accept_at(&n("m8", "d1", 30), at(9)), Verdict::Accept);
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn window_expiry_forgets_old_entries() {
        let mut d = Dedup::new(Duration::minutes(10));
        assert_eq!(d.accept_at(&n("a", "d1", 0), at(0)), Verdict::Accept);
        assert_eq!(
            d.accept_at(&n("b", "d1", 0), at(60)),
            Verdict::DuplicateData
        );
        // After the window the same data_id/pubtime is new again.
        assert_eq!(d.accept_at(&n("c", "d1", 0), at(700)), Verdict::Accept);
        assert_eq!(d.accept_at(&n("a", "d2", 0), at(701)), Verdict::Accept);
    }

    #[test]
    fn requeued_data_id_survives_first_expiry_record() {
        let mut d = Dedup::new(Duration::minutes(10));
        d.accept_at(&n("a", "d1", 0), at(0));
        d.accept_at(&n("b", "d1", 100), at(300)); // newer revision re-queues d1
                                                  // First record (t=0) expires at t=601 but d1 must still be known.
        assert_eq!(
            d.accept_at(&n("c", "d1", 100), at(650)),
            Verdict::DuplicateData
        );
    }

    /// The strings counted follow every insert, re-queue and expiry: once
    /// the window has passed, only the newest notification's are held.
    #[test]
    fn heap_bytes_follow_inserts_and_expiry() {
        let mut d = Dedup::new(Duration::minutes(10));
        assert_eq!(d.heap_bytes(), 0);
        d.accept_at(&n("m1", "data-1", 0), at(0));
        d.accept_at(&n("m2", "data-1", 30), at(1)); // re-queues data-1
        d.accept_at(&n("m3", "data-22", 0), at(2));
        // Each message id twice; data-1 in the map once and in two expiry
        // records, data-22 twice; every one scoped to centre "x" ("x/").
        assert_eq!(d.string_bytes, 3 * 2 * 4 + 3 * 8 + 2 * 9);
        assert!(d.heap_bytes() > d.string_bytes as u64);
        d.accept_at(&n("m4", "d4", 0), at(700));
        assert_eq!(d.string_bytes, 2 * 4 + 2 * 4);
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn hard_cap_evicts_oldest() {
        let mut d = Dedup::new(Duration::hours(24));
        // Same receipt second for all (the window never prunes); the
        // sequence number orders them.
        for i in 0..(MAX_ENTRIES + 10) {
            d.accept_at(&n(&format!("m{i}"), &format!("d{i}"), 0), at(0));
        }
        assert_eq!(d.len(), MAX_ENTRIES);
        // d0..d9 were evicted → d0 accepted again (which evicts d10); d11 is
        // still known.
        assert_eq!(d.accept_at(&n("again", "d0", 0), at(1)), Verdict::Accept);
        assert_eq!(
            d.accept_at(&n("again2", "d11", 0), at(1)),
            Verdict::DuplicateData
        );
    }
}
