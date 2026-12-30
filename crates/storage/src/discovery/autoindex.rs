//! Discovery from the directory listings of a web server.
//!
//! Apache (`mod_autoindex`), nginx (`autoindex`) and lighttpd answer a GET
//! of a directory with an HTML page, "Index of /…", of its files: a link, a
//! modification time and a size each. Where a [`TemplateProber`] would HEAD
//! each file it renders, one such page answers for all of them in a
//! directory ([`Listings::poll`]). The template still names the files and
//! so the directories; settling and publication are the prober's.
//!
//! # What is taken from a page
//!
//! Only whether a name the template rendered is on it, and that line's time
//! and size. No link is followed, and other names are not looked at, so
//! nothing on a page leads outside the template's directories. A page is
//! read up to [`MAX_LISTING_BYTES`].
//!
//! # When it is believed
//!
//! A page states times in a zone it does not name (Apache's are the
//! server's local time), and a server may show something else than the files
//! it serves. So each poll HEADs one file the pages list. The difference of
//! the two times, whole quarters of an hour, is applied to the rest; a file
//! that is not there, or another size or time, and the poll HEADs every
//! file instead.
//!
//! A directory without a listing (another page, a 403) has its files HEADed.
//! Until a page has been confirmed, so has one that is missing or lacks a
//! file: a server may answer 404 for a directory it does not list. When a
//! file is found so, the server is taken to have no listings, and is not
//! asked again by this [`Listings`].
//!
//! # Rounded sizes
//!
//! nginx states sizes to the byte, Apache rounds them (`1.4M`). A rounded
//! size is taken as the most the file can hold, and
//! [`Listings::sizes_are_bounds`] says so from then on. A file already known
//! keeps the version it is known by, exact or not, while the page agrees
//! with it.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use ds_core::error::DataServerError;
use object_store::path::Path as ObjectPath;
use regex::Regex;

use super::template::{Answers, ProbeReport, TemplateProber};
use super::PROBE_CONCURRENCY;
use crate::{DataStore, DirectoryPage, FetchBudget, ObjectVersion};

/// A page larger than this is refused, as soon as its body passes it. One
/// file takes Apache about 240 bytes: room for 30 000.
pub const MAX_LISTING_BYTES: u64 = 8 * 1024 * 1024;

/// The pages asked for and held at once, within the store's request limit.
const BATCH: usize = 16;

/// How far two statements of one modification time may lie apart: a page
/// may leave out the seconds.
const SAME_TIME: Duration = Duration::seconds(60);

/// A file as a page lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// The least and the most bytes it can hold; equal for an exact size.
    size: (u64, u64),
    /// In the page's zone.
    modified: NaiveDateTime,
}

/// The files of a page by name, or `None` for a page that is no listing.
fn parse(page: &[u8]) -> Option<HashMap<String, Entry>> {
    static HEADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<(title|h1|h2)[^>]*>\s*index of ").expect("a regex"));
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<a\s[^>]*?href\s*=\s*"([^"]*)"[^>]*>.*?</a>"#).expect("a regex")
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").expect("a regex"));
    static FACTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^\s*(\d{4}-\d\d-\d\d|\d\d-[A-Za-z]{3}-\d{4}|\d{4}-[A-Za-z]{3}-\d\d)\s+(\d\d:\d\d)(:\d\d)?\s+(\d+)(\.\d+)?\s*([KMGT]?)(?:i?B)?(?:\s|$)",
        )
        .expect("a regex")
    });
    let page = String::from_utf8_lossy(page);
    if !HEADING.is_match(&page) {
        return None;
    }
    let mut links = LINK.captures_iter(&page).peekable();
    let mut entries = HashMap::new();
    while let Some(link) = links.next() {
        let after = link.get(0).map_or(0, |whole| whole.end());
        let next = links.peek().and_then(|next| next.get(0));
        let rest = &page[after..next.map_or(page.len(), |next| next.start())];
        // One line, or one table row.
        let rest = rest.split_once('\n').map_or(rest, |(line, _)| line);
        let rest = TAG.replace_all(rest, " ");
        let Some(name) = file_name(&link[1]) else {
            continue;
        };
        let entry = FACTS.captures(&rest).and_then(|facts| {
            let time = format!(
                "{} {}{}",
                &facts[1],
                &facts[2],
                facts.get(3).map_or(":00", |seconds| seconds.as_str())
            );
            let formats = [
                "%Y-%m-%d %H:%M:%S",
                "%d-%b-%Y %H:%M:%S",
                "%Y-%b-%d %H:%M:%S",
            ];
            let mut times = formats.iter();
            let modified =
                times.find_map(|format| NaiveDateTime::parse_from_str(&time, format).ok())?;
            let decimals = facts.get(5).map_or("", |decimals| decimals.as_str());
            let size = size(&facts[4], decimals, &facts[6])?;
            Some(Entry { size, modified })
        });
        if let Some(entry) = entry {
            entries.insert(name, entry);
        }
    }
    Some(entries)
}

