//! Which radar sites a polar-volume source may register (#1619): the bound
//! on a `NOD`, the check of a volume's `NOD` against its object key, and the
//! cap on the sites of one source; and when a site absent from the catalog
//! may be dropped.
//!
//! The server registers a collection for every site a catalog holds and, by
//! default, drops none until an explicit reload (#1462, #1511), so a producer
//! writing a changing or garbled `NOD` would otherwise add collections
//! without end.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::engine::EngineError;

/// The longest `NOD` a site is registered under. ODIM NODs are five
/// characters; the site's becomes part of a collection id and a metric label.
pub(crate) const MAX_NOD_LEN: usize = 16;

/// How often a source over its cap logs it.
const OVER_CAP_WARN_EVERY: Duration = Duration::from_secs(3600);

/// The shortest `[odim] forget_sites_after`: well past [`MAX_ABSENCE_STEP`]
/// and an ordinary outage.
const MIN_FORGET_AFTER: Duration = Duration::from_secs(24 * 3600);

/// The most one new volume time of a source adds to its sites' absence. It
/// bounds what the first volumes after an outage of the whole source count,
/// while the other sites' are still to come.
const MAX_ABSENCE_STEP: Duration = Duration::from_secs(3600);

/// The placeholder of [`NodKeyPattern`].
const NOD: &str = "{nod}";

/// Whether `nod` is safe to embed verbatim in a URL-routed collection id
/// (`{base}-{nod}`) and a WMS `LAYERS` token: **purely ASCII alphanumeric**,
/// non-empty and at most [`MAX_NOD_LEN`] characters. ODIM NODs are exactly
/// that (5 chars, e.g. `fivih`), so this passes every well-formed code.
/// Forbidding the `-` separator inside a nod also makes the per-site id
/// `{base}-{nod}` unambiguous — two different sources can never derive the
/// same id (`radar-a` + `b-fivih` vs `radar-a-b` + `fivih` would otherwise
/// both yield `radar-a-b-fivih`).
pub(crate) fn is_url_safe_nod(nod: &str) -> bool {
    !nod.is_empty() && nod.len() <= MAX_NOD_LEN && nod.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Where a source's layout names the radar (`[odim] nod_key_pattern`): the
/// last segments of an object key or path, with `{nod}` once and `*` for any
/// run of characters inside a segment. `{nod}/*/*` is a file two levels below
/// its radar's folder, `*_{nod}_PVOL.h5` a file named after its radar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodKeyPattern {
    segments: Vec<String>,
}

impl NodKeyPattern {
    pub(crate) fn parse(pattern: &str) -> Result<Self, EngineError> {
        let segments: Vec<String> = pattern.split('/').map(str::to_string).collect();
        let rest = pattern.replacen(NOD, "", 1);
        if rest.len() == pattern.len()
            || rest.contains(['{', '}'])
            || segments.iter().any(String::is_empty)
        {
            return Err(EngineError::BadNodKeyPattern {
                pattern: pattern.to_string(),
            });
        }
        Ok(NodKeyPattern { segments })
    }

    /// Whether the layout puts a volume of radar `nod` at `key`. ASCII case is
    /// ignored: a producer may name its folders in capitals. A key shorter
    /// than the pattern, or of another shape, confirms no radar.
    pub(crate) fn confirms(&self, key: &str, nod: &str) -> bool {
        let mut key = key.rsplit('/');
        self.segments.iter().rev().all(|segment| {
            key.next().is_some_and(|part| {
                let expected = segment.replace(NOD, nod).to_ascii_lowercase();
                matches_wildcard(&expected, &part.to_ascii_lowercase())
            })
        })
    }
}

/// Whether `text` matches `pattern`, whose `*`s stand for any run of
/// characters, the empty one included.
fn matches_wildcard(pattern: &str, text: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return pattern == text;
    };
    let Some(mut text) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = rest.split('*').collect();
    // Never empty: the part after the last `*`, which must end the text.
    let last = parts.pop().unwrap_or_default();
    // The leftmost place of each part leaves the most for those after it.
    for part in parts {
        let Some(at) = text.find(part) else {
            return false;
        };
        text = &text[at + part.len()..];
    }
    text.ends_with(last)
}

