//! Listing-free discovery: render the keys a source's files would have and
//! HEAD them (#287, #1067).
//!
//! Some HTTP servers cannot be listed: a plain autoindex answers no WebDAV
//! `PROPFIND`, and thredds.met.no's fileServer answers it with 400. A
//! [`TemplateProber`] instead renders candidate keys from a prefix template
//! and a filename template for the times files could hold, and HEADs them,
//! at most [`PROBE_CONCURRENCY`] at a time on one storage-bridge call
//! ([`DataStore::head_many`], Critical Rule 9). Call [`TemplateProber::poll`]
//! where [`DataStore::head`] may be called: from the background poll
//! runtime, never from a request handler.
//!
//! # Slots, leads and the sentinel
//!
//! The candidate times are slots. [`Schedule::Cadence`] has one per cadence
//! step, walked back from now (a radar composite every 5 minutes,
//! engine-odim). [`Schedule::Runs`] has one per model run, at each run hour
//! of each day (MEPS every 3 hours). A slot holds one file per configured
//! lead ([`TemplateSpec::leads`]), or one file when there are no leads.
//!
//! The first lead is the slot's sentinel. While a slot's sentinel has not
//! been seen, the slot costs one HEAD per poll, the sentinel's. Its other
//! leads are HEADed once the sentinel exists, so a MEPS run of 67 files
//! costs 1 HEAD per poll, not 67, until it appears.
//!
//! # Parameters
//!
//! A source with one file per parameter as well as per lead lists its
//! parameters in [`TemplateSpec::parameters`], each with the path token the
//! keys name it with and leads of its own: an accumulation has no file at
//! lead 0. `{parameter}` and the lead stand in the prefix or the filename,
//! or both, and `{lead:3}` is a lead of three digits. A slot then holds one
//! file per parameter and lead. It still has one sentinel, the first
//! parameter's first lead, so a run not out yet costs one HEAD per poll
//! however many parameters are listed.
//!
//! # Settling and publication
//!
//! Each file goes from absent to seen-unsettled to settled ([`Settling`]).
//! A seen-unsettled file is re-HEADed on every poll until it settles.
//!
//! A slot is published all at once: when every lead has settled, or
//! [`TemplateSpec::run_grace`] after its sentinel appeared, with the
//! leads settled by then and a WARN listing the missing ones (a run with 39
//! of 67 leads still works). [`TemplateProber::files`] lists the settled
//! files of published slots only, and every poll's [`ProbeReport`] says
//! which files joined and left that list.
//!
//! The sentinel appeared when a poll first saw it, or, if it was there the
//! first time it was looked for (a restart), when its `Last-Modified` says:
//! a run uploaded hours ago that will never be whole is published by the
//! first polls, not `run_grace` after each restart. That takes an answer for
//! every file: one whose HEAD failed is waited for from the first sight on.
//! [`TemplateProber::waiting`] says what an unpublished slot lacks.
//!
//! # Replaced files
//!
//! A settled file is replaced when a later HEAD reports another
//! [`ObjectVersion`] (size, `Last-Modified`, ETag). Unless the spec is
//! [`TemplateSpec::immutable`], every [`SETTLED_RECHECK`] each published
//! slot's sentinel is re-HEADed, together with its leads still missing (a
//! late upload). A sentinel found changed or gone has every settled file of
//! its slot re-HEADed on the next poll. A changed file is withdrawn and
//! settles again as its new version; a vanished one is withdrawn. A reader
//! that finds a file changed calls [`TemplateProber::recheck`] to have it
//! re-HEADed on the next poll.
//!
//! # Across a restart
//!
//! A prober starts knowing nothing. A caller that kept its files' versions
//! gives them back with [`TemplateProber::restore`]: they are listed at once
//! and checked by the first poll as a due recheck checks them.
//!
//! # The per-poll cap
//!
//! One poll makes at most [`TemplateSpec::max_heads_per_poll`] HEADs, in
//! this order: unsettled files; the files of slots whose sentinel changed;
//! newest slot first, the sentinels and missing leads of unpublished slots;
//! then the due rechecks. What the cap leaves waits for the next poll
//! ([`ProbeReport::deferred`]).
//!
//! # Other answers than HEADs
//!
//! [`TemplateProber::poll_with`] takes each planned key's version from a
//! caller's function instead of a HEAD, with everything above unchanged: a
//! THREDDS catalog answers for a whole directory in one GET
//! ([`super::CatalogProber`], #1170), and a web server's directory listing
//! for the files of a plain directory ([`super::Listings`]).
//!
//! # Files announced
//!
//! A caller told of new files by a push feed, as WIS2 notifications do
//! (#1765), hands them over with [`TemplateProber::announce`]: they settle
//! at once, without a HEAD. The polls then only look for what the feed
//! missed. See the `announced` module.

mod announced;

pub use announced::Announced;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Duration, NaiveTime, Timelike, Utc};
use ds_core::error::DataServerError;
use object_store::path::Path as ObjectPath;

use super::settle::PendingFile;
use super::{
    prefix_step, validate_run_prefix_pattern, PrefixStep, TimeWindow, LEAD_DIGITS,
    LEAD_PLACEHOLDER, RUN_PLACEHOLDER,
};
use crate::{DataStore, ObjectVersion};

/// Most slots one prober tracks: 24 h of a 5-minute cadence. A backstop
/// for a cadence without a `time_window`; `max_slots` and the window clamp
/// it lower.
pub const MAX_TEMPLATE_SLOTS: usize = 288;

/// Most HEADs in flight at once.
pub const PROBE_CONCURRENCY: usize = 16;

/// [`TemplateSpec::max_heads_per_poll`] unless set.
pub const DEFAULT_MAX_HEADS_PER_POLL: usize = 288;

/// How often a published slot's sentinel is re-HEADed to catch a replaced
/// file, unless the spec is [`TemplateSpec::immutable`].
pub const SETTLED_RECHECK: Duration = Duration::minutes(30);

/// [`TemplateSpec::run_grace`] unless set.
pub const DEFAULT_RUN_GRACE: Duration = Duration::minutes(30);

/// [`Settling::Stable`]'s `min_age` in [`TemplateSpec::new`].
pub const DEFAULT_MIN_AGE: Duration = Duration::minutes(10);

/// The placeholder a key template names a file's parameter with: each
/// [`TemplateParameter::token`] stands in its place.
pub const PARAMETER_PLACEHOLDER: &str = "{parameter}";

/// The most digits a `{lead:N}` placeholder writes.
const MAX_LEAD_DIGITS: usize = 4;

/// The most files a WARN of a slot published without them names.
const MAX_NAMED_MISSING: usize = 20;

/// Which times a template source's files are probed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    /// One slot per `cadence` step, aligned to the Unix epoch and walked
    /// back from now. The filename template names the slot time with
    /// strftime codes, `%H%M` included.
    Cadence(Duration),
    /// One slot per model run: each day at each of `run_hours` (0-23).
    /// The slot time is the run's reference time. The keys name its date
    /// with strftime date codes and its hour with [`RUN_PLACEHOLDER`];
    /// `%H` is rejected, as in [`validate_run_prefix_pattern`].
    Runs { run_hours: Vec<u32> },
}

/// When a seen file is settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settling {
    /// On the poll that first sees it: files that are renamed into place
    /// complete, such as engine-odim's radar composites.
    OnSight,
    /// Once [`super::STABLE_POLLS`] polls after the first see the same
    /// version ([`PendingFile`]), or at once when its `Last-Modified` is
    /// `min_age` old. A file without `Last-Modified` settles on polls only.
    Stable { min_age: Duration },
}

/// Where a template source's files are, and when they are published.
/// [`TemplateSpec::new`] sets the defaults; set the rest with
/// struct-update syntax.
#[derive(Debug, Clone)]
pub struct TemplateSpec {
    /// The parameters each slot holds files of, each with its own leads.
    /// Empty when the keys have no [`PARAMETER_PLACEHOLDER`]; `leads` is
    /// empty when they do.
    pub parameters: Vec<TemplateParameter>,
    /// Literal key prefix every key starts with, such as an HTTP source's
    /// URL path. Never expanded.
    pub base: String,
    /// strftime prefix under `base`, expanded with the slot time: date and
    /// hour codes, and for [`Schedule::Runs`] [`RUN_PLACEHOLDER`],
    /// [`PARAMETER_PLACEHOLDER`] and the lead. May be empty.
    pub prefix_pattern: String,
    /// strftime filename, expanded with the slot time, with
    /// [`RUN_PLACEHOLDER`] and [`PARAMETER_PLACEHOLDER`] for
    /// [`Schedule::Runs`], and the lead when there are any:
    /// [`LEAD_PLACEHOLDER`], or `{lead:3}` for one of three digits.
    pub filename_template: String,
    pub schedule: Schedule,
    /// The leads each slot holds, the first being the sentinel; each fits
    /// the digits its placeholder writes. Empty when the keys name no lead,
    /// or `parameters` have their own.
    pub leads: Vec<u32>,
    /// How far back from now slots are probed; its sign is ignored.
    /// Required for [`Schedule::Runs`]. A cadence without one probes
    /// [`MAX_TEMPLATE_SLOTS`] steps.
    pub time_window: Option<TimeWindow>,
    /// At most this many of the newest slots (engine-odim's `max_files`).
    pub max_slots: Option<usize>,
    /// Look for the files of only this many of the newest slots whose
    /// sentinel has been seen, for a caller that keeps no more, and of one
    /// more while the newest of them is unpublished; at least 1. `None` looks for those
    /// of every slot in the window.
    pub max_seen_slots: Option<usize>,
    /// HEAD requests one poll may make, at least 1.
    pub max_heads_per_poll: usize,
    pub settling: Settling,
    /// Never re-HEAD a settled file: published files cannot be replaced.
    pub immutable: bool,
    /// How long after its sentinel appeared a slot with missing leads is
    /// published without them.
    pub run_grace: Duration,
    /// An object larger than this is treated as absent, logged at WARN.
    pub max_size: Option<u64>,
    /// Prefix of log lines, normally the collection id.
    pub label: String,
}

/// One parameter of a source with one file per parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateParameter {
    /// What [`PARAMETER_PLACEHOLDER`] stands for in this parameter's keys:
    /// literal text, which may span directories (`T_2M`,
    /// `AirTemp_IsbL-0850`, `T/lvt1/100/lv1/85000`).
    pub token: String,
    /// The leads it has files at. Empty when the keys name no lead.
    pub leads: Vec<u32>,
}

