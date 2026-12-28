//! Whether the newest run of a local directory is still arriving (#1564),
//! which keeps it on top of `max_runs`: a run with its first leads adds to
//! the runs that cover the horizon instead of replacing the oldest.
//!
//! The rule engine-grib applies to a run still publishing (#1562): a run
//! arrives until no listing has found a new or rewritten file of it for
//! [`ARRIVAL_GRACE`]. Once judged finished it stays finished: a later
//! rewrite does not open again a run already dropped. Only another newest
//! run arrives again.
//!
//! A file arrives when a listing first finds it, by the engine's clock, so
//! a copy that keeps the source's modification times counts too. Only the
//! files of the first listing, which nobody saw arrive, are judged by their
//! modification time: a restart keeps an extra run only while the newest
//! one really arrives.
//!
//! A remote source needs none of this: its prober publishes a run whole, or
//! after `run_grace`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::catalog::{Identity, RunKey};
use crate::discover::Listed;

/// How long after its last new or rewritten file the newest run counts as
/// still arriving: the 30 minutes the template prober gives a run's missing
/// files, and engine-grib a publishing run.
pub(crate) const ARRIVAL_GRACE: chrono::Duration = ds_storage::discovery::DEFAULT_RUN_GRACE;

/// What the listings have seen arrive.
#[derive(Default)]
pub(crate) struct Arrivals {
    /// Every listed file's version and when it arrived; `None` before the
    /// first listing.
    files: Option<HashMap<PathBuf, (Identity, DateTime<Utc>)>>,
    /// The newest run served, as of the last [`Self::observe`].
    run: RunKey,
    /// Judged finished; only another newest run arrives again.
    finished: bool,
    arriving: bool,
}

impl Arrivals {
    /// Record a listing of the directory at `now`.
    pub(crate) fn list(&mut self, listed: &[Listed], now: DateTime<Utc>) {
        let first = self.files.is_none();
        let mut before = self.files.take().unwrap_or_default();
        let files = listed
            .iter()
            .map(|file| {
                let arrived = match before.remove(&file.path) {
                    Some((identity, arrived)) if identity == file.identity => arrived,
                    // A modification time ahead of the clock is no later
                    // than now.
                    None if first => file.identity.last_modified.unwrap_or(now).min(now),
                    _ => now,
                };
                (file.path.clone(), (file.identity.clone(), arrived))
            })
            .collect();
        self.files = Some(files);
    }

    /// Judge at `now` the newest run with an open file, `newest`, by its
    /// ingested files `paths`.
    pub(crate) fn observe<'a>(
        &mut self,
        newest: RunKey,
        paths: impl Iterator<Item = &'a Path>,
        now: DateTime<Utc>,
    ) {
        if newest != self.run {
            self.run = newest;
            self.finished = false;
        }
        let last = self.files.as_ref().and_then(|files| {
            paths
                .filter_map(|path| files.get(path))
                .map(|&(_, arrived)| arrived)
                .max()
        });
        self.arriving = !self.finished
            && newest.is_some()
            && last.is_some_and(|last| now - last < ARRIVAL_GRACE);
        self.finished = !self.arriving;
    }

    /// Whether the newest run was still arriving at the last
    /// [`Self::observe`]; `false` for a source that is not observed.
    pub(crate) fn arriving(&self) -> bool {
        self.arriving
    }

    /// Move every arrival `by` into the past, as if that much time had
    /// passed since.
    #[cfg(test)]
    pub(crate) fn age(&mut self, by: chrono::Duration) {
        for (_, arrived) in self.files.iter_mut().flat_map(HashMap::values_mut) {
            *arrived -= by;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        "2026-10-15T12:00:00Z".parse::<DateTime<Utc>>().unwrap()
            + chrono::Duration::minutes(minutes)
    }

    /// A file of `size` bytes modified at minute `modified`.
    fn file(path: &str, size: u64, modified: i64) -> Listed {
        Listed {
            path: path.into(),
            identity: Identity {
                last_modified: Some(at(modified)),
                ..Identity::sized(size)
            },
            ingest: None,
        }
    }

    /// List `files`, all of the run at minute `run`, at minute `now`.
    fn arriving(arrivals: &mut Arrivals, run: i64, files: &[Listed], now: i64) -> bool {
        arrivals.list(files, at(now));
        let paths = files.iter().map(|file| file.path.as_path());
        arrivals.observe(Some(at(run)), paths, at(now));
        arrivals.arriving()
    }

    /// The first listing goes by modification time, a time ahead of the
    /// clock counting as now.
    #[test]
    fn a_restart_judges_a_run_by_its_files_times() {
        let settled = [file("a", 1, -30)];
        assert!(!arriving(&mut Arrivals::default(), 0, &settled, 0));
        let fresh = [file("a", 1, -300), file("b", 1, -29)];
        assert!(arriving(&mut Arrivals::default(), 0, &fresh, 0));

        let mut arrivals = Arrivals::default();
        let ahead = [file("a", 1, 600)];
        assert!(arriving(&mut arrivals, 0, &ahead, 0));
        assert!(!arriving(&mut arrivals, 0, &ahead, 30));
    }

    /// Files found later arrive when they are found, however old their
    /// modification times (`rsync -t`), and each starts the grace again.
    #[test]
    fn a_file_found_later_arrives_when_it_is_found() {
        let mut arrivals = Arrivals::default();
        arrivals.list(&[], at(0));
        let one = [file("a", 1, -300)];
        assert!(arriving(&mut arrivals, 0, &one, 1));
        let two = [file("a", 1, -300), file("b", 1, -299)];
        assert!(arriving(&mut arrivals, 0, &two, 20));
        assert!(arriving(&mut arrivals, 0, &two, 49));
        assert!(!arriving(&mut arrivals, 0, &two, 50));
    }

    /// A finished run stays finished when a file of it is written again; a
    /// newer one arrives.
    #[test]
    fn a_finished_run_is_not_reopened() {
        let mut arrivals = Arrivals::default();
        assert!(!arriving(&mut arrivals, 0, &[file("a", 1, -30)], 0));
        assert!(!arriving(&mut arrivals, 0, &[file("a", 2, 5)], 5));
        assert!(arriving(&mut arrivals, 60, &[file("c", 1, 6)], 6));
    }

    /// Files without a run form one timeline: `max_runs` says nothing.
    #[test]
    fn files_without_a_run_never_arrive() {
        let mut arrivals = Arrivals::default();
        let files = [file("a", 1, 0)];
        arrivals.list(&files, at(0));
        arrivals.observe(None, files.iter().map(|file| file.path.as_path()), at(0));
        assert!(!arrivals.arriving());
    }
}