/// What bounds a source's catalog.
#[derive(Debug, Clone)]
pub(crate) struct CatalogRules {
    /// Newest volumes kept per site (`[odim] max_files`).
    pub(crate) max_files: Option<usize>,
    /// Most sites registered (`[odim] max_sites`).
    pub(crate) max_sites: usize,
    /// `None` takes a volume's `NOD` from the file alone.
    pub(crate) nod_key: Option<NodKeyPattern>,
    /// How long a registered site may be absent before it is dropped
    /// (`[odim] forget_sites_after`). `None` keeps it.
    pub(crate) forget_after: Option<Duration>,
}

impl CatalogRules {
    pub(crate) fn from_config(config: &ds_core::config::OdimConfig) -> Result<Self, EngineError> {
        if config.max_sites == 0 {
            return Err(EngineError::ZeroMaxSites);
        }
        let nod_key = config.nod_key_pattern.as_deref();
        Ok(CatalogRules {
            max_files: config.max_files,
            max_sites: config.max_sites,
            nod_key: nod_key.map(NodKeyPattern::parse).transpose()?,
            forget_after: (config.forget_sites_after.as_deref())
                .map(parse_forget_after)
                .transpose()?,
        })
    }

    /// The defaults, with `max_files`.
    pub(crate) fn keeping(max_files: Option<usize>) -> Self {
        CatalogRules {
            max_files,
            max_sites: ds_core::config::DEFAULT_MAX_SITES,
            nod_key: None,
            forget_after: None,
        }
    }

    /// Whether the volume of radar `nod` at `key` may join the catalog.
    pub(crate) fn confirms(&self, key: &str, nod: &str) -> bool {
        self.nod_key
            .as_ref()
            .is_none_or(|pattern| pattern.confirms(key, nod))
    }
}

/// An `[odim] forget_sites_after`.
fn parse_forget_after(value: &str) -> Result<Duration, EngineError> {
    ds_core::datetime::parse_iso8601_duration(value)
        .ok()
        .and_then(|after| after.to_std().ok())
        .filter(|after| *after >= MIN_FORGET_AFTER)
        .ok_or_else(|| EngineError::BadForgetSitesAfter {
            value: value.to_string(),
        })
}

/// A site's place among its source's `[odim] max_sites` (#1619), taken with
/// [`crate::PolarVolumeEngine::hold_site`]: held by each of its views, and by
/// whoever lists the site as registered.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SiteSlot(());

/// The sites of one engine that hold a place in its cap although the catalog
/// may have no volume of theirs: those whose [`SiteSlot`] someone holds. The
/// server holds one for every site it registered until a reload or
/// [`SiteSlots::absent_for`] drops the site, so the cap counts collections,
/// not only the sites of one scan, and dropping a site frees its place.
#[derive(Default)]
pub(crate) struct SiteSlots {
    views: Mutex<HashMap<String, Weak<SiteSlot>>>,
    absence: Mutex<AbsenceClock>,
    warned: Mutex<Option<Instant>>,
}

impl SiteSlots {
    /// `nod`'s place, for a view or a registration of it to hold.
    pub(crate) fn hold(&self, nod: &str) -> Arc<SiteSlot> {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = views.get(nod).and_then(Weak::upgrade) {
            return slot;
        }
        let slot = Arc::default();
        views.insert(nod.to_string(), Arc::downgrade(&slot));
        slot
    }

    /// The sites whose place someone holds.
    pub(crate) fn held(&self) -> HashSet<String> {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.retain(|_, slot| slot.strong_count() > 0);
        views.keys().cloned().collect()
    }

    /// Count a good scan towards the absence of the held sites it did not
    /// find ([`AbsenceClock`]). `complete` is whether it listed and read
    /// everything, `newest` its catalog's newest volume time not in the
    /// future.
    pub(crate) fn note_scan(
        &self,
        present: impl Fn(&str) -> bool,
        complete: bool,
        newest: Option<DateTime<Utc>>,
        now: Instant,
    ) {
        let held = self.held();
        let mut absence = self.absence.lock().unwrap_or_else(|e| e.into_inner());
        absence.advance(&held, present, complete, newest, now);
    }

    /// The held sites absent for at least `limit`.
    pub(crate) fn absent_for(&self, limit: Duration) -> HashSet<String> {
        let absence = self.absence.lock().unwrap_or_else(|e| e.into_inner());
        let long = absence.absent.iter().filter(|(_, time)| **time >= limit);
        long.map(|(nod, _)| nod.clone()).collect()
    }