impl TemplateSpec {
    /// A spec without a prefix pattern, leads, window or slot limit, at
    /// [`DEFAULT_MAX_HEADS_PER_POLL`], settling [`Settling::Stable`] at
    /// [`DEFAULT_MIN_AGE`], rechecking settled files, with
    /// [`DEFAULT_RUN_GRACE`].
    pub fn new(
        base: impl Into<String>,
        filename_template: impl Into<String>,
        schedule: Schedule,
        label: impl Into<String>,
    ) -> Self {
        Self {
            parameters: Vec::new(),
            base: base.into(),
            prefix_pattern: String::new(),
            filename_template: filename_template.into(),
            schedule,
            leads: Vec::new(),
            time_window: None,
            max_slots: None,
            max_seen_slots: None,
            max_heads_per_poll: DEFAULT_MAX_HEADS_PER_POLL,
            settling: Settling::Stable {
                min_age: DEFAULT_MIN_AGE,
            },
            immutable: false,
            run_grace: DEFAULT_RUN_GRACE,
            max_size: None,
            label: label.into(),
        }
    }
}

/// A settled file of a published slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedFile {
    /// The slot time: the run's reference time, or the cadence step.
    pub time: DateTime<Utc>,
    /// The position in [`TemplateSpec::parameters`] of the parameter it
    /// holds; `None` for a source without them.
    pub parameter: Option<usize>,
    pub lead: Option<u32>,
    /// The full object key.
    pub key: String,
    pub version: ObjectVersion,
}

/// A file a prober listed before a restart, to start the new prober from
/// ([`TemplateProber::restore`], [`super::CatalogProber::restore`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredFile {
    /// The full object key, as [`ProbedFile::key`].
    pub key: String,
    /// The version it was listed with, as [`ProbedFile::version`].
    pub version: ObjectVersion,
    /// The version its THREDDS catalog stated, where that is not `version`:
    /// a [`super::CatalogProber`]'s files read by range
    /// ([`super::CatalogProber::listed_versions`]).
    pub listed: Option<ObjectVersion>,
}

/// What one [`TemplateProber::poll`] (or [`super::CatalogProber::poll`])
/// did.
#[derive(Debug, Default)]
pub struct ProbeReport {
    /// Files checked: HEADed, or looked up in a THREDDS catalog.
    pub checked: usize,
    /// HEAD requests made.
    pub heads: usize,
    /// HEADs that failed other than with a 404, logged at WARN.
    pub failed: usize,
    /// THREDDS catalogs ([`super::CatalogProber`]) or directory listings
    /// ([`super::Listings`]) fetched.
    pub catalogs: usize,
    /// Catalogs that could not be fetched or read, logged at WARN.
    pub catalogs_failed: usize,
    /// Checks the per-poll cap left for the next poll.
    pub deferred: usize,
    /// Slots published, whole or partial.
    pub published: Vec<DateTime<Utc>>,
    /// Files that joined [`TemplateProber::files`].
    pub added: Vec<ProbedFile>,
    /// Files that left it, as the version they were listed with: replaced,
    /// vanished, grown past `max_size`, or aged out of the window. A caller
    /// drops what it holds for each.
    pub withdrawn: Vec<ProbedFile>,
}

impl ProbeReport {
    /// Whether [`TemplateProber::files`] changed.
    pub fn changed(&self) -> bool {
        !self.added.is_empty() || !self.withdrawn.is_empty()
    }

    /// Whether the poll made requests and every one of them failed: the
    /// server is unreachable, not merely missing files.
    pub fn unreachable(&self) -> bool {
        let made = self.heads + self.catalogs;
        made > 0 && self.failed + self.catalogs_failed == made
    }
}

/// A slot whose files have begun to appear and which is not published yet
/// ([`TemplateProber::waiting`]): how many files it has, and what has become
/// of each. The counts after `files` add up to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingSlot {
    pub time: DateTime<Utc>,
    pub files: usize,
    pub settled: usize,
    /// Seen, and not known to be whole yet.
    pub unsettled: usize,
    /// Looked for and not there.
    pub missing: usize,
    /// Could not be looked up.
    pub failed: usize,
    /// Not looked for yet: the per-poll cap left them for a later poll.
    pub deferred: usize,
    /// The first of the missing, as log lines name a file.
    pub first_missing: Option<String>,
    /// When it is published without the files it still lacks, once each has
    /// been looked for.
    pub until: DateTime<Utc>,
}

impl std::fmt::Display for WaitingSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let run = minute(self.time);
        write!(f, "{run} has {} of {} files", self.settled, self.files)?;
        if self.missing > 0 {
            write!(f, ", {} not on the server", self.missing)?;
            if let Some(first) = &self.first_missing {
                write!(f, " (first {first})")?;
            }
        }
        for (count, what) in [
            (self.unsettled, "too new to be known whole"),
            (self.failed, "that could not be looked up"),
            (self.deferred, "not looked for yet"),
        ] {
            if count > 0 {
                write!(f, ", {count} {what}")?;
            }
        }
        if self.failed + self.deferred > 0 {
            return f.write_str("; the next poll looks for those");
        }
        let until = minute(self.until);
        write!(f, "; served once whole, or without the rest from {until}")
    }
}

/// `time` as log lines write a slot's.
fn minute(time: DateTime<Utc>) -> impl std::fmt::Display {
    time.format("%Y-%m-%dT%H:%MZ")
}

/// One answer per key to [`TemplateProber::poll_with`]: the version the key
/// names, `Ok(None)` when nothing is there, `Err` when it could not be told.
pub type Answers = Vec<Result<Option<ObjectVersion>, DataServerError>>;

/// Probes a template source on every poll and keeps what it found: the
/// state of each candidate file of each slot in the window. See the
/// [module docs](self).
#[derive(Debug)]
pub struct TemplateProber {
    spec: TemplateSpec,
    /// The files of a slot, the sentinel first.
    members: Vec<Member>,
    slots: BTreeMap<DateTime<Utc>, Slot>,
    /// Whether every new file is announced to the caller at present
    /// ([`Self::set_listening`]).
    listening: bool,
    /// The files of each slot announced to, by key.
    names: announced::Names,
}

/// Which of a slot's files: its parameter and lead, each `None` for a
/// source without them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Member {
    parameter: Option<usize>,
    lead: Option<u32>,
}

#[derive(Debug, Default)]
struct Slot {
    /// The files HEADed. A member not here has not been HEADed yet.
    files: BTreeMap<Member, FileState>,
    /// When the sentinel was first seen, or a file first announced; the
    /// grace period starts here.
    sentinel_seen: Option<DateTime<Utc>>,
    /// A file of it was announced.
    announced: bool,
    /// When the sentinel was uploaded, by its `Last-Modified`, for a slot
    /// whose files were there before it was first looked for: the first
    /// poll's time says nothing then about how long they have been.
    uploaded: Option<DateTime<Utc>>,
    /// The sentinel was looked for and not there: `sentinel_seen` is when it
    /// appeared, give or take a poll.
    awaited: bool,
    /// Nothing of it was there when the caller was already listening, so
    /// every file of it is announced ([`TemplateProber::set_listening`]).
    heard_whole: bool,
    published: bool,
    /// The files it was published without and which have not settled since:
    /// the source had none, or only one still settling. Not one whose
    /// lookup failed, nor one it had and lost.
    without: BTreeSet<Member>,
    /// When the published slot's sentinel was last re-HEADed.
    checked: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
enum FileState {
    /// Not found.
    Absent,
    /// Not answered yet: its HEAD failed.
    Unanswered,
    Unsettled(PendingFile),
    /// `recheck`: re-HEAD on the next poll, because the slot's sentinel
    /// changed.
    Settled {
        version: ObjectVersion,
        recheck: bool,
    },
}

/// Why a poll HEADs a file, in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Why {
    Unsettled,
    Recheck,
    Discover,
    Due,
}

#[derive(Debug)]
struct Probe {
    time: DateTime<Utc>,
    member: Member,
    key: String,
    why: Why,
}

impl TemplateProber {
    /// A prober with nothing found yet, or a config error naming what in
    /// `spec` cannot be probed.
    pub fn new(spec: TemplateSpec) -> Result<Self, DataServerError> {
        validate(&spec)?;
        let members = if spec.parameters.is_empty() {
            members_of(None, &spec.leads)
        } else {
            let each = spec.parameters.iter().enumerate();
            each.flat_map(|(i, parameter)| members_of(Some(i), &parameter.leads))
                .collect()
        };
        Ok(Self {
            spec,
            members,
            slots: BTreeMap::new(),
            listening: false,
            names: announced::Names::default(),
        })
    }

    pub fn spec(&self) -> &TemplateSpec {
        &self.spec
    }

    /// The key of `lead`'s file in the slot at `time`, of a source without
    /// [`TemplateSpec::parameters`]; [`Self::files`] gives those of one with
    /// them.
    pub fn key(&self, time: DateTime<Utc>, lead: Option<u32>) -> String {
        self.member_key(
            time,
            Member {
                parameter: None,
                lead,
            },
        )
    }

