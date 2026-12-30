//! Files a prober is told of rather than finds (#1765).
//!
//! A push feed (WIS2 notifications) names each file as it is published.
//! [`TemplateProber::announce`] takes such a name: only a key the prober
//! would look for itself counts, so an announcement chooses among the
//! configured files and can name no other. The file settles at once, as a
//! producer announces a file it has finished writing.
//!
//! # What the polls still do
//!
//! A feed can be interrupted, start late or drop a message. The polls make
//! good for it, without a HEAD for each file that will be announced anyway:
//!
//! - A slot not begun costs its sentinel's HEAD per poll, as ever. Found
//!   absent while the caller listens ([`TemplateProber::set_listening`]),
//!   it says that every file of the slot is still to be announced.
//! - Such a slot's missing files are not looked for, until
//!   [`TemplateSpec::run_grace`](super::TemplateSpec::run_grace) after its
//!   first file. Those of a lead the feed has passed, a later one being
//!   whole, are looked for at the next poll.
//! - Any other slot is probed as if there were no feed: one begun before
//!   the caller listened, and every slot after an interruption.
//!
//! # Serving a slot before it is whole
//!
//! [`TemplateProber::whole_leads`] lists the files of the leads that are
//! whole in the slots not published yet as well, so a caller can serve a
//! run step by step.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use object_store::path::Path as ObjectPath;

use super::{FileState, Member, ProbeReport, ProbedFile, Slot, TemplateProber};
use crate::ObjectVersion;

/// The files of each slot in the window, by key.
pub(super) type Names = BTreeMap<DateTime<Utc>, HashMap<ObjectPath, Member>>;

/// What an announced key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Announced {
    /// None of the source's files, or one outside the window.
    Other,
    /// A file already known at that size.
    Known,
    /// A file not known, or known at another size.
    New,
}

/// Fill in what a HEAD tells of a file known by its announced size only, so
/// that the same file is not taken for another.
pub(super) fn complete(known: &mut ObjectVersion, found: &ObjectVersion) {
    if *known == ObjectVersion::sized(found.size) {
        known.clone_from(found);
    }
}

impl TemplateProber {
    /// Whether, from now on, every new file is announced. `false` also
    /// forgets what was concluded from it: after an interruption, call it
    /// with `false`, then `true` once the feed is back.
    pub fn set_listening(&mut self, listening: bool) {
        self.listening = listening;
        if !listening {
            for slot in self.slots.values_mut() {
                slot.heard_whole = false;
            }
        }
    }

    /// Settle the file `key`, `size` bytes long, as announced at `now`.
    /// Call [`Self::publish_announced`] after the last of a batch. No
    /// [`ProbeReport`] names the file, in a published slot either: a caller
    /// told [`Announced::New`] reads the listing again. Without a
    /// size the file is left to the polls, which then look for its slot's.
    pub fn announce(
        &mut self,
        key: &ObjectPath,
        size: Option<u64>,
        now: DateTime<Utc>,
    ) -> Announced {
        let Some((time, member)) = self.named(key, now) else {
            return Announced::Other;
        };
        let Some(size) = size else {
            self.slots.entry(time).or_default().heard_whole = false;
            return Announced::Known;
        };
        if self.spec.max_size.is_some_and(|max| size > max) {
            return Announced::Other;
        }
        let slot = self.slots.entry(time).or_default();
        slot.announced = true;
        slot.sentinel_seen.get_or_insert(now);
        slot.without.remove(&member);
        match slot.files.get(&member) {
            Some(FileState::Settled { version, .. }) if version.size == size => Announced::Known,
            _ => {
                let version = ObjectVersion::sized(size);
                let recheck = false;
                slot.files
                    .insert(member, FileState::Settled { version, recheck });
                Announced::New
            }
        }
    }

    /// Have the next poll HEAD the settled file `key`, whose removal was
    /// announced: the server decides whether it is gone. Returns whether
    /// `key` is a file of the source.
    pub fn announce_removal(&mut self, key: &ObjectPath, now: DateTime<Utc>) -> bool {
        let Some((time, member)) = self.named(key, now) else {
            return false;
        };
        let slot = self.slots.get_mut(&time);
        if let Some(FileState::Settled { recheck, .. }) =
            slot.and_then(|slot| slot.files.get_mut(&member))
        {
            *recheck = true;
        }
        true
    }