    /// Add `time` to every absence counted so far.
    pub(crate) fn lengthen_absences(&self, time: Duration) {
        let mut absence = self.absence.lock().unwrap_or_else(|e| e.into_inner());
        absence.absent.values_mut().for_each(|t| *t += time);
    }

    /// Log the sites a scan left out, at most once per
    /// [`OVER_CAP_WARN_EVERY`].
    pub(crate) fn warn_over_cap(
        &self,
        collection_id: &str,
        max_sites: usize,
        over: &HashSet<String>,
    ) {
        if over.is_empty() || !self.may_warn(Instant::now()) {
            return;
        }
        let mut nods: Vec<&str> = over.iter().map(String::as_str).collect();
        nods.sort_unstable();
        nods.truncate(5);
        tracing::warn!(
            "[{collection_id}] PVOL source has more radar sites than `max_sites` = {max_sites}: \
             {} left out, among them {}. Raise `[odim] max_sites` if they are radars; if \
             registered sites are stray, a reload drops those without volumes, and \
             `forget_sites_after` does so without one",
            over.len(),
            nods.join(", ")
        );
    }

    fn may_warn(&self, now: Instant) -> bool {
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        let due = warned.is_none_or(|at| now.duration_since(at) >= OVER_CAP_WARN_EVERY);
        if due {
            *warned = Some(now);
        }
        due
    }
}

/// How long each registered site has been absent from a source that goes on
/// delivering (#1619). An outage must not drop sites one by one (#1462,
/// #1511), so time counts only as far as the source's newest volume time
/// moves: nothing while the whole source is silent, unreachable or listed in
/// part. The first volumes after such an outage count at most
/// [`MAX_ABSENCE_STEP`], since the other sites' may land minutes later.
#[derive(Debug, Default)]
struct AbsenceClock {
    /// The newest volume time last seen, and when it was first seen.
    newest: Option<(DateTime<Utc>, Instant)>,
    /// By site, starting at the first scan that did not find it.
    absent: HashMap<String, Duration>,
}

impl AbsenceClock {
    fn advance(
        &mut self,
        held: &HashSet<String>,
        present: impl Fn(&str) -> bool,
        complete: bool,
        newest: Option<DateTime<Utc>>,
        now: Instant,
    ) {
        let mut delivered = Duration::ZERO;
        if let Some(newest) = newest {
            match self.newest {
                Some((last, _)) if last == newest => {}
                last => {
                    if let Some((last, seen)) = last.filter(|_| complete) {
                        // Negative, a volume gone from the catalog, is none.
                        let moved = (newest - last).to_std().unwrap_or_default();
                        let elapsed = now.saturating_duration_since(seen);
                        delivered = moved.min(elapsed).min(MAX_ABSENCE_STEP);
                    }
                    self.newest = Some((newest, now));
                }
            }
        }
        self.absent
            .retain(|nod, _| held.contains(nod) && !present(nod));
        self.absent.values_mut().for_each(|time| *time += delivered);
        if complete {
            for nod in held.iter().filter(|nod| !present(nod)) {
                self.absent.entry(nod.clone()).or_default();
            }
        }
    }
}