    fn member_key(&self, time: DateTime<Utc>, member: Member) -> String {
        let run = matches!(self.spec.schedule, Schedule::Runs { .. });
        let token = member
            .parameter
            .and_then(|i| self.spec.parameters.get(i))
            .map(|parameter| parameter.token.as_str());
        let render = |pattern: &str| {
            let mut rendered = String::new();
            // `validate` rejected every specifier chrono cannot format. The
            // placeholders are literal text to strftime, and are replaced
            // after it so that it never reads what replaces them.
            let _ = write!(rendered, "{}", time.format(pattern));
            if run {
                rendered = rendered.replace(RUN_PLACEHOLDER, &format!("{:02}", time.hour()));
            }
            if let Some(lead) = member.lead {
                rendered = replace_leads(&rendered, |width| format!("{lead:0width$}"));
            }
            if let Some(token) = token {
                rendered = rendered.replace(PARAMETER_PLACEHOLDER, token);
            }
            rendered
        };
        let prefix = render(&self.spec.prefix_pattern);
        let filename = render(&self.spec.filename_template);
        [
            self.spec.base.trim_matches('/'),
            prefix.trim_matches('/'),
            &filename,
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
    }

    /// The settled files of every published slot, oldest slot first, each
    /// slot's by parameter, then lead.
    pub fn files(&self) -> Vec<ProbedFile> {
        self.slots
            .iter()
            .filter(|(_, slot)| slot.published)
            .flat_map(|(&time, slot)| self.settled(time, slot))
            .collect()
    }

    /// Whether the slot at `time` was published without the file of the
    /// parameter at `parameter` in [`TemplateSpec::parameters`] at `lead`,
    /// which has not come since. `false` where that is not known: the slot is
    /// not published, the file's lookup failed, or it was there and is gone.
    pub fn published_without(&self, time: DateTime<Utc>, parameter: usize, lead: u32) -> bool {
        let member = Member {
            parameter: Some(parameter),
            lead: Some(lead),
        };
        self.slots
            .get(&time)
            .is_some_and(|slot| slot.without.contains(&member))
    }

    /// Start from the files a prober of the same source listed before a
    /// restart: each whose key this prober renders for a slot in the window
    /// at `now` is settled and its slot published, so [`Self::files`] lists
    /// it before any request. Returns those, newest slot first, each slot's
    /// in lead order; the rest are dropped. Call it before the first poll.
    ///
    /// The first poll checks them as it checks a published slot that is due:
    /// each slot's sentinel and the leads not restored, then every file of a
    /// slot whose sentinel changed. A check that fails leaves its file
    /// listed, as ever, and the next poll asks again.
    pub fn restore(&mut self, files: Vec<RestoredFile>, now: DateTime<Utc>) -> Vec<ProbedFile> {
        self.restore_as(files, false, now)
    }

    /// [`Self::restore`], with every file checked by the first poll when
    /// `recheck`: for a caller whose answers cost no request per file.
    pub(super) fn restore_as(
        &mut self,
        files: Vec<RestoredFile>,
        recheck: bool,
        now: DateTime<Utc>,
    ) -> Vec<ProbedFile> {
        let mut held: HashMap<String, ObjectVersion> = files
            .into_iter()
            .map(|file| (file.key, file.version))
            .collect();
        let mut restored = Vec::new();
        for time in self.slot_times(now) {
            for &member in &self.members {
                if held.is_empty() {
                    break;
                }
                let key = self.member_key(time, member);
                if let Some(version) = held.remove(&key) {
                    restored.push(member.file(time, key, version));
                }
            }
        }
        for file in &restored {
            let slot = self.slots.entry(file.time).or_default();
            slot.published = true;
            let version = file.version.clone();
            slot.files
                .insert(Member::of(file), FileState::Settled { version, recheck });
        }
        restored
    }

    /// Whether a slot whose sentinel has been seen is not published yet:
    /// another poll may find its other leads settled.
    pub fn has_pending_slot(&self) -> bool {
        self.slots
            .values()
            .any(|slot| !slot.published && slot.is_begun(self.members[0]))
    }

    /// The slots whose files have begun to appear and which are not
    /// published yet, newest first: for a caller to say what it waits for.
    pub fn waiting(&self) -> Vec<WaitingSlot> {
        let slots = self.slots.iter().rev();
        slots
            .filter(|(_, slot)| !slot.published && slot.is_begun(self.members[0]))
            .map(|(&time, slot)| {
                let mut waiting = WaitingSlot {
                    time,
                    files: self.members.len(),
                    settled: 0,
                    unsettled: 0,
                    missing: 0,
                    failed: 0,
                    deferred: 0,
                    first_missing: None,
                    until: time,
                };
                for &member in &self.members {
                    match slot.files.get(&member) {
                        Some(FileState::Settled { .. }) => waiting.settled += 1,
                        Some(FileState::Unsettled(_)) => waiting.unsettled += 1,
                        Some(FileState::Absent) => {
                            waiting.missing += 1;
                            if waiting.first_missing.is_none() {
                                waiting.first_missing =
                                    Some(member.describe(&self.spec.parameters));
                            }
                        }
                        Some(FileState::Unanswered) => waiting.failed += 1,
                        None => waiting.deferred += 1,
                    }
                }
                let answered = waiting.failed + waiting.deferred == 0;
                if let Some(start) = slot.grace_start(answered) {
                    waiting.until = start + self.spec.run_grace;
                }
                waiting
            })
            .collect()
    }

    /// How many files a slot holds.
    pub fn slot_len(&self) -> usize {
        self.members.len()
    }

    /// HEAD the settled file `key` again on the next poll, ahead of
    /// discovery: a reader found that the key no longer names the version
    /// it was listed with (#1067 decision 7), as a conditional read
    /// answering [`crate::RangeRead::Changed`] does. A version that differs
    /// then is withdrawn and settles again, as on a due recheck; the same
    /// version stays listed. Returns whether `key` is a settled file of a
    /// slot in the window.
    pub fn recheck(&mut self, key: &str) -> bool {
        let found = self.slots.iter().find_map(|(&time, slot)| {
            self.members
                .iter()
                .find(|&&member| {
                    matches!(slot.files.get(&member), Some(FileState::Settled { .. }))
                        && self.member_key(time, member) == key
                })
                .map(|&member| (time, member))
        });
        let Some((time, member)) = found else {
            return false;
        };
        if let Some(FileState::Settled { recheck, .. }) = self
            .slots
            .get_mut(&time)
            .and_then(|slot| slot.files.get_mut(&member))
        {
            *recheck = true;
        }
        true
    }

    /// The key of each tracked slot's first file, one per slot in the window
    /// as of the last poll: a slot's files share its directory.
    pub(super) fn slot_sentinels(&self) -> Vec<String> {
        self.slots
            .keys()
            .map(|&time| self.member_key(time, self.members[0]))
            .collect()
    }

    /// The first file of the newest slot in the window, as of the last poll.
    pub fn newest_sentinel(&self) -> Option<String> {
        let (&time, _) = self.slots.last_key_value()?;
        Some(self.member_key(time, self.members[0]))
    }

    /// Probe once at `now`: forget the slots that left the window, HEAD
    /// what the plan and the per-poll cap allow, settle, and publish.
    ///
    /// A HEAD that fails leaves its file as it was; it is logged at WARN
    /// and counted in [`ProbeReport::failed`]. The `Err` is a
    /// storage-bridge failure, after which nothing but the window moved.
    pub fn poll(
        &mut self,
        store: &DataStore,
        now: DateTime<Utc>,
    ) -> Result<ProbeReport, DataServerError> {
        let mut heads = 0;
        let mut report = self.poll_with(now, |keys| {
            heads = keys.len();
            Ok(store
                .head_many(keys, PROBE_CONCURRENCY)?
                .into_iter()
                .map(|answer| answer.map(|found| found.as_ref().map(ObjectVersion::from)))
                .collect())
        })?;
        report.heads = heads;
        Ok(report)
    }

    /// [`Self::poll`] with each planned key's version told by `answer`, one
    /// answer per key in order ([`Answers`]), in place of a HEAD: a THREDDS
    /// catalog answers for a whole directory in one GET
    /// ([`super::CatalogProber`]). The settling, the publication and the
    /// per-poll cap are [`Self::poll`]'s. [`ProbeReport::checked`] counts
    /// the keys asked and [`ProbeReport::failed`] the `Err` answers, which
    /// leave their files as they were, as a failed HEAD does; one WARN per
    /// distinct error. `answer` is not called when nothing is due.
    pub fn poll_with(
        &mut self,
        now: DateTime<Utc>,
        answer: impl FnOnce(&[ObjectPath]) -> Result<Answers, DataServerError>,
    ) -> Result<ProbeReport, DataServerError> {
        self.poll_known(now, |keys, _| answer(keys))
    }

    /// [`Self::poll_with`], `answer` told with each key the version its file
    /// is known by, if any: for answers less exact than a HEAD's, which must
    /// not make the same file look like another ([`super::Listings`]).
    pub(super) fn poll_known(
        &mut self,
        now: DateTime<Utc>,
        answer: impl FnOnce(&[ObjectPath], &[Option<ObjectVersion>]) -> Result<Answers, DataServerError>,
    ) -> Result<ProbeReport, DataServerError> {
        let mut report = ProbeReport::default();
        let window: BTreeSet<DateTime<Utc>> = self.slot_times(now).into_iter().collect();
        let aged: Vec<DateTime<Utc>> = self
            .slots
            .keys()
            .filter(|time| !window.contains(time))
            .copied()
            .collect();
        for time in aged {
            if let Some(slot) = self.slots.remove(&time) {
                if slot.published {
                    report.withdrawn.extend(self.settled(time, &slot));
                }
            }
        }
        for &time in &window {
            self.slots.entry(time).or_default();
        }

        let mut plan = self.plan(now);
        report.deferred = plan.len().saturating_sub(self.spec.max_heads_per_poll);
        let cut = plan.split_off(plan.len() - report.deferred);
        let mut failed = BTreeSet::new();
        if !plan.is_empty() {
            let paths: Vec<ObjectPath> = plan
                .iter()
                .map(|probe| ObjectPath::from(probe.key.as_str()))
                .collect();
            let known: Vec<Option<ObjectVersion>> = plan
                .iter()
                .map(|probe| {
                    self.slots
                        .get(&probe.time)?
                        .files
                        .get(&probe.member)?
                        .version()
                })
                .collect();
            let answers = answer(&paths, &known)?;
            if answers.len() != paths.len() {
                return Err(DataServerError::Engine(format!(
                    "[{}] {} answers for {} keys",
                    self.spec.label,
                    answers.len(),
                    paths.len()
                )));
            }
            report.checked = paths.len();
            let mut failures = BTreeMap::<String, (usize, String)>::new();
            for (probe, answer) in plan.iter().zip(answers) {
                if let Err(e) = &answer {
                    failed.insert(probe.time);
                    let (count, _) = failures
                        .entry(e.to_string())
                        .or_insert_with(|| (0, probe.key.clone()));
                    *count += 1;
                    report.failed += 1;
                }
                self.apply(now, probe, answer, &mut report);
            }
            // One line per cause: a catalog that failed fails every key in
            // it, while each failed HEAD names its own key.
            let label = &self.spec.label;
            for (e, (count, key)) in failures {
                if count == 1 {
                    tracing::warn!("[{label}] checking `{key}` failed: {e}");
                } else {
                    tracing::warn!("[{label}] checking {count} files failed (`{key}` …): {e}");
                }
            }
        }
        // A due slot counts as rechecked once none of its HEADs were cut; a
        // restored one ([`Self::restore`]), never checked yet, once they
        // were all answered too: until then nothing says its files are
        // still what they were.
        let unchecked: BTreeSet<DateTime<Utc>> = cut
            .iter()
            .filter(|probe| probe.why == Why::Due)
            .map(|probe| probe.time)
            .collect();
        for probe in plan.iter().filter(|probe| probe.why == Why::Due) {
            if !unchecked.contains(&probe.time) {
                if let Some(slot) = self.slots.get_mut(&probe.time) {
                    if slot.checked.is_none() && failed.contains(&probe.time) {
                        continue;
                    }
                    slot.checked = Some(now);
                }
            }
        }
        self.publish(now, &mut report);
        Ok(report)
    }

    /// The slot times in the window at `now`, newest first.
    fn slot_times(&self, now: DateTime<Utc>) -> Vec<DateTime<Utc>> {
        let span = self
            .spec
            .time_window
            .as_ref()
            .map(|window| Duration::seconds(window.seconds.abs()));
        let max = self
            .spec
            .max_slots
            .unwrap_or(usize::MAX)
            .clamp(1, MAX_TEMPLATE_SLOTS);
        match &self.spec.schedule {
            Schedule::Cadence(cadence) => {
                let step = cadence.num_seconds().max(1);
                // +1 so the walk includes now's own aligned step.
                let steps = span.map_or(MAX_TEMPLATE_SLOTS, |span| {
                    usize::try_from(span.num_seconds() / step).unwrap_or(usize::MAX) + 1
                });
                let aligned = now.timestamp() - now.timestamp().rem_euclid(step);
                (0..steps.min(max) as i64)
                    .filter_map(|i| DateTime::from_timestamp(aligned - i * step, 0))
                    .collect()
            }
            Schedule::Runs { run_hours } => {
                // `validate` requires a window for runs.
                let start = now - span.unwrap_or_default();
                let mut runs = Vec::new();
                let mut day = start.date_naive();
                while day <= now.date_naive() {
                    let midnight = day.and_time(NaiveTime::MIN).and_utc();
                    runs.extend(
                        run_hours
                            .iter()
                            .map(|&hour| midnight + Duration::hours(i64::from(hour)))
                            .filter(|run| (start..=now).contains(run)),
                    );
                    let Some(next) = day.succ_opt() else { break };
                    day = next;
                }
                runs.sort_unstable_by(|a, b| b.cmp(a));
                runs.dedup();
                runs.truncate(max);
                runs
            }
        }
    }

    /// What this poll would HEAD, in priority order, before the cap.
    fn plan(&self, now: DateTime<Utc>) -> Vec<Probe> {
        let mut plan = Vec::new();
        let mut push = |time: DateTime<Utc>, member: Member, why: Why| {
            plan.push(Probe {
                time,
                member,
                key: self.member_key(time, member),
                why,
            })
        };
        let sentinel = self.members[0];
        for (&time, slot) in self.slots.iter().rev() {
            for (&member, state) in &slot.files {
                match state {
                    FileState::Unsettled(_) => push(time, member, Why::Unsettled),
                    FileState::Settled { recheck: true, .. } => push(time, member, Why::Recheck),
                    _ => {}
                }
            }
        }
        // The slots left to look for, by `max_seen_slots`.
        let mut wanted = self.spec.max_seen_slots.map(|max| {
            let mut newest_first = self.slots.values().rev();
            let newest = newest_first.find(|slot| slot.published || slot.is_begun(sentinel));
            max.saturating_add(usize::from(newest.is_some_and(|slot| !slot.published)))
        });
        for (&time, slot) in self.slots.iter().rev() {
            if wanted == Some(0) {
                break;
            }
            if slot.published || slot.is_begun(sentinel) {
                wanted = wanted.map(|wanted| wanted - 1);
            }
            if slot.published {
                continue;
            }
            if !slot.is_seen(sentinel) {
                push(time, sentinel, Why::Discover);
                if !slot.announced {
                    continue;
                }
            }
            let awaited = self.awaited(slot, now);
            for &member in &self.members[1..] {
                if !slot.is_seen(member) && !awaited.contains(&member) {
                    push(time, member, Why::Discover);
                }
            }
        }
        if !self.spec.immutable {
            for (&time, slot) in self.slots.iter().rev() {
                let due = slot
                    .checked
                    .is_none_or(|checked| now - checked >= SETTLED_RECHECK);
                if !slot.published || !due {
                    continue;
                }
                for &member in &self.members {
                    match slot.files.get(&member) {
                        Some(FileState::Settled { recheck: false, .. }) if member == sentinel => {
                            push(time, member, Why::Due)
                        }
                        None | Some(FileState::Absent | FileState::Unanswered) => {
                            push(time, member, Why::Due)
                        }
                        _ => {}
                    }
                }
            }
        }
        plan.sort_by_key(|probe| probe.why);
        plan
    }

    /// Fold one HEAD's answer into the file's state.
    fn apply(
        &mut self,
        now: DateTime<Utc>,
        probe: &Probe,
        answer: Result<Option<ObjectVersion>, DataServerError>,
        report: &mut ProbeReport,
    ) {
        let sentinel = probe.member == self.members[0];
        let label = &self.spec.label;
        let Some(slot) = self.slots.get_mut(&probe.time) else {
            return;
        };
        let Ok(found) = answer else {
            // Logged and counted by `poll_with`; the file is as it was.
            let state = slot.files.entry(probe.member);
            state.or_insert(FileState::Unanswered);
            return;
        };
        let version = found.filter(|version| {
            let oversized = self.spec.max_size.is_some_and(|max| version.size > max);
            if oversized {
                tracing::warn!(
                    "[{label}] skipping oversized object `{}` ({} bytes)",
                    probe.key,
                    version.size
                );
            }
            !oversized
        });
        if sentinel {
            match &version {
                None => {
                    slot.awaited = true;
                    slot.heard_whole |= self.listening && !slot.announced;
                }
                Some(version) if !slot.awaited && slot.sentinel_seen.is_none() => {
                    slot.uploaded = version.last_modified;
                }
                Some(_) => {}
            }
        }
        let mut old = slot.files.remove(&probe.member);
        if let (Some(FileState::Settled { version: old, .. }), Some(found)) = (&mut old, &version) {
            announced::complete(old, found);
        }
        // Looked up at last: a published slot's file no lookup had answered
        // for.
        let first_answer = matches!(old, None | Some(FileState::Unanswered));
        let listed = match &old {
            Some(FileState::Settled { version, .. }) if slot.published => Some(version.clone()),
            _ => None,
        };
        let settles_at_once = |version: &ObjectVersion| match self.spec.settling {
            Settling::OnSight => true,
            Settling::Stable { min_age } => version
                .last_modified
                .is_some_and(|modified| now - modified >= min_age),
        };
        let new = match (old, version) {
            (_, None) => FileState::Absent,
            (Some(FileState::Settled { version: old, .. }), Some(version)) if old == version => {
                FileState::Settled {
                    version,
                    recheck: false,
                }
            }
            (Some(FileState::Unsettled(mut pending)), Some(version)) => {
                if pending.observe(version.clone()) || settles_at_once(&version) {
                    FileState::Settled {
                        version,
                        recheck: false,
                    }
                } else {
                    FileState::Unsettled(pending)
                }
            }
            (_, Some(version)) if settles_at_once(&version) => FileState::Settled {
                version,
                recheck: false,
            },
            (_, Some(version)) => FileState::Unsettled(PendingFile::new(version)),
        };
        if sentinel && !matches!(new, FileState::Absent) && slot.sentinel_seen.is_none() {
            slot.sentinel_seen = Some(now);
        }
        let listing = match &new {
            FileState::Settled { version, .. } if slot.published => Some(version.clone()),
            _ => None,
        };
        if listed != listing {
            let file = |version| probe.member.file(probe.time, probe.key.clone(), version);
            if let Some(version) = listed {
                if sentinel && !self.spec.immutable {
                    // The sentinel was replaced or removed: so may the
                    // others be.
                    for state in slot.files.values_mut() {
                        if let FileState::Settled { recheck, .. } = state {
                            *recheck = true;
                        }
                    }
                }
                report.withdrawn.push(file(version));
            }
            if let Some(version) = listing {
                report.added.push(file(version));
            }
        }
        match &new {
            FileState::Settled { .. } => {
                slot.without.remove(&probe.member);
            }
            _ if slot.published && first_answer => {
                slot.without.insert(probe.member);
            }
            _ => {}
        }
        slot.files.insert(probe.member, new);
    }

    /// Publish every unpublished slot that is complete or whose grace has
    /// passed.
    fn publish(&mut self, now: DateTime<Utc>, report: &mut ProbeReport) {
        let mut published = Vec::new();
        for (&time, slot) in self.slots.iter_mut().rev() {
            if slot.published {
                continue;
            }
            let (settled, missing): (Vec<Member>, Vec<Member>) =
                self.members.iter().partition(|member| {
                    matches!(slot.files.get(member), Some(FileState::Settled { .. }))
                });
            if settled.is_empty() {
                continue;
            }
            // Partial only once every missing file has been answered, so a
            // HEAD cap still working through a run does not cut it short.
            let asked = missing.iter().all(|member| slot.files.contains_key(member));
            let answered = asked
                && !missing
                    .iter()
                    .any(|member| matches!(slot.files.get(member), Some(FileState::Unanswered)));
            let start = slot.grace_start(answered);
            let graced = asked && start.is_some_and(|start| now - start >= self.spec.run_grace);
            if !missing.is_empty() && !graced {
                continue;
            }
            if !missing.is_empty() {
                let named: Vec<String> = missing
                    .iter()
                    .take(MAX_NAMED_MISSING)
                    .map(|member| member.describe(&self.spec.parameters))
                    .collect();
                let more = missing.len() - named.len();
                tracing::warn!(
                    "[{}] publishing {} with {} of {} files: {}{} have not settled {} min \
                     after its first file appeared",
                    self.spec.label,
                    time.to_rfc3339(),
                    settled.len(),
                    self.members.len(),
                    named.join(", "),
                    if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    },
                    self.spec.run_grace.num_minutes()
                );
            }
            let answered = missing.iter().filter(|member| {
                let state = slot.files.get(member);
                matches!(state, Some(FileState::Absent | FileState::Unsettled(_)))
            });
            slot.without = answered.copied().collect();
            slot.published = true;
            slot.checked = Some(now);
            published.push(time);
        }
        for time in published {
            report.published.push(time);
            if let Some(slot) = self.slots.get(&time) {
                report.added.extend(self.settled(time, slot));
            }
        }
    }