    /// Publish the slots the announcements made whole.
    pub fn publish_announced(&mut self, now: DateTime<Utc>) -> ProbeReport {
        let mut report = ProbeReport::default();
        self.publish(now, &mut report);
        report
    }

    /// [`Self::files`], and the files of the whole leads of the slots not
    /// published yet: those with a settled file of every parameter that has
    /// the lead.
    pub fn whole_leads(&self) -> Vec<ProbedFile> {
        let mut files = Vec::new();
        for (&time, slot) in &self.slots {
            let whole = self.whole(slot);
            let settled = self.settled(time, slot);
            files.extend(
                settled
                    .into_iter()
                    .filter(|file| slot.published || whole.contains(&file.lead)),
            );
        }
        files
    }

    /// Whether the slot at `time` has been published.
    pub fn is_published(&self, time: DateTime<Utc>) -> bool {
        self.slots.get(&time).is_some_and(|slot| slot.published)
    }

    /// Which file `key` names, of the slots in the window at `now`.
    fn named(&mut self, key: &ObjectPath, now: DateTime<Utc>) -> Option<(DateTime<Utc>, Member)> {
        let times = self.slot_times(now);
        self.names.retain(|time, _| times.contains(time));
        times.into_iter().find_map(|time| {
            if !self.names.contains_key(&time) {
                let members = self.members.iter();
                let keys = members.map(|&member| (self.member_key(time, member).into(), member));
                let keys = keys.collect();
                self.names.insert(time, keys);
            }
            let member = self.names.get(&time)?.get(key)?;
            Some((time, *member))
        })
    }

    /// The leads of `slot` whose every file has settled.
    fn whole(&self, slot: &Slot) -> BTreeSet<Option<u32>> {
        let mut whole: BTreeSet<_> = self.members.iter().map(|member| member.lead).collect();
        for member in &self.members {
            if !matches!(slot.files.get(member), Some(FileState::Settled { .. })) {
                whole.remove(&member.lead);
            }
        }
        whole
    }