/// The name a link of a listing gives a file of the directory itself.
fn file_name(href: &str) -> Option<String> {
    let href = href.replace("&amp;", "&");
    let href = href.strip_prefix("./").unwrap_or(&href);
    if href.contains(['/', '?', '#']) {
        return None;
    }
    let name = percent_encoding::percent_decode_str(href)
        .decode_utf8()
        .ok()?
        .into_owned();
    (!name.contains('/') && !ds_core::temp_files::is_temporary(&name)).then_some(name)
}

/// The least and the most bytes of a size written `whole` and `decimals`
/// (`.4`) in `unit`: one of its last digit either way, in units of 1000 or
/// 1024, since pages say neither how they round nor which.
fn size(whole: &str, decimals: &str, unit: &str) -> Option<(u64, u64)> {
    let power = match unit {
        "" if decimals.is_empty() => {
            let bytes = whole.parse().ok()?;
            return Some((bytes, bytes));
        }
        "K" => 1,
        "M" => 2,
        "G" => 3,
        "T" => 4,
        _ => return None,
    };
    let value: f64 = format!("{whole}{decimals}").parse().ok()?;
    let digit = 10f64.powi(-(decimals.len().saturating_sub(1) as i32));
    let least = (value - digit).max(0.0) * 1000f64.powi(power);
    let most = (value + digit) * 1024f64.powi(power);
    (most < u64::MAX as f64).then_some((least as u64, most.ceil() as u64))
}

fn same_time(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).abs() <= SAME_TIME
}

/// What is known of a server's listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Support {
    Unknown,
    /// A page has been confirmed: a directory missing or a file not on its
    /// page is not there.
    Confirmed,
    /// It has none: every file is HEADed.
    None,
}

/// How a page's times relate to a HEAD's.
#[derive(Debug, Clone, Copy)]
enum Clock {
    /// What to add to a page's time.
    Offset(Duration),
    /// The server's HEADs state no time.
    Untold,
}

/// What a lookup asked for.
#[derive(Debug, Default)]
struct Asked {
    heads: usize,
    heads_failed: usize,
    pages: usize,
    pages_failed: usize,
}

/// The directory listings of one source's server, for its
/// [`TemplateProber`]. See the [module docs](self).
#[derive(Debug)]
pub struct Listings {
    label: String,
    support: Support,
    rounded: bool,
}