    /// The settled files of `slot`, by parameter, then lead.
    fn settled(&self, time: DateTime<Utc>, slot: &Slot) -> Vec<ProbedFile> {
        slot.files
            .iter()
            .filter_map(|(&member, state)| match state {
                FileState::Settled { version, .. } => {
                    Some(member.file(time, self.member_key(time, member), version.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

impl Member {
    fn of(file: &ProbedFile) -> Self {
        Self {
            parameter: file.parameter,
            lead: file.lead,
        }
    }

    fn file(self, time: DateTime<Utc>, key: String, version: ObjectVersion) -> ProbedFile {
        ProbedFile {
            time,
            parameter: self.parameter,
            lead: self.lead,
            key,
            version,
        }
    }

    /// How a log line names it.
    fn describe(self, parameters: &[TemplateParameter]) -> String {
        let token = self.parameter.and_then(|i| parameters.get(i));
        let lead = self.lead.map(|lead| format!("lead {lead}"));
        [token.map(|parameter| parameter.token.clone()), lead]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The files of a slot for one parameter, or for a source without them.
fn members_of(parameter: Option<usize>, leads: &[u32]) -> Vec<Member> {
    if leads.is_empty() {
        return vec![Member {
            parameter,
            lead: None,
        }];
    }
    let leads = leads.iter().copied().map(Some);
    leads.map(|lead| Member { parameter, lead }).collect()
}

/// `pattern` with each lead placeholder, `{lead}` or `{lead:N}` with N of 1
/// to 4 digits, replaced by `with` of its digits.
fn replace_leads(pattern: &str, with: impl Fn(usize) -> String) -> String {
    let mut replaced = pattern.replace(LEAD_PLACEHOLDER, &with(LEAD_DIGITS));
    for width in 1..=MAX_LEAD_DIGITS {
        replaced = replaced.replace(&format!("{{lead:{width}}}"), &with(width));
    }
    replaced
}

/// The digits of each lead placeholder in `pattern`.
fn lead_widths(pattern: &str) -> Vec<usize> {
    std::iter::once((LEAD_DIGITS, LEAD_PLACEHOLDER.to_string()))
        .chain((1..=MAX_LEAD_DIGITS).map(|width| (width, format!("{{lead:{width}}}"))))
        .filter(|(_, placeholder)| pattern.contains(placeholder))
        .map(|(width, _)| width)
        .collect()
}

impl FileState {
    /// The version the file is known by.
    fn version(&self) -> Option<ObjectVersion> {
        match self {
            Self::Absent | Self::Unanswered => None,
            Self::Unsettled(pending) => Some(pending.version().clone()),
            Self::Settled { version, .. } => Some(version.clone()),
        }
    }
}

impl Slot {
    /// Whether its files have begun to appear.
    fn is_begun(&self, sentinel: Member) -> bool {
        self.announced || self.is_seen(sentinel)
    }

    /// When its grace period began: at its first file. The upload of one
    /// that was there from the start counts only when every file has been
    /// `answered` for: otherwise a first poll cut short by a busy server
    /// would publish an old slot with the few files it got to.
    fn grace_start(&self, answered: bool) -> Option<DateTime<Utc>> {
        let uploaded = self.uploaded.filter(|_| answered);
        self.sentinel_seen
            .map(|seen| uploaded.map_or(seen, |uploaded| seen.min(uploaded)))
    }

    /// Whether `grace` has passed since its first file was seen.
    fn is_graced(&self, now: DateTime<Utc>, grace: Duration) -> bool {
        self.sentinel_seen.is_some_and(|seen| now - seen >= grace)
    }

    /// Whether `member`'s file has been seen and not lost since.
    fn is_seen(&self, member: Member) -> bool {
        matches!(
            self.files.get(&member),
            Some(FileState::Unsettled(_) | FileState::Settled { .. })
        )
    }
}

/// Check at construction that `spec` renders one key per file of each slot.
fn validate(spec: &TemplateSpec) -> Result<(), DataServerError> {
    let invalid = |why: String| {
        DataServerError::Config(format!("[{}] template discovery: {why}", spec.label))
    };
    let (prefix, filename) = (&spec.prefix_pattern, &spec.filename_template);
    let strip = |pattern: &str| {
        replace_leads(pattern, |_| String::new()).replace(PARAMETER_PLACEHOLDER, "")
    };
    let bare = strip(filename).replace(RUN_PLACEHOLDER, "");
    if bare.contains(['{', '}']) {
        return Err(invalid(format!(
            "filename_template '{filename}': '{{' and '}}' are only allowed as \
             {RUN_PLACEHOLDER}, {PARAMETER_PLACEHOLDER}, {LEAD_PLACEHOLDER} and {{lead:N}} \
             with N of 1 to {MAX_LEAD_DIGITS} digits"
        )));
    }
    // Whether the keys name the slot time at all.
    let dated = match &spec.schedule {
        Schedule::Cadence(cadence) => {
            if *cadence <= Duration::zero() {
                return Err(invalid("the cadence must be positive".into()));
            }
            if prefix.contains(['{', '}']) || filename.contains(RUN_PLACEHOLDER) {
                return Err(invalid(format!(
                    "{RUN_PLACEHOLDER} needs a run schedule, and the prefix_pattern takes \
                     no placeholders"
                )));
            }
            let mut dated = prefix_step(prefix)? != PrefixStep::Fixed;
            for item in StrftimeItems::new(&bare) {
                match item {
                    Item::Error => {
                        return Err(invalid(format!(
                            "filename_template '{filename}' has an unknown strftime specifier"
                        )))
                    }
                    Item::Numeric(..) | Item::Fixed(..) => dated = true,
                    _ => {}
                }
            }
            dated
        }
        Schedule::Runs { run_hours } => {
            if spec.time_window.is_none() {
                return Err(invalid("a run schedule needs a time_window".into()));
            }
            if run_hours.is_empty() || run_hours.iter().any(|&hour| hour > 23) {
                return Err(invalid(format!(
                    "run hours {run_hours:?}: at least one, each 0-23"
                )));
            }
            if !prefix.contains(RUN_PLACEHOLDER) && !filename.contains(RUN_PLACEHOLDER) {
                return Err(invalid(format!(
                    "a run's keys name its hour with {RUN_PLACEHOLDER}"
                )));
            }
            let prefix_dates = validate_run_prefix_pattern(&strip(prefix), run_hours)?;
            let only_dates = || {
                invalid(format!(
                    "filename_template '{filename}' may use only strftime date specifiers; \
                     the run hour is {RUN_PLACEHOLDER}"
                ))
            };
            let filename_step = prefix_step(&bare).map_err(|_| only_dates())?;
            if filename_step == PrefixStep::Hour {
                return Err(only_dates());
            }
            prefix_dates == PrefixStep::Day || filename_step == PrefixStep::Day
        }
    };
    if !dated {
        return Err(invalid(
            "the keys name no time, so every slot would probe the same file".into(),
        ));
    }
    let in_keys = |placeholder| prefix.contains(placeholder) || filename.contains(placeholder);
    if in_keys(PARAMETER_PLACEHOLDER) == spec.parameters.is_empty() {
        return Err(invalid(format!(
            "the prefix_pattern or filename_template names {PARAMETER_PLACEHOLDER} exactly when \
             parameters are configured"
        )));
    }
    if !spec.parameters.is_empty() && !spec.leads.is_empty() {
        return Err(invalid("each parameter has leads of its own".into()));
    }
    let mut tokens = BTreeSet::new();
    for TemplateParameter { token, .. } in &spec.parameters {
        let whole = |part: &str| !part.is_empty() && part != "." && part != "..";
        if !token.split('/').all(whole) || token.contains(['{', '}']) {
            return Err(invalid(format!(
                "'{token}' is not a parameter's path: names separated by '/', without \
                 placeholders"
            )));
        }
        if !tokens.insert(token) {
            return Err(invalid(format!("parameter '{token}' is listed twice")));
        }
    }
    let widths: Vec<usize> = [prefix, filename]
        .into_iter()
        .flat_map(|pattern| lead_widths(pattern))
        .collect();
    let lead_lists: Vec<&Vec<u32>> = if spec.parameters.is_empty() {
        vec![&spec.leads]
    } else {
        spec.parameters.iter().map(|p| &p.leads).collect()
    };
    for leads in lead_lists {
        if widths.is_empty() != leads.is_empty() {
            return Err(invalid(format!(
                "the prefix_pattern or filename_template names {LEAD_PLACEHOLDER} exactly when \
                 leads are configured"
            )));
        }
        for width in &widths {
            let limit = 10u32.pow(*width as u32);
            if let Some(lead) = leads.iter().find(|&&lead| lead >= limit) {
                return Err(invalid(format!("lead {lead} does not fit {width} digits")));
            }
        }
        if leads.iter().collect::<BTreeSet<_>>().len() != leads.len() {
            return Err(invalid("a lead is listed twice".into()));
        }
    }
    if spec.max_heads_per_poll == 0 {
        return Err(invalid("max_heads_per_poll must be at least 1".into()));
    }
    if spec.max_seen_slots == Some(0) {
        return Err(invalid("max_seen_slots must be at least 1".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::FilenameMatcher;
    use crate::test_store::MetaStore;
    use std::sync::Arc;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// MEPS per-lead files on thredds.met.no's fileServer (#1067).
    const BASE: &str = "thredds/fileServer";
    const PREFIX: &str = "meps25epsarchive/%Y/%m/%d/{run}/member_00";
    const FILENAME: &str = "meps_sfc_{lead}_%Y%m%dT{run}Z.nc";
    const RUN_06: &str = "2026-10-17T06:00:00Z";
    const RUN_03: &str = "2026-10-17T03:00:00Z";

    fn meps_spec(leads: u32) -> TemplateSpec {
        TemplateSpec {
            prefix_pattern: PREFIX.into(),
            leads: (0..leads).collect(),
            time_window: Some(TimeWindow::parse("-PT6H").unwrap()),
            ..TemplateSpec::new(
                BASE,
                FILENAME,
                Schedule::Runs {
                    run_hours: (0..24).step_by(3).collect(),
                },
                "meps",
            )
        }
    }

    fn meps_key(run: &str, lead: u32) -> String {
        let run = at(run);
        format!(
            "{BASE}/meps25epsarchive/{}/member_00/meps_sfc_{lead:02}_{}Z.nc",
            run.format("%Y/%m/%d/%H"),
            run.format("%Y%m%dT%H")
        )
    }

    /// A store and a prober over it.
    fn setup(spec: TemplateSpec) -> (Arc<MetaStore>, DataStore, TemplateProber) {
        let meta = Arc::new(MetaStore::default());
        let store = DataStore::new(meta.clone());
        (meta, store, TemplateProber::new(spec).unwrap())
    }

    /// Files given back to a new prober are listed before any request; a
    /// first poll the server refuses leaves them listed, and one it answers
    /// costs the sentinel and the lead not restored. Keys outside the
    /// window, or none of the template's, are dropped.
    #[test]
    fn restored_files_are_listed_and_checked_by_the_first_poll() {
        let (meta, store, mut prober) = setup(meps_spec(3));
        let now = at("2026-10-17T09:30:00Z");
        upload(&meta, RUN_06, 0..3, 100, "2026-10-17T08:00:00Z");
        prober.poll(&store, now).unwrap();
        prober.poll(&store, now).unwrap();
        let files = prober.files();
        assert_eq!(files.len(), 3);
        let kept = |file: &ProbedFile| RestoredFile {
            key: file.key.clone(),
            version: file.version.clone(),
            listed: None,
        };
        let mut given: Vec<RestoredFile> = files[..2].iter().map(kept).collect();
        for key in [
            meps_key("2026-10-16T06:00:00Z", 0),
            "other/file.nc".to_string(),
        ] {
            given.push(RestoredFile {
                key,
                ..given[0].clone()
            });
        }

        let mut again = TemplateProber::new(meps_spec(3)).unwrap();
        assert_eq!(again.restore(given, now), files[..2]);
        assert_eq!(again.files(), files[..2]);
        assert!(!again.has_pending_slot());
        let refused = again
            .poll_with(now, |keys| {
                Ok(keys
                    .iter()
                    .map(|_| Err(DataServerError::Storage("429".into())))
                    .collect())
            })
            .unwrap();
        assert!(refused.withdrawn.is_empty());
        assert_eq!(again.files(), files[..2], "a refused poll drops nothing");
        let report = again.poll(&store, now).unwrap();
        // 06Z's sentinel and lead 02, and 09Z's sentinel.
        assert_eq!(report.heads, 3);
        assert!(report.withdrawn.is_empty());
        assert_eq!(again.files(), files);
    }

    /// Put `leads` of `run` in the store, `size` bytes, modified at `modified`.
    fn upload(
        meta: &MetaStore,
        run: &str,
        leads: impl IntoIterator<Item = u32>,
        size: u64,
        modified: &str,
    ) {
        for lead in leads {
            meta.set(&meps_key(run, lead), size, Some(at(modified)));
        }
    }

    fn keys(files: &[ProbedFile]) -> Vec<String> {
        files.iter().map(|file| file.key.clone()).collect()
    }

    /// The real layout renders the real keys, and a listable mirror of it
    /// is read back by the matcher: lead and run time.
    #[test]
    fn meps_layout_renders_and_matches() {
        let prober = TemplateProber::new(meps_spec(67)).unwrap();
        let run = at(RUN_06);
        assert_eq!(
            prober.key(run, Some(0)),
            "thredds/fileServer/meps25epsarchive/2026/10/17/06/member_00/\
             meps_sfc_00_20261017T06Z.nc"
        );
        assert_eq!(
            prober.key(at("2026-10-17T21:00:00Z"), Some(66)),
            "thredds/fileServer/meps25epsarchive/2026/10/17/21/member_00/\
             meps_sfc_66_20261017T21Z.nc"
        );
        let matcher = FilenameMatcher::from_template(FILENAME).unwrap();
        assert_eq!(
            matcher.match_file("meps_sfc_66_20261017T06Z.nc"),
            Some(Ok((run, Some(66))))
        );
        // The runs in a 6 h window at 08:10, newest first: 00 UTC is before it.
        assert_eq!(
            prober.slot_times(at("2026-10-17T08:10:00Z")),
            [at(RUN_06), at(RUN_03)]
        );
    }

    /// An unknown run costs one HEAD, its sentinel's, until the sentinel
    /// exists; then its other leads are HEADed and the run is published
    /// whole. A published, immutable source then probes only the run that
    /// has not appeared.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_run_probes_its_sentinel_only() {
        let (meta, store, mut prober) = setup(TemplateSpec {
            immutable: true,
            ..meps_spec(67)
        });
        // Run 06 is complete and old enough to settle on sight; run 03 is
        // missing.
        upload(&meta, RUN_06, 0..67, 100, "2026-10-17T07:55:00Z");
        let now = at("2026-10-17T08:10:00Z");

        let report = prober.poll(&store, now).unwrap();
        assert_eq!(
            meta.take_headed(),
            [meps_key(RUN_03, 0), meps_key(RUN_06, 0)],
            "one sentinel per unknown run"
        );
        assert!(prober.files().is_empty(), "a run is published whole");
        assert!(!report.changed());

        let report = prober.poll(&store, now).unwrap();
        assert_eq!(
            report.heads, 67,
            "run 06's 66 other leads and run 03's sentinel"
        );
        assert_eq!(report.published, [at(RUN_06)]);
        assert_eq!(report.added.len(), 67);
        assert_eq!(
            keys(&prober.files()),
            (0..67).map(|l| meps_key(RUN_06, l)).collect::<Vec<_>>()
        );
        meta.take_headed();

        let report = prober.poll(&store, now).unwrap();
        assert_eq!(meta.take_headed(), [meps_key(RUN_03, 0)]);
        assert!(!report.changed());
    }

    /// A fresh file settles once two more polls see the same size and
    /// `Last-Modified`; a change restarts it. One older than `min_age`
    /// settles on sight; one without `Last-Modified` only by polls.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_settle_on_unchanged_polls_or_age() {
        let (meta, store, mut prober) = setup(meps_spec(2));
        let t0 = at("2026-10-17T08:00:00Z");
        let minute = |n| t0 + Duration::minutes(n);
        upload(&meta, RUN_06, [0, 1], 100, "2026-10-17T08:00:00Z");

        prober.poll(&store, minute(0)).unwrap(); // sentinel seen
        prober.poll(&store, minute(1)).unwrap(); // sentinel 1, lead 1 seen
                                                 // Lead 1 is still being written.
        upload(&meta, RUN_06, [1], 150, "2026-10-17T08:01:30Z");
        prober.poll(&store, minute(2)).unwrap(); // sentinel settled, lead 1 restarts
        prober.poll(&store, minute(3)).unwrap();
        assert!(prober.files().is_empty(), "lead 1 has not settled");
        let report = prober.poll(&store, minute(4)).unwrap();
        assert_eq!(report.published, [at(RUN_06)]);
        assert_eq!(prober.files()[1].version.size, 150);

        // `min_age` (10 min) old on first sight: settled at once.
        let (meta, store, mut prober) = setup(meps_spec(1));
        upload(&meta, RUN_06, [0], 100, "2026-10-17T07:50:00Z");
        let report = prober.poll(&store, minute(0)).unwrap();
        assert_eq!(report.published, [at(RUN_06)]);

        // No `Last-Modified`: never old, so settled by polls only.
        let (meta, store, mut prober) = setup(meps_spec(1));
        meta.set(&meps_key(RUN_06, 0), 100, None);
        for n in 0..2 {
            prober.poll(&store, minute(n)).unwrap();
            assert!(prober.files().is_empty());
        }
        prober.poll(&store, minute(2)).unwrap();
        assert_eq!(prober.files().len(), 1);
    }

    /// The per-poll cap counts HEADs. The newest run's leads go first, the
    /// rest wait, and no run is published partially while some of its leads
    /// have not been HEADed, even with no grace period at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_cap_counts_heads_newest_run_first() {
        let (meta, store, mut prober) = setup(TemplateSpec {
            max_heads_per_poll: 20,
            run_grace: Duration::zero(),
            ..meps_spec(67)
        });
        upload(&meta, RUN_06, 0..67, 100, "2026-10-17T07:00:00Z");
        upload(&meta, RUN_03, 0..67, 100, "2026-10-17T04:00:00Z");
        let now = at("2026-10-17T08:10:00Z");

        assert_eq!(prober.poll(&store, now).unwrap().heads, 2);
        meta.take_headed();
        let report = prober.poll(&store, now).unwrap();
        assert_eq!((report.heads, report.deferred), (20, 112));
        let mut expected: Vec<String> = (1..21).map(|l| meps_key(RUN_06, l)).collect();
        expected.sort();
        assert_eq!(meta.take_headed(), expected);
        assert!(
            prober.files().is_empty(),
            "47 leads of run 06 not HEADed yet"
        );

        let mut polls = 2;
        while prober.files().len() < 134 {
            let report = prober.poll(&store, now).unwrap();
            assert!(report.heads <= 20);
            polls += 1;
            assert!(polls < 20, "the cap must still make progress");
        }
        // The 2 sentinels, then 132 leads at 20 per poll.
        assert_eq!(polls, 1 + 7);
    }

    /// A run with 39 of its 67 leads is published `run_grace` after its
    /// sentinel appeared, with those 39, and the 28 missing leads are then
    /// re-HEADed only with the slow recheck, which finds a late one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partial_run_is_published_after_its_grace() {
        let (meta, store, mut prober) = setup(TemplateSpec {
            time_window: Some(TimeWindow::parse("-PT4H").unwrap()),
            ..meps_spec(67)
        });
        let t0 = at("2026-10-17T08:00:00Z");
        let minute = |n| t0 + Duration::minutes(n);
        upload(&meta, RUN_06, 0..39, 100, "2026-10-17T08:00:00Z");

        for n in 0..30 {
            let report = prober.poll(&store, minute(n)).unwrap();
            assert!(report.published.is_empty(), "minute {n}");
        }
        assert!(prober.files().is_empty());
        let report = prober.poll(&store, minute(30)).unwrap();
        assert_eq!(report.published, [at(RUN_06)]);
        assert_eq!(report.added.len(), 39);
        assert_eq!(
            keys(&prober.files()),
            (0..39).map(|l| meps_key(RUN_06, l)).collect::<Vec<_>>()
        );

        // Published: nothing is probed until the recheck is due.
        assert_eq!(prober.poll(&store, minute(31)).unwrap().heads, 0);
        upload(&meta, RUN_06, [50], 100, "2026-10-17T08:59:00Z");
        meta.take_headed();
        let report = prober.poll(&store, minute(60)).unwrap();
        assert_eq!(
            report.heads,
            1 + 28 + 1,
            "the sentinel, the missing leads and the new 09 UTC run's sentinel"
        );
        assert!(meta.take_headed().contains(&meps_key(RUN_06, 0)));
        prober.poll(&store, minute(61)).unwrap();
        let report = prober.poll(&store, minute(62)).unwrap();
        assert_eq!(keys(&report.added), [meps_key(RUN_06, 50)]);
        assert_eq!(prober.files().len(), 40);
    }

    /// A run uploaded before the prober started (a restart) counts its grace
    /// from the upload, not from the first poll: one whose grace is over is
    /// published at once without the files the source never had. A run seen
    /// to appear counts from then, whatever its files' `Last-Modified`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_older_than_its_grace_is_published_by_the_first_polls() {
        let spec = TemplateSpec {
            time_window: Some(TimeWindow::parse("-PT4H").unwrap()),
            ..meps_spec(67)
        };
        let now = at("2026-10-17T08:00:00Z");
        let (meta, store, mut prober) = setup(spec.clone());
        upload(&meta, RUN_06, 0..39, 100, "2026-10-17T07:29:00Z");
        prober.poll(&store, now).unwrap();
        let report = prober.poll(&store, now).unwrap();
        assert_eq!(report.published, [at(RUN_06)]);
        assert_eq!(prober.files().len(), 39);

        // Still within its grace: it waits, for the rest of it only.
        let (meta, store, mut prober) = setup(spec.clone());
        upload(&meta, RUN_06, 0..39, 100, "2026-10-17T07:45:00Z");
        prober.poll(&store, now).unwrap();
        prober.poll(&store, now).unwrap();
        assert!(prober.files().is_empty());
        let waiting = prober.waiting();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].time, at(RUN_06));
        assert_eq!((waiting[0].files, waiting[0].settled), (67, 39));
        assert_eq!((waiting[0].missing, waiting[0].failed), (28, 0));
        assert_eq!(waiting[0].until, at("2026-10-17T08:15:00Z"));
        prober.poll(&store, at("2026-10-17T08:15:00Z")).unwrap();
        assert_eq!(prober.files().len(), 39);

        // Copied to the server just now with the producer's old times.
        let (meta, store, mut prober) = setup(spec);
        prober.poll(&store, now).unwrap();
        upload(&meta, RUN_06, 0..39, 100, "2026-10-17T07:00:00Z");
        prober.poll(&store, now).unwrap();
        prober.poll(&store, now).unwrap();
        assert!(prober.files().is_empty());
        prober.poll(&store, now + DEFAULT_RUN_GRACE).unwrap();
        assert_eq!(prober.files().len(), 39);
    }

    /// Files that could not be looked up are not files the source lacks: an
    /// old run waits for them, until the grace from its first sight is over.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_run_waits_for_files_that_could_not_be_looked_up() {
        let (meta, store, mut prober) = setup(TemplateSpec {
            time_window: Some(TimeWindow::parse("-PT4H").unwrap()),
            ..meps_spec(10)
        });
        upload(&meta, RUN_06, 0..9, 100, "2026-10-17T07:00:00Z");
        meta.failing.lock().unwrap().insert(meps_key(RUN_06, 5));
        let now = at("2026-10-17T08:00:00Z");
        prober.poll(&store, now).unwrap();
        prober.poll(&store, now).unwrap();
        assert!(prober.files().is_empty());
        let waiting = &prober.waiting()[0];
        assert_eq!((waiting.missing, waiting.failed), (1, 1));
        assert_eq!(waiting.until, now + DEFAULT_RUN_GRACE);
        meta.failing.lock().unwrap().clear();
        prober.poll(&store, now).unwrap();
        assert_eq!(prober.files().len(), 9);
        assert!(prober.waiting().is_empty());
    }

    /// A run published without some files: known of the one the server does
    /// not have, until it comes; not of one whose lookup failed, until it is
    /// answered, nor of one that was there and is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_knows_which_files_it_was_published_without() {
        let parameter = |token: &str| TemplateParameter {
            token: token.into(),
            leads: vec![0, 1],
        };
        let (meta, store, mut prober) = setup(TemplateSpec {
            parameters: ["t", "u"].map(parameter).to_vec(),
            time_window: Some(TimeWindow::parse("-PT4H").unwrap()),
            run_grace: Duration::minutes(30),
            ..TemplateSpec::new(
                "",
                "%Y%m%d{run}_{parameter}_{lead:1}.grib2",
                Schedule::Runs { run_hours: vec![6] },
                "test",
            )
        });
        let run = at(RUN_06);
        let key = |token: &str, lead| format!("2026101706_{token}_{lead}.grib2");
        let uploaded = Some(at("2026-10-17T06:10:00Z"));
        meta.set(&key("t", 0), 100, uploaded);
        meta.set(&key("t", 1), 100, uploaded);
        meta.failing.lock().unwrap().insert(key("u", 1));
        let mut now = at("2026-10-17T07:00:00Z");
        let mut poll = |after: Duration| {
            now += after;
            prober.poll(&store, now).unwrap();
            let without = |parameter, lead| prober.published_without(run, parameter, lead);
            let files = prober.files().len();
            (files, [without(0, 1), without(1, 0), without(1, 1)])
        };
        poll(Duration::zero());
        assert_eq!(poll(Duration::zero()), (0, [false; 3]), "not published");
        let grace = Duration::minutes(31);
        assert_eq!(poll(grace), (2, [false, true, false]));

        // The failed lookup is answered, one file comes, one goes.
        meta.failing.lock().unwrap().clear();
        meta.set(&key("u", 0), 100, uploaded);
        meta.remove(&key("t", 1));
        assert_eq!(poll(SETTLED_RECHECK), (3, [false, false, true]));
        // `t` at 1 is looked at again once the sentinel has changed.
        meta.set(&key("t", 0), 120, uploaded);
        poll(SETTLED_RECHECK);
        assert_eq!(poll(Duration::minutes(1)), (2, [false, false, true]));
    }

    /// A settled file replaced in place: the slow recheck sees the
    /// sentinel's new size, withdraws it and re-HEADs the run's other files,
    /// which withdraws a lead whose `Last-Modified` moved. Both come back as
    /// their new versions once settled. An immutable source never looks.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_file_is_withdrawn_and_settles_again() {
        let spec = TemplateSpec {
            time_window: Some(TimeWindow::parse("-PT3H").unwrap()),
            ..meps_spec(3)
        };
        let (meta, store, mut prober) = setup(spec.clone());
        let t0 = at("2026-10-17T08:00:00Z");
        let minute = |n| t0 + Duration::minutes(n);
        upload(&meta, RUN_06, 0..3, 100, "2026-10-17T07:00:00Z");
        prober.poll(&store, minute(0)).unwrap();
        prober.poll(&store, minute(1)).unwrap();
        assert_eq!(prober.files().len(), 3);

        upload(&meta, RUN_06, [0], 120, "2026-10-17T08:30:00Z");
        upload(&meta, RUN_06, [1], 100, "2026-10-17T08:30:00Z");
        assert_eq!(prober.poll(&store, minute(20)).unwrap().heads, 0, "not due");
        let report = prober.poll(&store, minute(31)).unwrap();
        assert_eq!(keys(&report.withdrawn), [meps_key(RUN_06, 0)]);
        assert_eq!(report.withdrawn[0].version.size, 100);
        let report = prober.poll(&store, minute(32)).unwrap();
        assert_eq!(
            report.heads, 3,
            "the replaced sentinel, and both other leads to recheck"
        );
        assert_eq!(keys(&report.withdrawn), [meps_key(RUN_06, 1)]);
        assert_eq!(prober.files().len(), 1, "lead 2 is unchanged");
        for n in 33..36 {
            prober.poll(&store, minute(n)).unwrap();
        }
        let files = prober.files();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].version.size, 120);
        assert_eq!(
            files[1].version.last_modified,
            Some(at("2026-10-17T08:30:00Z"))
        );

        // Immutable: the same replacement is never seen.
        let (meta, store, mut prober) = setup(TemplateSpec {
            immutable: true,
            ..spec
        });
        upload(&meta, RUN_06, 0..3, 100, "2026-10-17T07:00:00Z");
        prober.poll(&store, minute(0)).unwrap();
        prober.poll(&store, minute(1)).unwrap();
        upload(&meta, RUN_06, [0], 120, "2026-10-17T08:30:00Z");
        for n in [31, 45, 59] {
            assert_eq!(prober.poll(&store, minute(n)).unwrap().heads, 0);
        }
        assert_eq!(prober.files()[0].version.size, 100);
    }