/// The sites of `asking`, each with its number of volumes, that have no place
/// among `max_sites`. Those `holding` one keep it. The free places go to the
/// sites the catalog being replaced already has (`known`), then to those with
/// the most volumes, since a garbled `NOD` seldom repeats, then by name.
pub(crate) fn sites_over_cap(
    asking: &HashMap<&str, usize>,
    holding: &HashSet<String>,
    known: impl Fn(&str) -> bool,
    max_sites: usize,
) -> HashSet<String> {
    let free = max_sites.saturating_sub(holding.len());
    let mut asking: Vec<(bool, std::cmp::Reverse<usize>, &str)> = asking
        .iter()
        .filter(|(nod, _)| !holding.contains(**nod))
        .map(|(nod, volumes)| (!known(nod), std::cmp::Reverse(*volumes), *nod))
        .collect();
    if asking.len() <= free {
        return HashSet::new();
    }
    asking.sort_unstable();
    let over = asking.into_iter().skip(free);
    over.map(|(.., nod)| nod.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accepts well-formed ODIM codes and rejects any NOD that would break URL
    /// routing if used in a `{base}-{nod}` collection id, or make a long one.
    #[test]
    fn is_url_safe_nod_accepts_codes_rejects_routing_breakers() {
        let longest = "a".repeat(MAX_NOD_LEN);
        for ok in ["fivih", "fianj", "se1", "ukabc2", &longest] {
            assert!(is_url_safe_nod(ok), "{ok} should be accepted");
        }
        // Routing-breakers, degenerate boundary separators, and any nod with
        // a `-`/`_` (which could make `{base}-{nod}` collide across sources).
        let too_long = "a".repeat(MAX_NOD_LEN + 1);
        for bad in [
            "", "fi/bad", "fi?x", "fi#x", "fi bad", "fiäö", "a.b", "-", "_", "-a", "a-", "_x",
            "x_", "b-fivih", "uk-abc_2", &too_long,
        ] {
            assert!(!is_url_safe_nod(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn a_key_pattern_confirms_only_the_radar_its_layout_names() {
        let folder = NodKeyPattern::parse("{nod}/*/*").unwrap();
        let key = "2026/08/14/FI/fivih/PVOL/fivih@20260814T0000@0.5@DBZH.h5";
        assert!(folder.confirms(key, "fivih"));
        assert!(folder.confirms(key, "FIVIH"), "ASCII case is ignored");
        for other in ["fianj", "fivi", "fivihx", "FI", "PVOL"] {
            assert!(!folder.confirms(key, other), "{other}");
        }
        // Another layout names no radar at that place.
        assert!(!folder.confirms("fivih/a.h5", "fivih"));
        assert!(!folder.confirms("fivih.h5", "fivih"));

        let name = NodKeyPattern::parse("*_{nod}_PVOL.h5").unwrap();
        let key = "/data/volumes/202608140000_fivih_PVOL.h5";
        assert!(name.confirms(key, "fivih"));
        assert!(!name.confirms(key, "vih"));
        assert!(!name.confirms(key, "202608140000"));
        // Both a folder and a name.
        let both = NodKeyPattern::parse("FI/*/{nod}@*").unwrap();
        assert!(both.confirms("2026/FI/x/fivih@1.h5", "fivih"));
        assert!(!both.confirms("2026/SE/x/fivih@1.h5", "fivih"));
    }

    #[test]
    fn wildcards_match_any_run_inside_a_segment() {
        for (pattern, text, matches) in [
            ("*", "", true),
            ("*", "abc", true),
            ("a*", "abc", true),
            ("*c", "abc", true),
            ("a*c", "ac", true),
            ("a*a", "a", false),
            ("a*b*c", "aXbXbXc", true),
            ("a*b*c", "aXc", false),
            ("**", "x", true),
            ("abc", "abcd", false),
            ("*ab", "abab", true),
            ("*ab*ab", "ab", false),
        ] {
            assert_eq!(matches_wildcard(pattern, text), matches, "{pattern} {text}");
        }
    }

    #[test]
    fn a_key_pattern_names_the_radar_exactly_once() {
        for bad in [
            "",
            "*",
            "nod/*",
            "{nod}/{nod}",
            "{CC}/{nod}/*",
            "/{nod}/*",
            "{nod}/",
            "a//{nod}",
            "{nod}}",
        ] {
            assert!(
                matches!(
                    NodKeyPattern::parse(bad),
                    Err(EngineError::BadNodKeyPattern { .. })
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn free_places_go_to_known_then_well_populated_sites() {
        let asking = HashMap::from([("held", 1), ("known", 1), ("many", 9), ("a", 1), ("b", 1)]);
        let holding = HashSet::from(["held".to_string(), "gone".to_string()]);
        let over = |max| {
            let over = sites_over_cap(&asking, &holding, |nod| nod == "known", max);
            let mut over: Vec<String> = over.into_iter().collect();
            over.sort();
            over
        };
        assert!(over(6).is_empty());
        assert_eq!(over(5), ["b"]);
        assert_eq!(over(4), ["a", "b"]);
        assert_eq!(over(3), ["a", "b", "many"]);
        assert_eq!(over(2), ["a", "b", "known", "many"]);
        // More held than the cap: none is dropped, none added.
        assert_eq!(over(1), ["a", "b", "known", "many"]);
    }

    #[test]
    fn a_slot_lasts_as_long_as_a_view_of_its_site() {
        let slots = SiteSlots::default();
        let first = slots.hold("fivih");
        let second = slots.hold("fivih");
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert_eq!(slots.held(), HashSet::from(["fivih".to_string()]));
        drop(second);
        assert!(slots.held().is_empty());
    }

    /// A scan every five minutes for `count` scans from `scan`, each with
    /// `newest(scan)` as the source's newest volume.
    fn scans(
        slots: &SiteSlots,
        range: std::ops::Range<u32>,
        present: &[&str],
        complete: bool,
        newest: impl Fn(u32) -> Option<u32>,
    ) {
        static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        let five = Duration::from_secs(300);
        for scan in range {
            let time = newest(scan).map(|at| DateTime::UNIX_EPOCH + five * at);
            let now = *START + five * scan;
            slots.note_scan(|nod| present.contains(&nod), complete, time, now);
        }
    }

    const DAY: u32 = 288;

    #[test]
    fn a_site_is_absent_for_the_time_others_deliver() {
        let slots = SiteSlots::default();
        let (_a, b) = (slots.hold("a"), slots.hold("b"));
        let absent = |hours: u64| slots.absent_for(Duration::from_secs(hours * 3600));
        scans(&slots, 0..10, &["a", "b"], true, Some);
        assert!(absent(0).is_empty());
        scans(&slots, 10..11, &["a"], true, Some);
        scans(&slots, 11..10 + DAY, &["a"], true, Some);
        assert!(absent(24).is_empty());
        scans(&slots, 10 + DAY..11 + DAY, &["a"], true, Some);
        assert_eq!(absent(24), HashSet::from(["b".to_string()]));
        // One scan that finds it starts over.
        scans(&slots, 11 + DAY..12 + DAY, &["a", "b"], true, Some);
        scans(&slots, 12 + DAY..13 + DAY, &["a"], true, Some);
        assert!(absent(1).is_empty());
        // Dropped, it is not counted, whatever it was absent for.
        scans(&slots, 13 + DAY..13 + 2 * DAY, &["a"], true, Some);
        assert_eq!(absent(23).len(), 1);
        drop(b);
        scans(&slots, 13 + 2 * DAY..14 + 2 * DAY, &["a"], true, Some);
        assert!(absent(0).is_empty());
    }

    /// #1511: a source with nothing new, an empty one, and scans that list or
    /// read it in part say nothing of a site's absence.
    #[test]
    fn an_outage_of_the_source_is_no_absence_of_its_sites() {
        let hour = Duration::from_secs(3600);
        for (case, present, complete, newest) in [
            ("stale", &["a"][..], true, Some(10)),
            ("empty", &[], true, None),
        ] {
            let slots = SiteSlots::default();
            let _held = (slots.hold("a"), slots.hold("b"));
            scans(&slots, 0..11, &["a", "b"], true, Some);
            scans(&slots, 11..10 * DAY, present, complete, |_| newest);
            assert!(
                slots.absent_for(Duration::from_nanos(1)).is_empty(),
                "{case}"
            );
            // The radars come back one after another: the first volume counts
            // an hour at most, not the ten days.
            scans(&slots, 10 * DAY..10 * DAY + 3, &["a"], true, Some);
            assert!(slots.absent_for(hour * 2).is_empty(), "{case}");
            scans(&slots, 10 * DAY + 3..10 * DAY + 4, &["a", "b"], true, Some);
            assert!(slots.absent_for(Duration::ZERO).is_empty(), "{case}");
        }
        // Listed in part, with new volumes elsewhere.
        let slots = SiteSlots::default();
        let _held = (slots.hold("a"), slots.hold("b"));
        scans(&slots, 0..11, &["a", "b"], true, Some);
        scans(&slots, 11..10 * DAY, &["a"], false, Some);
        assert!(slots.absent_for(Duration::ZERO).is_empty());
    }

    #[test]
    fn a_site_is_forgotten_after_a_day_at_the_soonest() {
        let parse = |value| parse_forget_after(value).ok();
        assert_eq!(parse("P1D"), Some(MIN_FORGET_AFTER));
        assert_eq!(parse("P2W"), Some(MIN_FORGET_AFTER * 14));
        for bad in ["PT23H", "", "7d", "-P7D", "P1M"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_warning_is_logged_once_an_hour() {
        let slots = SiteSlots::default();
        let start = Instant::now();
        assert!(slots.may_warn(start));
        assert!(!slots.may_warn(start + Duration::from_secs(3599)));
        assert!(slots.may_warn(start + Duration::from_secs(3600)));
        assert!(!slots.may_warn(start + Duration::from_secs(3601)));
    }
}
