//! The index files that gave no entries, so that no poll reads them again
//! while they are listed unchanged: not UTF-8, refused by the parser, or
//! larger than [`crate::MAX_INDEX_BYTES`] though listed within it.
//!
//! Apart from `passed_over`, whose files were read into a run and step:
//! these have neither, and must stay unread for the judgement whether the
//! newest run still publishes (`crate::publication`). Memory only: a
//! restart reads them again, and a build that accepts one catalogues it.
//!
//! A file can be refused because it was caught half-written. Where its
//! listing then changes, it is another version and is read. A store may
//! list the final size and time early, though, so a file listed unchanged
//! is read once more, [`RETRY_AFTER`] its first refusal, and only refused
//! again is it left alone.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use ds_storage::object_store::path::Path;

use crate::publication::Version;

/// When a refused file listed unchanged is read once more: the ten minutes
/// after which the template prober takes a file as fully written.
pub(crate) const RETRY_AFTER: chrono::Duration = ds_storage::discovery::DEFAULT_MIN_AGE;

#[derive(Debug)]
struct Entry {
    /// As listed when it was refused.
    version: Version,
    /// When it was first refused.
    first: DateTime<Utc>,
    /// Refused again since.
    twice: bool,
    /// When a scan last listed it.
    listed: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub(crate) struct Refused {
    files: HashMap<String, Entry>,
}

impl Refused {
    /// Remember that the index file at `path`, listed at `version`, was
    /// refused by the scan at `now`. Returns whether this is the first time
    /// for that version, which is when it is worth a warning.
    pub(crate) fn insert(&mut self, path: &str, version: Version, now: DateTime<Utc>) -> bool {
        if let Some(entry) = self.files.get_mut(path).filter(|e| e.version == version) {
            entry.twice = true;
            entry.listed = now;
            return false;
        }
        let entry = Entry {
            version,
            first: now,
            twice: false,
            listed: now,
        };
        self.files.insert(path.to_owned(), entry);
        true
    }

    /// Whether the file at `path`, listed at `version` by the scan at `now`,
    /// need not be read. One listed at another version is forgotten; one due
    /// its second read is kept until that read was made.
    pub(crate) fn skips(&mut self, path: &str, version: Version, now: DateTime<Utc>) -> bool {
        let Some(entry) = self.files.get_mut(path) else {
            return false;
        };
        if entry.version != version {
            self.files.remove(path);
            return false;
        }
        entry.listed = now;
        entry.twice || now - entry.first < RETRY_AFTER
    }

    /// Forget the file at `path`, which was read.
    pub(crate) fn remove(&mut self, path: &str) {
        self.files.remove(path);
    }

    /// Forget the files the store no longer lists, as
    /// [`crate::passed_over::PassedOver::forget_unlisted`] does.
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
        self.files
            .retain(|path, entry| still_listed(path, entry.listed, prefixes, &listed, now));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }
}

/// Whether to keep what is remembered of the file at `path`, last listed at
/// `last`: the scan at `now` listed it (`listed`), or it is below none of the
/// `prefixes` that scan listed in full and [`crate::EVICTED_MEMORY`] has not
/// passed.
pub(crate) fn still_listed(
    path: &str,
    last: DateTime<Utc>,
    prefixes: &[Path],
    listed: &HashSet<&str>,
    now: DateTime<Utc>,
) -> bool {
    listed.contains(path)
        || (now - last < crate::EVICTED_MEMORY && {
            let path = Path::from(path);
            !prefixes.iter().any(|prefix| path.prefix_matches(prefix))
        })
}