    /// A run that leaves the window is withdrawn; a failed HEAD leaves its
    /// file as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn aged_out_runs_are_withdrawn_and_failures_keep_state() {
        let (meta, store, mut prober) = setup(TemplateSpec {
            time_window: Some(TimeWindow::parse("-PT3H").unwrap()),
            ..meps_spec(2)
        });
        upload(&meta, RUN_06, 0..2, 100, "2026-10-17T07:00:00Z");
        meta.failing.lock().unwrap().insert(meps_key(RUN_06, 1));
        let now = at("2026-10-17T08:00:00Z");
        prober.poll(&store, now).unwrap();
        let report = prober.poll(&store, now).unwrap();
        assert_eq!(report.failed, 1);
        assert!(prober.files().is_empty());
        meta.failing.lock().unwrap().clear();
        prober.poll(&store, now).unwrap();
        assert_eq!(prober.files().len(), 2);

        let report = prober.poll(&store, at("2026-10-17T09:01:00Z")).unwrap();
        assert_eq!(report.withdrawn.len(), 2);
        assert!(prober.files().is_empty());
    }

    /// A published run's sentinel that vanished is withdrawn and has the
    /// run's other files re-HEADed, which withdraws the one that went too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_vanished_sentinel_has_its_run_rechecked() {
        let (meta, store, mut prober) = setup(TemplateSpec {
            time_window: Some(TimeWindow::parse("-PT4H").unwrap()),
            ..meps_spec(3)
        });
        let t0 = at("2026-10-17T08:00:00Z");
        upload(&meta, RUN_06, 0..3, 100, "2026-10-17T07:00:00Z");
        prober.poll(&store, t0).unwrap();
        prober.poll(&store, t0).unwrap();
        assert_eq!(prober.files().len(), 3);

        meta.remove(&meps_key(RUN_06, 0));
        meta.remove(&meps_key(RUN_06, 2));
        let report = prober.poll(&store, t0 + SETTLED_RECHECK).unwrap();
        assert_eq!(keys(&report.withdrawn), [meps_key(RUN_06, 0)]);
        let report = prober.poll(&store, t0 + SETTLED_RECHECK).unwrap();
        assert_eq!(report.heads, 2, "leads 1 and 2, rechecked");
        assert_eq!(keys(&report.withdrawn), [meps_key(RUN_06, 2)]);
        assert_eq!(keys(&prober.files()), [meps_key(RUN_06, 1)]);
    }

    /// A lead a reader found replaced is HEADed on the next poll, long
    /// before its run's due recheck, and withdrawn; the same version stays
    /// listed. An unknown key is not tracked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rechecked_file_is_headed_on_the_next_poll() {
        let (meta, store, mut prober) = setup(meps_spec(3));
        let t0 = at("2026-10-17T08:00:00Z");
        upload(&meta, RUN_06, 0..3, 100, "2026-10-17T07:00:00Z");
        prober.poll(&store, t0).unwrap();
        prober.poll(&store, t0).unwrap();
        assert_eq!(prober.files().len(), 3);
        meta.take_headed();

        assert!(prober.recheck(&meps_key(RUN_06, 2)));
        assert!(!prober.recheck("elsewhere/meps_sfc_02_20261017T06Z.nc"));
        let report = prober.poll(&store, t0).unwrap();
        assert!(meta.take_headed().contains(&meps_key(RUN_06, 2)));
        assert!(!report.changed(), "the same version stays listed");

        upload(&meta, RUN_06, [2], 120, "2026-10-17T07:50:00Z");
        assert!(prober.recheck(&meps_key(RUN_06, 2)));
        let report = prober.poll(&store, t0).unwrap();
        assert_eq!(keys(&report.withdrawn), [meps_key(RUN_06, 2)]);
        assert_eq!(keys(&report.added), [meps_key(RUN_06, 2)]);
        assert_eq!(report.added[0].version.size, 120);
    }

    fn parameter(token: &str, leads: impl IntoIterator<Item = u32>) -> TemplateParameter {
        TemplateParameter {
            token: token.into(),
            leads: leads.into_iter().collect(),
        }
    }

    /// A source with a directory per parameter and a run directory in ISO
    /// 8601, as DWD's open data server lays its models out.
    fn parameter_directories(parameters: Vec<TemplateParameter>) -> TemplateSpec {
        TemplateSpec {
            parameters,
            prefix_pattern: "p/{parameter}/r/%Y-%m-%dT{run}:00/s/".into(),
            time_window: Some(TimeWindow::parse("-PT4H").unwrap()),
            ..TemplateSpec::new(
                "weather/nwp/v1/m/icon-eu",
                "PT{lead:3}H00M.grib2",
                Schedule::Runs {
                    run_hours: (0..24).step_by(3).collect(),
                },
                "icon-eu",
            )
        }
    }

    /// The two published layouts with a file per parameter: a parameter
    /// directory, and a parameter in the filename below a directory per
    /// day, run and lead (the MSC Datamart). Keys copied from the servers'
    /// listings.
    #[test]
    fn parameter_layouts_render_the_published_keys() {
        let key = |spec: TemplateSpec, run: &str, parameter, lead| {
            TemplateProber::new(spec).unwrap().member_key(
                at(run),
                Member {
                    parameter: Some(parameter),
                    lead: Some(lead),
                },
            )
        };
        let dwd = parameter_directories(vec![
            parameter("T_2M", [0, 120]),
            parameter("T/lvt1/100/lv1/85000", [0]),
        ]);
        let run = "2026-12-29T18:00:00Z";
        assert_eq!(
            key(dwd.clone(), run, 0, 120),
            "weather/nwp/v1/m/icon-eu/p/T_2M/r/2026-12-29T18:00/s/PT120H00M.grib2"
        );
        assert_eq!(
            key(dwd, run, 1, 0),
            "weather/nwp/v1/m/icon-eu/p/T/lvt1/100/lv1/85000/r/2026-12-29T18:00/s/\
             PT000H00M.grib2"
        );
        let msc = TemplateSpec {
            parameters: vec![parameter("AirTemp_AGL-2m", [3])],
            prefix_pattern: "%Y%m%d/WXO-DD/model_gdps/15km/{run}/{lead:3}/".into(),
            time_window: Some(TimeWindow::parse("-PT24H").unwrap()),
            ..TemplateSpec::new(
                "",
                "%Y%m%dT{run}Z_MSC_GDPS_{parameter}_LatLon0.15_PT{lead:3}H.grib2",
                Schedule::Runs {
                    run_hours: vec![0, 12],
                },
                "gdps",
            )
        };
        assert_eq!(
            key(msc, "2026-12-29T12:00:00Z", 0, 3),
            "20261229/WXO-DD/model_gdps/15km/12/003/\
             20261229T12Z_MSC_GDPS_AirTemp_AGL-2m_LatLon0.15_PT003H.grib2"
        );
    }

    /// A run not out yet costs one HEAD however many parameters it has;
    /// then each parameter's own leads are HEADed, and the run is published
    /// whole without a file no parameter lists: the accumulation has none
    /// at lead 0.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_of_parameters_has_one_sentinel_and_each_its_leads() {
        let (meta, store, mut prober) = setup(parameter_directories(vec![
            parameter("T_2M", 0..3),
            parameter("TOT_PREC", 1..3),
        ]));
        let now = at("2026-10-17T08:00:00Z");
        let key = |token: &str, lead: u32| {
            format!("weather/nwp/v1/m/icon-eu/p/{token}/r/2026-10-17T06:00/s/PT{lead:03}H00M.grib2")
        };
        assert_eq!(prober.poll(&store, now).unwrap().heads, 1);
        assert_eq!(meta.take_headed(), [key("T_2M", 0)]);

        let published = [
            key("T_2M", 0),
            key("T_2M", 1),
            key("T_2M", 2),
            key("TOT_PREC", 1),
            key("TOT_PREC", 2),
        ];
        for key in &published {
            meta.set(key, 100, Some(at("2026-10-17T07:40:00Z")));
        }
        assert_eq!(prober.poll(&store, now).unwrap().heads, 1);
        let report = prober.poll(&store, now).unwrap();
        assert_eq!(report.heads, 4);
        assert_eq!(report.published, [at(RUN_06)]);
        assert_eq!(meta.take_headed()[1..].len(), 4);
        let files = prober.files();
        assert_eq!(keys(&files), published);
        let members: Vec<_> = files.iter().map(|f| (f.parameter, f.lead)).collect();
        assert_eq!(members[2..4], [(Some(0), Some(2)), (Some(1), Some(1))]);

        // A restart lists them before any request.
        let kept = files.iter().map(|file| RestoredFile {
            key: file.key.clone(),
            version: file.version.clone(),
            listed: None,
        });
        let mut again = TemplateProber::new(prober.spec().clone()).unwrap();
        assert_eq!(again.restore(kept.collect(), now), files);
        assert!(prober.recheck(&published[4]));
    }

    /// A caller keeping one run has the files of one looked for, and of the
    /// one before while the newest is still being published.
    #[tokio::test(flavor = "multi_thread")]
    async fn runs_past_the_newest_kept_are_not_looked_for() {
        let spec = TemplateSpec {
            max_seen_slots: Some(1),
            time_window: Some(TimeWindow::parse("-PT10H").unwrap()),
            ..parameter_directories(vec![parameter("T_2M", 0..3)])
        };
        let key = |hour: u32, lead: u32| {
            format!(
                "weather/nwp/v1/m/icon-eu/p/T_2M/r/2026-10-17T{hour:02}:00/s/\
                 PT{lead:03}H00M.grib2"
            )
        };
        let (meta, store, mut prober) = setup(spec);
        let now = at("2026-10-17T09:30:00Z");
        let old = Some(at("2026-10-17T07:00:00Z"));
        // 06 is being uploaded, 03 and 00 are out.
        let recent = Some(at("2026-10-17T09:15:00Z"));
        for (hour, leads, uploaded) in [(6, 0..2, recent), (3, 0..3, old), (0, 0..3, old)] {
            for lead in leads {
                meta.set(&key(hour, lead), 100, uploaded);
            }
        }
        // The sentinels of 09, 06, 03 and 00.
        assert_eq!(prober.poll(&store, now).unwrap().heads, 4);
        meta.take_headed();
        assert_eq!(
            prober.poll(&store, now).unwrap().published,
            [at("2026-10-17T03:00:00Z")]
        );
        let headed = meta.take_headed();
        assert!(headed.contains(&key(6, 2)) && headed.contains(&key(3, 2)));
        assert!(!headed.contains(&key(0, 1)), "{headed:?}");

        // With 06 whole, no older run is asked for.
        meta.set(&key(6, 2), 100, recent);
        let report = prober.poll(&store, now).unwrap();
        assert_eq!(report.published, [at(RUN_06)]);
        meta.take_headed();
        prober.poll(&store, now).unwrap();
        assert_eq!(meta.take_headed(), [key(9, 0)]);
    }

    /// Parameters the keys cannot tell apart, or cannot name, are config
    /// errors.
    #[test]
    fn parameters_that_cannot_be_probed_are_rejected() {
        let one = || parameter_directories(vec![parameter("T_2M", 0..3)]);
        let rejected = |spec: TemplateSpec| TemplateProber::new(spec).is_err();
        assert!(!rejected(one()));
        for tokens in [
            &["T_2M", "T_2M"][..],
            &["../T_2M"],
            &["/T_2M"],
            &[""],
            &["T/"],
            &["{run}"],
        ] {
            let parameters = tokens.iter().map(|token| parameter(token, 0..3)).collect();
            assert!(rejected(parameter_directories(parameters)), "{tokens:?}");
        }
        let without = |leads: &[u32]| vec![parameter("T_2M", leads.iter().copied())];
        assert!(rejected(parameter_directories(vec![])));
        assert!(rejected(parameter_directories(without(&[]))), "no leads");
        assert!(rejected(parameter_directories(without(&[0, 0]))));
        assert!(rejected(parameter_directories(without(&[1000]))));
        assert!(rejected(TemplateSpec {
            leads: vec![0],
            ..one()
        }));
        assert!(rejected(TemplateSpec {
            prefix_pattern: "r/%Y-%m-%dT{run}:00/s/".into(),
            ..one()
        }));
        assert!(rejected(TemplateSpec {
            max_seen_slots: Some(0),
            ..one()
        }));
        assert!(rejected(TemplateSpec {
            filename_template: "PT{lead:5}H00M.grib2".into(),
            ..one()
        }));
    }

    /// Keys that cannot name one file per slot and lead are config errors.
    #[test]
    fn specs_that_cannot_be_probed_are_rejected() {
        let runs = || meps_spec(67);
        let rejected = |spec: TemplateSpec| TemplateProber::new(spec).is_err();
        assert!(!rejected(runs()));
        assert!(rejected(TemplateSpec {
            time_window: None,
            ..runs()
        }));
        assert!(
            rejected(TemplateSpec {
                filename_template: "meps_sfc_{lead}_%Y%m%dT%HZ.nc".into(),
                ..runs()
            }),
            "the run hour is {{run}}"
        );
        assert!(rejected(TemplateSpec {
            filename_template: "meps_sfc_{Lead}_%Y%m%dT{run}Z.nc".into(),
            ..runs()
        }));
        assert!(rejected(TemplateSpec {
            leads: vec![],
            ..runs()
        }));
        assert!(rejected(TemplateSpec {
            leads: vec![0, 100],
            ..runs()
        }));
        assert!(rejected(TemplateSpec {
            leads: vec![0, 1, 0],
            ..runs()
        }));
        assert!(rejected(TemplateSpec {
            schedule: Schedule::Runs {
                run_hours: vec![24]
            },
            ..runs()
        }));
        assert!(rejected(TemplateSpec {
            max_heads_per_poll: 0,
            ..runs()
        }));
        let cadence = |template: &str| {
            TemplateSpec::new("", template, Schedule::Cadence(Duration::minutes(5)), "t")
        };
        assert!(!rejected(cadence("composite_hx_%Y%m%d_%H%M-hd5")));
        assert!(rejected(cadence("composite_hx_latest-hd5")));
        assert!(rejected(cadence("composite_{run}_%Y%m%d-hd5")));
        assert!(rejected(cadence("composite_%Y%m%d_%!-hd5")));
        assert!(rejected(TemplateSpec {
            schedule: Schedule::Cadence(Duration::zero()),
            ..cadence("c_%Y%m%d%H%M.h5")
        }));
    }
}
