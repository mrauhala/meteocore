//! The index files a scan read and kept nothing of, so that no poll reads
//! them again while they are listed unchanged: those whose messages the
//! `parameters` filter all dropped (#1604), and those of a step outside
//! `time_window`.
//!
//! `known_indexes` cannot hold them, since it follows the catalog and these
//! files have no step there. One listed with another version is read again,
//! and one outside the window when its step comes into it. An entry goes
//! when a full listing of its prefix lacks the file, or
//! [`crate::EVICTED_MEMORY`] after a scan last listed it, so the memory is
//! never larger than what the store lists.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use ds_storage::object_store::path::Path;

use crate::publication::Version;
use crate::refused::still_listed;
use crate::step::Step;

/// Why nothing of an index file was kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// The `parameters` filter dropped every message.
    Filter,
    /// Its step was outside `time_window`.
    Window,
}

#[derive(Debug)]
struct Entry {
    /// As listed when it was read.
    version: Version,
    run: DateTime<Utc>,
    step: Step,
    why: Why,
    /// When a scan last listed it.
    listed: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub(crate) struct PassedOver {
    files: HashMap<String, Entry>,
    /// Moves with the [`Why::Filter`] entries, which the catalog snapshot
    /// holds.
    generation: u64,
}

impl PassedOver {
    /// Remember the index file at `path`, read at `version`, of `step` of
    /// `run`; `now` is the scan's time.
    pub(crate) fn insert(
        &mut self,
        path: String,
        version: Version,
        (run, step): (DateTime<Utc>, Step),
        why: Why,
        now: DateTime<Utc>,
    ) {
        self.generation += u64::from(why == Why::Filter);
        let entry = Entry {
            version,
            run,
            step,
            why,
            listed: now,
        };
        self.files.insert(path, entry);
    }

    /// Whether the file at `path`, listed at `version` by the scan at
    /// `now`, need not be read. One that must be is forgotten: the scan
    /// that reads it catalogues it or remembers it anew.
    pub(crate) fn skips(
        &mut self,
        path: &str,
        version: Version,
        now: DateTime<Utc>,
        in_window: impl Fn(DateTime<Utc>) -> bool,
    ) -> bool {
        let Some(entry) = self.files.get_mut(path) else {
            return false;
        };
        let entered = entry.why == Why::Window && in_window(entry.step.valid_time(entry.run));
        if entry.version == version && !entered {
            entry.listed = now;
            return true;
        }
        self.generation += u64::from(entry.why == Why::Filter);
        self.files.remove(path);
        false
    }

    /// Forget the files below the `prefixes` the scan at `now` listed in
    /// full that `listed`, every path it listed, lacks, and those no scan
    /// has listed for [`crate::EVICTED_MEMORY`].
    pub(crate) fn forget_unlisted<'a>(
        &mut self,
        prefixes: &[Path],
        listed: impl Iterator<Item = &'a str>,
        now: DateTime<Utc>,
    ) {
        if self.files.is_empty() {
            return;
        }
        let listed: HashSet<&str> = listed.collect();
        let mut emptied = 0;
        self.files.retain(|path, entry| {
            let keep = still_listed(path, entry.listed, prefixes, &listed, now);
            emptied += u64::from(!keep && entry.why == Why::Filter);
            keep
        });
        self.generation += emptied;
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// The run of the file at `path`.
    pub(crate) fn run(&self, path: &str) -> Option<DateTime<Utc>> {
        self.files.get(path).map(|entry| entry.run)
    }

    /// The steps of `run` with a file here: read, though nothing of the file
    /// was kept.
    pub(crate) fn steps_of(&self, run: DateTime<Utc>) -> impl Iterator<Item = Step> + '_ {
        let of_run = move |entry: &&Entry| entry.run == run;
        self.files.values().filter(of_run).map(|entry| entry.step)
    }

    /// The files the `parameters` filter emptied: path, version, run and
    /// step.
    pub(crate) fn filtered(
        &self,
    ) -> impl Iterator<Item = (&str, Version, DateTime<Utc>, Step)> + '_ {
        self.files
            .iter()
            .filter(|(_, entry)| entry.why == Why::Filter)
            .map(|(path, entry)| (path.as_str(), entry.version, entry.run, entry.step))
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }
}