    /// The missing files of `slot` a poll leaves to the feed.
    pub(super) fn awaited(&self, slot: &Slot, now: DateTime<Utc>) -> BTreeSet<Member> {
        if !slot.heard_whole || !slot.announced || slot.is_graced(now, self.spec.run_grace) {
            return BTreeSet::new();
        }
        let newest = self.whole(slot).pop_last();
        let missing = self.members.iter().filter(|&&member| !slot.is_seen(member));
        missing
            .filter(|member| newest.is_none_or(|newest| member.lead > newest))
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::{Schedule, TemplateParameter, TemplateSpec};
    use super::*;
    use crate::discovery::TimeWindow;
    use crate::test_store::MetaStore;
    use crate::DataStore;

    const RUN: &str = "2026-12-30T00:00:00Z";
    const UPLOADED: &str = "2026-12-30T03:46:00Z";

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn key(token: &str, lead: u32) -> String {
        format!("gdps/20261230/00/{lead:03}/20261230T00Z_{token}_PT{lead:03}H.grib2")
    }

    /// Temperature at 0, 3 and 6 h, precipitation from 3 h on.
    fn setup() -> (Arc<MetaStore>, DataStore, TemplateProber) {
        let parameter = |token: &str, leads: &[u32]| TemplateParameter {
            token: token.into(),
            leads: leads.to_vec(),
        };
        let spec = TemplateSpec {
            parameters: vec![parameter("T", &[0, 3, 6]), parameter("P", &[3, 6])],
            prefix_pattern: "%Y%m%d/{run}/{lead:3}".into(),
            time_window: Some(TimeWindow::parse("PT6H").unwrap()),
            run_grace: chrono::Duration::hours(2),
            ..TemplateSpec::new(
                "gdps",
                "%Y%m%dT{run}Z_{parameter}_PT{lead:3}H.grib2",
                Schedule::Runs {
                    run_hours: vec![0, 12],
                },
                "gdps",
            )
        };
        let meta = Arc::new(MetaStore::default());
        let store = DataStore::new(meta.clone());
        (meta, store, TemplateProber::new(spec).unwrap())
    }

    fn upload(meta: &MetaStore, token: &str, lead: u32) {
        meta.set(&key(token, lead), 100, Some(at(UPLOADED)));
    }

    fn announce(prober: &mut TemplateProber, token: &str, lead: u32, now: &str) -> Announced {
        prober.announce(&key(token, lead).into(), Some(100), at(now))
    }

    fn keys(files: &[ProbedFile]) -> Vec<String> {
        files.iter().map(|file| file.key.clone()).collect()
    }

    /// A run announced from its first file on is served lead by lead and
    /// published whole, and no poll HEADs any file of it but the sentinel
    /// before it appeared. The recheck that follows takes the files on the
    /// server for those announced.
    #[test]
    fn an_announced_run_is_served_by_lead_without_a_request() {
        let (meta, store, mut prober) = setup();
        prober.set_listening(true);
        prober.poll(&store, at("2026-12-30T03:40:00Z")).unwrap();
        assert_eq!(meta.take_headed(), [key("T", 0)]);

        assert_eq!(
            announce(&mut prober, "P", 3, "2026-12-30T03:45:00Z"),
            Announced::New
        );
        assert_eq!(
            announce(&mut prober, "P", 3, "2026-12-30T03:45:01Z"),
            Announced::Known
        );
        assert!(prober.whole_leads().is_empty(), "no lead is whole");
        announce(&mut prober, "T", 0, "2026-12-30T03:46:00Z");
        assert_eq!(keys(&prober.whole_leads()), [key("T", 0)]);
        assert!(prober.files().is_empty(), "the run is not");
        announce(&mut prober, "T", 3, "2026-12-30T03:46:00Z");
        assert_eq!(
            keys(&prober.whole_leads()),
            [key("T", 0), key("T", 3), key("P", 3)]
        );
        for lead in [0, 3, 6] {
            upload(&meta, "T", lead);
        }
        upload(&meta, "P", 3);
        upload(&meta, "P", 6);
        prober.poll(&store, at("2026-12-30T03:50:00Z")).unwrap();
        assert_eq!(meta.take_headed(), Vec::<String>::new());

        announce(&mut prober, "T", 6, "2026-12-30T03:55:00Z");
        announce(&mut prober, "P", 6, "2026-12-30T03:55:00Z");
        let report = prober.publish_announced(at("2026-12-30T03:55:00Z"));
        assert_eq!(report.published, [at(RUN)]);
        assert!(prober.is_published(at(RUN)));
        assert_eq!(prober.files(), prober.whole_leads());
        assert_eq!(prober.files().len(), 5);

        let report = prober.poll(&store, at("2026-12-30T04:30:00Z")).unwrap();
        assert_eq!(meta.take_headed(), [key("T", 0)]);
        assert!(!report.changed(), "{report:?}");
        assert_eq!(
            prober.files()[0].version.last_modified,
            Some(at(UPLOADED)),
            "the version is now the server's"
        );
    }

    /// A file the feed passed over is looked for by the next poll; those it
    /// has not come to are not, until the run's grace has passed.
    #[test]
    fn a_file_the_feed_missed_is_looked_for() {
        let (meta, store, mut prober) = setup();
        prober.set_listening(true);
        prober.poll(&store, at("2026-12-30T03:40:00Z")).unwrap();
        for lead in [0, 3, 6] {
            upload(&meta, "T", lead);
        }
        upload(&meta, "P", 3);
        for (token, lead) in [("T", 0), ("T", 3)] {
            announce(&mut prober, token, lead, "2026-12-30T03:46:00Z");
        }
        meta.take_headed();
        prober.poll(&store, at("2026-12-30T03:50:00Z")).unwrap();
        assert_eq!(meta.take_headed(), Vec::<String>::new());

        // Lead 6 is whole, and P at 3 h was never announced.
        announce(&mut prober, "T", 6, "2026-12-30T03:58:00Z");
        announce(&mut prober, "P", 6, "2026-12-30T03:58:00Z");
        prober.poll(&store, at("2026-12-30T04:00:00Z")).unwrap();
        assert_eq!(meta.take_headed(), [key("P", 3)]);
        assert!(prober.is_published(at(RUN)));

        // Past the grace everything missing is.
        let (meta, store, mut prober) = setup();
        prober.set_listening(true);
        prober.poll(&store, at("2026-12-30T03:40:00Z")).unwrap();
        announce(&mut prober, "T", 0, "2026-12-30T03:46:00Z");
        meta.take_headed();
        prober.poll(&store, at("2026-12-30T05:47:00Z")).unwrap();
        let mut headed = meta.take_headed();
        headed.sort();
        assert_eq!(headed, [key("P", 3), key("T", 3), key("P", 6), key("T", 6)]);
        assert!(prober.is_published(at(RUN)), "without them");
        assert!(prober.published_without(at(RUN), 0, 3));

        // One of them, announced later still, joins the published run.
        assert_eq!(prober.files().len(), 1);
        assert_eq!(
            announce(&mut prober, "T", 3, "2026-12-30T06:00:00Z"),
            Announced::New
        );
        let report = prober.publish_announced(at("2026-12-30T06:00:00Z"));
        assert!(!report.changed(), "the caller knows from the announcement");
        assert_eq!(keys(&prober.files()), [key("T", 0), key("T", 3)]);
        assert!(!prober.published_without(at(RUN), 0, 3), "it has come");
        assert!(prober.published_without(at(RUN), 1, 3));
    }

    /// A run begun before the feed, or during an interruption of it, is
    /// probed as if there were none.
    #[test]
    fn a_run_the_feed_may_have_missed_the_start_of_is_probed() {
        // Its first files were there before anybody listened.
        let (meta, store, mut prober) = setup();
        upload(&meta, "T", 0);
        prober.set_listening(true);
        prober.poll(&store, at("2026-12-30T04:00:00Z")).unwrap();
        announce(&mut prober, "T", 3, "2026-12-30T04:01:00Z");
        meta.take_headed();
        prober.poll(&store, at("2026-12-30T04:10:00Z")).unwrap();
        assert_eq!(meta.take_headed().len(), 3);

        // Interrupted after its first file.
        let (meta, store, mut prober) = setup();
        prober.set_listening(true);
        prober.poll(&store, at("2026-12-30T03:40:00Z")).unwrap();
        announce(&mut prober, "T", 0, "2026-12-30T03:46:00Z");
        prober.set_listening(false);
        prober.set_listening(true);
        meta.take_headed();
        prober.poll(&store, at("2026-12-30T03:50:00Z")).unwrap();
        assert_eq!(meta.take_headed().len(), 4);
    }

    /// Only a file the prober would look for can be announced.
    #[test]
    fn an_announcement_names_a_configured_file_or_nothing() {
        let (_, _, mut prober) = setup();
        let now = at("2026-12-30T04:00:00Z");
        for other in [
            "gdps/20261230/00/003/20261230T00Z_Q_PT003H.grib2",
            "gdps/20261230/00/009/20261230T00Z_T_PT009H.grib2",
            "gdps/20261229/00/003/20261229T00Z_T_PT003H.grib2",
            "20261230/00/003/20261230T00Z_T_PT003H.grib2",
            "etc/passwd",
        ] {
            assert_eq!(
                prober.announce(&other.into(), Some(100), now),
                Announced::Other,
                "{other}"
            );
        }
        assert!(prober.whole_leads().is_empty());

        // Announced again at another size, it is another file.
        prober.announce(&key("T", 0).into(), Some(100), now);
        assert_eq!(
            prober.announce(&key("T", 0).into(), Some(120), now),
            Announced::New
        );
        assert_eq!(prober.whole_leads()[0].version.size, 120);
    }

    /// A removal announced is checked with the server, which may still hold
    /// the file; a file announced without its size is looked for.
    #[test]
    fn what_an_announcement_cannot_settle_is_left_to_the_next_poll() {
        let (meta, store, mut prober) = setup();
        prober.set_listening(true);
        prober.poll(&store, at("2026-12-30T03:40:00Z")).unwrap();
        for lead in [0, 3, 6] {
            announce(&mut prober, "T", lead, "2026-12-30T03:46:00Z");
            upload(&meta, "T", lead);
        }
        meta.take_headed();
        let now = at("2026-12-30T03:50:00Z");
        assert!(!prober.announce_removal(&"other".into(), now));
        assert!(prober.announce_removal(&key("T", 0).into(), now));
        assert!(prober.announce_removal(&key("T", 3).into(), now));
        meta.remove(&key("T", 3));
        prober.poll(&store, now).unwrap();
        assert_eq!(meta.take_headed(), [key("T", 0), key("T", 3)]);
        assert_eq!(keys(&prober.whole_leads()), [key("T", 0)]);

        assert_eq!(
            prober.announce(&key("P", 6).into(), None, now),
            Announced::Known
        );
        prober.poll(&store, at("2026-12-30T04:00:00Z")).unwrap();
        assert_eq!(meta.take_headed().len(), 3, "T at 3 h, P at 3 and 6 h");
    }
}
