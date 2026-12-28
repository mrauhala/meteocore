//! The landing page's catalog overview: the collections grouped by their
//! WIS2 topic, one card per group.
//!
//! A group is a topic cut at its second level (`weather/prediction`), or at
//! its third below a level in [`SPLIT`], whose children are different kinds
//! of data. A collection without a topic is in the last group, "Other".

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use ds_core::discovery::Wis2Topic;
use ds_core::html::escape;
use serde_json::Value;

/// Second levels whose third level names the kind of data, so each child is
/// a group of its own: radar and station reports are both surface-based
/// observations, and nobody looks for them together.
const SPLIT: &[&str] = &["weather/surface-based-observations"];

/// Group titles in plain words, where the hierarchy's own description is a
/// definition or reads stiffly.
const TITLES: &[(&str, &str)] = &[
    ("weather/prediction", "Forecasts"),
    ("weather/space-based-observations", "Satellite"),
    ("weather/advisories-warnings", "Warnings"),
];

/// The longest hierarchy description shown as a title; a longer one is a
/// definition, and the level's own name stands in for it.
const MAX_TITLE: usize = 28;
/// Children named on a card; the rest are counted.
const MAX_CHILDREN: usize = 3;

/// What the overview reads of one collection.
pub struct CatalogEntry {
    /// Its WIS2 topics, as its `themes` give them.
    pub topics: Vec<String>,
    /// The interval of its advertised temporal extent.
    pub time: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl CatalogEntry {
    /// An entry from a collection description and its discovery interval.
    pub fn from_metadata(metadata: &Value, time: Option<(DateTime<Utc>, DateTime<Utc>)>) -> Self {
        let topics = metadata["themes"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|theme| theme["concepts"].as_array().into_iter().flatten())
            .filter_map(|concept| concept["id"].as_str())
            .map(str::to_owned)
            .collect();
        Self { topics, time }
    }
}

/// One card: the collections under one topic.
#[derive(Debug, PartialEq)]
pub struct Group {
    /// The topic the group is cut at; `None` for collections without one.
    pub topic: Option<String>,
    pub title: String,
    pub count: usize,
    /// The levels below the topic that tell the collections apart, most
    /// collections first.
    pub children: Vec<Child>,
    /// The newest data at or before now.
    pub newest: Option<DateTime<Utc>>,
    /// The end of data reaching past now (a forecast, a warning in force).
    pub until: Option<DateTime<Utc>>,
}

/// A narrower topic of a group.
#[derive(Debug, PartialEq)]
pub struct Child {
    pub label: String,
    /// The topic the catalog is searched for to list its collections.
    pub topic: String,
    pub count: usize,
}

/// The catalog as the landing page shows it.
#[derive(Debug, PartialEq)]
pub struct Catalog {
    pub total: usize,
    pub newest: Option<DateTime<Utc>>,
    pub groups: Vec<Group>,
}

fn group_topic(topic: &str) -> String {
    let levels: Vec<&str> = topic.split('/').collect();
    let second = levels[..levels.len().min(2)].join("/");
    if SPLIT.contains(&second.as_str()) && levels.len() > 2 {
        levels[..3].join("/")
    } else {
        second
    }
}

/// A level's name as a label: its first letter in upper case.
fn level_label(level: &str) -> String {
    let mut chars = level.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A topic's label: the abbreviation its description ends with
/// (`… (GOES-18)`), a short description, else its last level's name.
fn topic_label(topic: &str) -> String {
    let level = topic.rsplit('/').next().unwrap_or(topic);
    let Some(title) = Wis2Topic::parse(topic).ok().and_then(|t| t.title()) else {
        return level_label(level);
    };
    if let Some(short) = title
        .strip_suffix(')')
        .and_then(|t| t.rsplit_once('('))
        .map(|(_, short)| short.trim())
        .filter(|short| !short.is_empty())
    {
        return short.to_owned();
    }
    if title.chars().count() <= MAX_TITLE {
        title.to_owned()
    } else {
        level_label(level)
    }
}

fn group_title(topic: &str) -> String {
    TITLES
        .iter()
        .find(|(key, _)| *key == topic)
        .map_or_else(|| topic_label(topic), |(_, title)| (*title).to_owned())
}

/// The levels below `topic` that tell its collections apart. Levels every
/// collection shares are stepped through (`prediction` → `forecast`); a
/// collection tagged at the level reached has no child.
fn children(topic: &str, below: &[Vec<&str>]) -> Vec<Child> {
    let mut prefix = topic.to_owned();
    let mut depth = 0;
    loop {
        let mut firsts = below.iter().map(|levels| levels.get(depth).copied());
        let Some(Some(first)) = firsts.next() else {
            break;
        };
        if !firsts.all(|level| level == Some(first)) {
            break;
        }
        prefix = format!("{prefix}/{first}");
        depth += 1;
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for levels in below {
        if let Some(level) = levels.get(depth) {
            *counts.entry(level).or_default() += 1;
        }
    }
    let mut children: Vec<Child> = counts
        .into_iter()
        .map(|(level, count)| {
            let topic = format!("{prefix}/{level}");
            Child {
                label: topic_label(&topic),
                topic,
                count,
            }
        })
        .collect();
    children.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    children
}

/// A topic as a catalog row names it: its group's title, then every level
/// below the group, so rows of different groups tell themselves apart. A
/// level whose label repeats the one before it (`Forecasts`, `Forecast`) is
/// left out.
pub fn topic_path(topic: &str) -> Vec<String> {
    let same = |a: &str, b: &str| {
        let plain = |text: &str| text.to_lowercase().trim_end_matches('s').to_owned();
        plain(a) == plain(b)
    };
    let group = group_topic(topic);
    let mut path = vec![group_title(&group)];
    let mut prefix = group.clone();
    for level in topic[group.len()..].split('/').filter(|l| !l.is_empty()) {
        prefix = format!("{prefix}/{level}");
        let label = topic_label(&prefix);
        if !path.last().is_some_and(|last| same(last, &label)) {
            path.push(label);
        }
    }
    path
}

/// The group a search for `q` lists: the one whose topic `q` is, or is
/// below.
pub fn group_of<'a>(catalog: &'a Catalog, q: &str) -> Option<&'a Group> {
    let q = q.trim();
    catalog.groups.iter().find(|group| {
        group.topic.as_deref().is_some_and(|topic| {
            q == topic
                || q.strip_prefix(topic)
                    .is_some_and(|below| below.starts_with('/'))
        })
    })
}

/// What a row says of a collection's time: where data reaching past `now`
/// ends, else its newest data.
pub fn when(end: DateTime<Utc>, now: DateTime<Utc>) -> String {
    if end > now {
        format!("to {}", instant(end))
    } else {
        format!("newest {}", instant(end))
    }
}

/// Group `entries` by topic: most collections first, "Other" last. A
/// collection with topics in several groups counts in each.
pub fn catalog(entries: &[CatalogEntry], now: DateTime<Utc>) -> Catalog {
    struct Members<'a> {
        below: Vec<Vec<&'a str>>,
        times: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    }
    let mut members: BTreeMap<Option<String>, Members> = BTreeMap::new();
    for entry in entries {
        // One collection is one member of a group, whatever it is tagged
        // with below the group's topic: the first such topic names its child.
        let mut seen: Vec<Option<String>> = Vec::new();
        let topics = entry.topics.iter().map(|topic| {
            let group = group_topic(topic);
            let below: Vec<&str> = topic[group.len()..]
                .split('/')
                .filter(|level| !level.is_empty())
                .collect();
            (Some(group), below)
        });
        let untagged = entry.topics.is_empty().then(|| (None, Vec::new()));
        for (group, below) in topics.chain(untagged) {
            if seen.contains(&group) {
                continue;
            }
            seen.push(group.clone());
            let member = members.entry(group).or_insert_with(|| Members {
                below: Vec::new(),
                times: Vec::new(),
            });
            member.below.push(below);
            member.times.extend(entry.time);
        }
    }
    let ends = |times: &[(DateTime<Utc>, DateTime<Utc>)]| {
        let newest = times.iter().map(|t| t.1).filter(|end| *end <= now).max();
        let until = times.iter().map(|t| t.1).filter(|end| *end > now).max();
        (newest, until)
    };
    let mut groups: Vec<Group> = members
        .into_iter()
        .map(|(topic, member)| {
            let (newest, until) = ends(&member.times);
            Group {
                title: topic
                    .as_deref()
                    .map_or_else(|| "Other".to_owned(), group_title),
                count: member.below.len(),
                children: topic
                    .as_deref()
                    .map(|topic| children(topic, &member.below))
                    .unwrap_or_default(),
                newest,
                until,
                topic,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        (a.topic.is_none(), b.count, &a.title).cmp(&(b.topic.is_none(), a.count, &b.title))
    });
    let times: Vec<_> = entries.iter().filter_map(|entry| entry.time).collect();
    Catalog {
        total: entries.len(),
        newest: ends(&times).0,
        groups,
    }
}

fn instant(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// The line above the page title: how much there is and how fresh.
pub fn summary(catalog: &Catalog) -> String {
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let mut line = format!(
        "{} in {}",
        plural(catalog.total, "collection"),
        plural(catalog.groups.len(), "group")
    );
    if let Some(newest) = catalog.newest {
        line.push_str(&format!(" · newest data {}", instant(newest)));
    }
    line
}

/// The group cards. A group with a topic opens the catalog searched for it.
pub fn cards(root: &str, catalog: &Catalog) -> String {
    if catalog.groups.is_empty() {
        return String::new();
    }
    let mut html = String::from("<ul class=\"group-cards\" aria-label=\"Collections by kind\">");
    for group in &catalog.groups {
        let mut body = format!(
            "<span class=\"group-head\"><h2>{}</h2><span class=\"group-count\">{}</span></span>",
            escape(&group.title),
            group.count
        );
        let mut kids: Vec<String> = group
            .children
            .iter()
            .take(MAX_CHILDREN)
            .map(|child| format!("{} {}", child.label, child.count))
            .collect();
        if group.children.len() > MAX_CHILDREN {
            kids.push(format!("{} more", group.children.len() - MAX_CHILDREN));
        }
        if group.topic.is_none() {
            kids.push("Collections with no WIS2 topic".to_owned());
        }
        if !kids.is_empty() {
            body.push_str(&format!(
                "<span class=\"group-kids\">{}</span>",
                escape(&kids.join(" · "))
            ));
        }
        let when = match (group.until, group.newest) {
            (Some(until), _) => Some(format!("to {}", instant(until))),
            (None, Some(newest)) => Some(format!("newest {}", instant(newest))),
            (None, None) => None,
        };
        if let Some(when) = when {
            body.push_str(&format!("<span class=\"group-when\">{when}</span>"));
        }
        match &group.topic {
            Some(topic) => {
                body.push_str(&format!(
                    "<span class=\"group-topic\">{}</span>",
                    escape(topic)
                ));
                let query: String = form_urlencoded::Serializer::new(String::new())
                    .append_pair("q", topic)
                    .append_pair("f", "html")
                    .finish();
                html.push_str(&format!(
                    "<li><a class=\"group-card\" href=\"{}/collections?{}\">{body}</a></li>",
                    escape(root),
                    escape(&query)
                ));
            }
            None => html.push_str(&format!("<li><div class=\"group-card\">{body}</div></li>")),
        }
    }
    html.push_str("</ul>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap()
    }

    fn entry(topics: &[&str], end: Option<DateTime<Utc>>) -> CatalogEntry {
        CatalogEntry {
            topics: topics.iter().map(|t| (*t).to_owned()).collect(),
            time: end.map(|end| (at(1, 0), end)),
        }
    }

    const RADAR: &str = "weather/surface-based-observations/weather-radar";
    const SYNOP: &str = "weather/surface-based-observations/synop";
    const GLOBAL: &str = "weather/prediction/forecast/medium-range/deterministic/global";
    const LIMITED: &str = "weather/prediction/forecast/short-range/deterministic/limited-area";
    const NOWCAST: &str = "weather/prediction/forecast/nowcasting/deterministic/limited-area";

    #[test]
    fn radar_and_station_reports_are_groups_of_their_own() {
        let now = at(1, 20);
        let found = catalog(
            &[
                entry(&[RADAR], Some(at(1, 19))),
                entry(&[RADAR], Some(at(1, 18))),
                entry(&[SYNOP], Some(at(1, 17))),
            ],
            now,
        );
        let titles: Vec<_> = found
            .groups
            .iter()
            .map(|g| (g.title.as_str(), g.count))
            .collect();
        assert_eq!(
            titles,
            [("Weather radar", 2), ("Surface observations", 1)],
            "{found:?}"
        );
        assert_eq!(found.groups[0].topic.as_deref(), Some(RADAR));
        assert_eq!(found.groups[0].newest, Some(at(1, 19)));
        assert!(found.groups[0].children.is_empty());
        assert_eq!(found.newest, Some(at(1, 19)));
    }

    #[test]
    fn forecasts_are_one_group_told_apart_by_range() {
        let now = at(1, 20);
        let found = catalog(
            &[
                entry(&[GLOBAL], Some(at(16, 0))),
                entry(&[GLOBAL], Some(at(17, 12))),
                entry(&[LIMITED], Some(at(4, 9))),
                entry(&[NOWCAST], Some(at(1, 21))),
            ],
            now,
        );
        let [group] = &found.groups[..] else {
            panic!("{found:?}");
        };
        assert_eq!(group.topic.as_deref(), Some("weather/prediction"));
        assert_eq!(group.title, "Forecasts");
        let children: Vec<_> = group
            .children
            .iter()
            .map(|c| (c.label.as_str(), c.topic.as_str(), c.count))
            .collect();
        assert_eq!(
            children,
            [
                (
                    "Medium-range",
                    "weather/prediction/forecast/medium-range",
                    2
                ),
                ("Nowcasting", "weather/prediction/forecast/nowcasting", 1),
                ("Short-range", "weather/prediction/forecast/short-range", 1)
            ]
        );
        assert_eq!((group.newest, group.until), (None, Some(at(17, 12))));
        // Nothing has data at or before now.
        assert_eq!(found.newest, None);
    }

    #[test]
    fn satellites_are_named_by_their_abbreviation() {
        let found = catalog(
            &[
                entry(&["weather/space-based-observations/goes-18/abi"], None),
                entry(&["weather/space-based-observations/himawari-9/ahi"], None),
                entry(&["weather/space-based-observations"], None),
            ],
            at(1, 20),
        );
        let group = &found.groups[0];
        assert_eq!((group.title.as_str(), group.count), ("Satellite", 3));
        let children: Vec<_> = group
            .children
            .iter()
            .map(|c| (c.label.as_str(), c.count))
            .collect();
        assert_eq!(children, [("GOES-18", 1), ("Himawari-9", 1)]);
    }

    #[test]
    fn a_collection_without_a_topic_is_other_and_last() {
        let found = catalog(
            &[
                entry(&[], None),
                entry(&[], None),
                entry(&["weather/advisories-warnings"], Some(at(6, 16))),
            ],
            at(1, 20),
        );
        let titles: Vec<_> = found.groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles, ["Warnings", "Other"]);
        assert_eq!(found.total, 3);
        assert_eq!(
            summary(&found),
            "3 collections in 2 groups",
            "no data at or before now"
        );
    }

    #[test]
    fn two_topics_in_one_group_count_the_collection_once() {
        let found = catalog(&[entry(&[GLOBAL, LIMITED, RADAR], None)], at(1, 20));
        let counts: Vec<_> = found
            .groups
            .iter()
            .map(|g| (g.title.as_str(), g.count))
            .collect();
        assert_eq!(counts, [("Forecasts", 1), ("Weather radar", 1)]);
    }

    #[test]
    fn a_row_names_its_topic_from_the_group_down() {
        assert_eq!(
            topic_path(GLOBAL),
            ["Forecasts", "Medium-range", "Deterministic", "Global"],
            "the level repeating the group's title is left out"
        );
        assert_eq!(topic_path(RADAR), ["Weather radar"]);
        assert_eq!(
            topic_path("weather/space-based-observations/goes-18/abi"),
            ["Satellite", "GOES-18", "ABI"]
        );
        // A topic the hierarchy does not hold is named by its levels.
        assert_eq!(
            topic_path("ocean/unknown-level/deeper"),
            ["Unknown-level", "Deeper"]
        );
    }

    #[test]
    fn a_search_for_a_topic_or_below_it_is_in_its_group() {
        let found = catalog(&[entry(&[GLOBAL], None), entry(&[RADAR], None)], at(1, 20));
        let title = |q: &str| group_of(&found, q).map(|g| g.title.as_str());
        assert_eq!(title("weather/prediction"), Some("Forecasts"));
        assert_eq!(
            title("weather/prediction/forecast/medium-range"),
            Some("Forecasts")
        );
        assert_eq!(title(RADAR), Some("Weather radar"));
        assert_eq!(title("weather/predictions"), None);
        assert_eq!(title("radar"), None);
    }

    #[test]
    fn a_card_opens_the_catalog_searched_for_its_topic() {
        let found = catalog(
            &[entry(&[RADAR], Some(at(1, 19))), entry(&[], None)],
            at(1, 20),
        );
        let html = cards("https://example.test", &found);
        assert!(
            html.contains(
                "href=\"https://example.test/collections?q=weather%2Fsurface-based-observations%2Fweather-radar&amp;f=html\""
            ),
            "{html}"
        );
        assert!(html.contains("newest 2026-12-01 19:00 UTC"), "{html}");
        // A group without a topic has nothing to search for.
        assert!(html.contains("<li><div class=\"group-card\">"), "{html}");
        assert_eq!(cards("https://example.test", &catalog(&[], at(1, 20))), "");
    }
}