impl Listings {
    /// Of a server not asked yet; `label` starts the log lines, normally the
    /// collection id.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            support: Support::Unknown,
            rounded: false,
        }
    }

    /// Whether a size [`TemplateProber::files`] gives may be the most the
    /// file can hold instead of its size: this server rounds them.
    pub fn sizes_are_bounds(&self) -> bool {
        self.rounded
    }

    /// Poll `prober` once at `now`, as [`TemplateProber::poll`] does, with
    /// one GET per directory in place of a HEAD per file where the server
    /// has listings. [`ProbeReport::catalogs`] counts the pages.
    pub fn poll(
        &mut self,
        prober: &mut TemplateProber,
        store: &DataStore,
        now: DateTime<Utc>,
    ) -> Result<ProbeReport, DataServerError> {
        let mut asked = Asked::default();
        let mut report = prober.poll_known(now, |keys, known| {
            self.lookup(store, keys, known, &mut asked)
        })?;
        report.heads = asked.heads;
        report.failed = asked.heads_failed;
        report.catalogs = asked.pages;
        report.catalogs_failed = asked.pages_failed;
        Ok(report)
    }

    /// The version of each of `keys`, given the one it is `known` by.
    fn lookup(
        &mut self,
        store: &DataStore,
        keys: &[ObjectPath],
        known: &[Option<ObjectVersion>],
        asked: &mut Asked,
    ) -> Result<Answers, DataServerError> {
        let mut answers: Vec<Option<_>> = keys.iter().map(|_| None).collect();
        // Those a page did not answer for, although its directory was asked.
        let mut unlisted = Vec::new();
        let mut directories = by_directory(keys);
        if self.support == Support::None {
            directories.clear();
        }
        let mut clock = None;
        let mut batches = directories.chunks(BATCH);
        while let Some(batch) = batches.next() {
            let paths: Vec<ObjectPath> = batch.iter().map(|(dir, _)| dir.clone()).collect();
            let pages =
                store.get_directories(&paths, BATCH, MAX_LISTING_BYTES, FetchBudget::Background)?;
            asked.pages += pages.len();
            let mut listed: Vec<(usize, Entry)> = Vec::new();
            let mut failed = 0;
            for ((dir, wanted), page) in batch.iter().zip(pages) {
                let page = match page {
                    Ok(page) => page,
                    Err(e) => {
                        failed += 1;
                        let why = format!("listing `{dir}`: {e}");
                        for &i in wanted {
                            answers[i] = Some(Err(DataServerError::Storage(why.clone())));
                        }
                        continue;
                    }
                };
                let entries = match page {
                    DirectoryPage::Page(page) => parse(&page),
                    DirectoryPage::Missing => Some(HashMap::new()),
                    DirectoryPage::Refused => None,
                };
                for &i in wanted {
                    let name = keys[i].filename().unwrap_or_default();
                    match &entries {
                        Some(entries) => match entries.get(name) {
                            Some(&entry) => listed.push((i, entry)),
                            None if self.support == Support::Confirmed => {
                                answers[i] = Some(Ok(None))
                            }
                            None => unlisted.push(i),
                        },
                        None => unlisted.push(i),
                    }
                }
            }
            asked.pages_failed += failed;
            if let (None, Some(&(i, entry))) = (&clock, listed.first()) {
                asked.heads += 1;
                clock = match confirm(store, &keys[i], entry) {
                    Ok(Ok(clock)) => {
                        self.support = Support::Confirmed;
                        Some(clock)
                    }
                    Ok(Err(why)) => {
                        tracing::warn!(
                            "[{}] the listing of `{}`'s directory is not believed: {why}. \
                             Looking files up one by one",
                            self.label,
                            keys[i]
                        );
                        if self.support == Support::Unknown {
                            self.support = Support::None;
                        }
                        break;
                    }
                    // Nothing is known of the pages' times: asked again by
                    // the next poll.
                    Err(e) => {
                        asked.heads_failed += 1;
                        let why = format!("checking a listing against `{}`: {e}", keys[i]);
                        for answer in answers.iter_mut().filter(|answer| answer.is_none()) {
                            *answer = Some(Err(DataServerError::Storage(why.clone())));
                        }
                        unlisted.clear();
                        break;
                    }
                };
            }
            if let Some(clock) = clock {
                for (i, entry) in listed {
                    self.rounded |= entry.size.0 != entry.size.1;
                    let version = version(entry, clock, known[i].as_ref());
                    answers[i] = Some(Ok(Some(version)));
                }
            }
            if failed == batch.len() {
                // The server is down or refuses more: the rest waits for
                // the next poll, and is not HEADed either.
                for &i in batches.flatten().flat_map(|(_, wanted)| wanted) {
                    answers[i] = Some(Err(DataServerError::Unavailable(format!(
                        "not asked: the {failed} listings before it failed"
                    ))));
                }
                break;
            }
        }
        self.head(store, keys, known, &unlisted, &mut answers, asked)?;
        Ok(answers.into_iter().flatten().collect())
    }

    /// HEAD each of `keys` without an answer. One of the `unlisted` found
    /// says that this server's pages do not list what it has.
    fn head(
        &mut self,
        store: &DataStore,
        keys: &[ObjectPath],
        known: &[Option<ObjectVersion>],
        unlisted: &[usize],
        answers: &mut [Option<Result<Option<ObjectVersion>, DataServerError>>],
        asked: &mut Asked,
    ) -> Result<(), DataServerError> {
        let left = (0..keys.len()).filter(|&i| answers[i].is_none());
        let left: Vec<usize> = left.collect();
        if left.is_empty() {
            return Ok(());
        }
        let paths: Vec<ObjectPath> = left.iter().map(|&i| keys[i].clone()).collect();
        asked.heads += paths.len();
        let found = store.head_many(&paths, PROBE_CONCURRENCY)?;
        for (&i, found) in left.iter().zip(found) {
            asked.heads_failed += usize::from(found.is_err());
            let exists = matches!(found, Ok(Some(_)));
            if exists && self.support == Support::Unknown && unlisted.contains(&i) {
                self.support = Support::None;
                tracing::info!(
                    "[{}] the server does not list `{}` in its directory: looking files up one \
                     by one",
                    self.label,
                    keys[i]
                );
            }
            answers[i] = Some(found.map(|found| {
                let found = ObjectVersion::from(&found?);
                let same = |known: &&ObjectVersion| {
                    let times = known.last_modified.zip(found.last_modified);
                    self.rounded
                        && known.e_tag.is_none()
                        && found.size <= known.size
                        && times.is_some_and(|(a, b)| same_time(a, b))
                };
                let known = known[i].as_ref().filter(same).cloned();
                Some(known.unwrap_or(found))
            }));
        }
        Ok(())
    }
}

/// The directories of `keys` in order of their first key, each with the
/// positions of its keys.
fn by_directory(keys: &[ObjectPath]) -> Vec<(ObjectPath, Vec<usize>)> {
    let mut directories: Vec<(ObjectPath, Vec<usize>)> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for (i, key) in keys.iter().enumerate() {
        let dir = key.as_ref().rsplit_once('/').map_or("", |(dir, _)| dir);
        let next = directories.len();
        let at = *at.entry(dir).or_insert(next);
        if at == next {
            // Parsed: a key's segments are encoded already.
            let dir = ObjectPath::parse(dir).unwrap_or_default();
            directories.push((dir, Vec::new()));
        }
        directories[at].1.push(i);
    }
    directories
}

/// HEAD `key`, which a page lists as `entry`: how the page's times relate to
/// the server's, or why the page is not to be believed.
fn confirm(
    store: &DataStore,
    key: &ObjectPath,
    entry: Entry,
) -> Result<Result<Clock, String>, DataServerError> {
    let mut found = store.head_many(std::slice::from_ref(key), 1)?;
    let Some(found) = found.pop().transpose()?.flatten() else {
        return Ok(Err("it is not on the server".into()));
    };
    let (least, most) = entry.size;
    if !(least..=most).contains(&found.size) {
        return Ok(Err(format!(
            "it is {} bytes, not {least} to {most}",
            found.size
        )));
    }
    let Some(modified) = ObjectVersion::from(&found).last_modified else {
        return Ok(Ok(Clock::Untold));
    };
    let apart = (modified - entry.modified.and_utc()).num_seconds();
    let quarters = (apart as f64 / 900.0).round() as i64;
    let offset = Duration::minutes(15 * quarters);
    let listed = entry.modified.and_utc() + offset;
    if offset.abs() > Duration::hours(14) || !same_time(listed, modified) {
        return Ok(Err(format!(
            "it is of {modified}, not of {} in any time zone",
            entry.modified
        )));
    }
    Ok(Ok(Clock::Offset(offset)))
}

/// The version of a file a page lists as `entry`: the one it is `known` by
/// where the two agree.
fn version(entry: Entry, clock: Clock, known: Option<&ObjectVersion>) -> ObjectVersion {
    let last_modified = match clock {
        Clock::Offset(offset) => Some(entry.modified.and_utc() + offset),
        Clock::Untold => None,
    };
    let (least, most) = entry.size;
    let agrees = |known: &&ObjectVersion| {
        let times = known.last_modified.zip(last_modified);
        (least..=most).contains(&known.size) && times.is_none_or(|(a, b)| same_time(a, b))
    };
    match known.filter(agrees) {
        // Known by its announced size only: the page's time tells it from a
        // later file of about that size.
        Some(known) => ObjectVersion {
            last_modified: known.last_modified.or(last_modified),
            ..known.clone()
        },
        None => ObjectVersion {
            size: most,
            last_modified,
            e_tag: None,
        },
    }
}

#[cfg(test)]
mod tests;
