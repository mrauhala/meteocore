//! Parser for ECMWF `.index` sidecar files (JSON-lines format).
//!
//! Each line maps a single GRIB message to its byte range within the
//! corresponding `.grib2` file, enabling efficient HTTP Range reads.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::Deserialize;

use crate::catalog::{MessageEntry, MAX_MESSAGE_LEN};
use crate::step::Step;

/// Index file format.
///
/// `EcmwfJson` is the original ECMWF JSON-lines format (one JSON object per
/// line). `Wgrib2` is NOAA's wgrib2 colon-separated text format used by GFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexFormat {
    EcmwfJson,
    Wgrib2,
}

impl IndexFormat {
    /// Parse from config string. Returns `EcmwfJson` for `None` (the default).
    pub fn from_config(s: Option<&str>) -> Option<Self> {
        match s {
            None | Some("ecmwf-json") => Some(Self::EcmwfJson),
            Some("wgrib2") => Some(Self::Wgrib2),
            _ => None,
        }
    }
}

/// Raw JSON structure of one line in an ECMWF `.index` file.
#[derive(Debug, Deserialize)]
struct IndexLine {
    #[allow(dead_code)]
    domain: Option<String>,
    date: String,
    time: String,
    #[allow(dead_code)]
    expver: Option<String>,
    step: String,
    levtype: String,
    levelist: Option<String>,
    param: String,
    #[serde(rename = "_offset")]
    offset: u64,
    #[serde(rename = "_length")]
    length: u64,
}

/// Parsed result from an index file.
pub struct IndexResult {
    /// Model reference time (run time), parsed from the index file.
    pub reference_time: DateTime<Utc>,
    pub step: Step,
    /// Individual GRIB message entries.
    pub messages: Vec<MessageEntry>,
}

/// Parse the contents of an ECMWF `.index` file.
///
/// A file is catalogued at one step, [`file_step`] of its lines. Lines of
/// another step are left out, with one INFO per file: the 0 h file of an IFS
/// run holds a 224-byte placeholder of `mx2t3` and `mn2t3` at step 3, whose
/// real fields are in the 3 h file, and catalogued at step 3 a placeholder
/// would stand beside the real field in one step's messages.
///
/// At step 0 a maximum or minimum over the time before the step
/// ([`is_window_extremum`]) is left out too, in the same INFO: `10fg` of
/// that file is the same placeholder, at the file's own step.
///
/// Returns `None`, with a WARN naming the file by `path`, if no line of it
/// can be read, a step cannot be read or its lines give no one step for the
/// file. ECMWF's ensemble probabilities and means
/// (`…-240h-enfo-ep.index`) hold every step of the forecast in one file.
///
/// A message longer than [`MAX_MESSAGE_LEN`] is left out, with one WARN per
/// file; a file with no other message is refused.
pub fn parse_ecmwf_json(path: &str, content: &str) -> Option<IndexResult> {
    read_ecmwf_json(path, content)
        .inspect_err(|reason| tracing::warn!("Skipping index {path}: {reason}"))
        .ok()
}

/// [`parse_ecmwf_json`], with why a file is refused. What is left out of a
/// file is logged only when it is not: the reason says it then.
pub(crate) fn read_ecmwf_json(path: &str, content: &str) -> Result<IndexResult, String> {
    let mut entries: Vec<(Step, IndexLine)> = Vec::new();
    // Lines that are no index entry, counted with the first's error.
    let mut unparseable: Option<(usize, serde_json::Error)> = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let entry: IndexLine = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(e) => {
                unparseable.get_or_insert((0, e)).0 += 1;
                continue;
            }
        };

        let Some(step) = parse_ecmwf_step(&entry.step) else {
            return Err(format!(
                "cannot read the step {:?} of '{}'",
                entry.step, entry.param
            ));
        };
        if step > Step::MAX {
            return Err(format!(
                "the step {:?} of '{}' is past {}, longer than any forecast",
                entry.step,
                entry.param,
                Step::MAX
            ));
        }
        entries.push((step, entry));
    }

    let Some(step) = file_step(path, &entries)? else {
        return Err(match unparseable {
            Some((count, e)) => format!("none of its {count} line(s) is an index entry: {e}"),
            None => "it is empty".into(),
        });
    };
    let of_step = |(entry_step, _): &(Step, IndexLine)| *entry_step == step;
    let (_, first) = entries
        .iter()
        .find(|entry| of_step(entry))
        .expect("the file's step is one of its lines'");
    let Some(reference_time) = parse_ecmwf_ref_time(&first.date, &first.time) else {
        return Err(format!(
            "cannot read its run from date {:?} and time {:?}",
            first.date, first.time
        ));
    };

    let mut messages = Vec::with_capacity(entries.len());
    // Messages left out, counted with the first's name and step or length:
    // one line per file, not one per message.
    let mut other_steps: Option<(usize, String, String)> = None;
    let mut no_window: Option<(usize, String)> = None;
    let mut oversized: Option<(usize, String, u64)> = None;
    for (entry_step, entry) in entries {
        if entry_step != step {
            other_steps.get_or_insert((0, entry.param, entry.step)).0 += 1;
            continue;
        }
        if step == Step::ZERO && is_window_extremum(&entry.param) {
            no_window.get_or_insert((0, entry.param)).0 += 1;
            continue;
        }
        if entry.length > MAX_MESSAGE_LEN {
            oversized.get_or_insert((0, entry.param, entry.length)).0 += 1;
            continue;
        }

        let level = entry.levelist.and_then(|l| l.parse::<u32>().ok());

        messages.push(MessageEntry {
            source_url: None,
            step_kind: crate::wgrib2_index::StepKind::Instant,
            param: entry.param,
            levtype: entry.levtype,
            level,
            offset: entry.offset,
            length: Some(entry.length),
            at_most: None,
        });
    }

    if let (true, Some((count, param, length))) = (messages.is_empty(), &oversized) {
        return Err(format!(
            "its {count} message(s) are longer than the {MAX_MESSAGE_LEN}-byte limit, first \
             '{param}' of {length} bytes"
        ));
    }
    if let (true, Some((_, param))) = (messages.is_empty(), &no_window) {
        return Err(format!(
            "all it holds at step 0 are maxima and minima over no time, first '{param}'"
        ));
    }
    if let Some((count, e)) = unparseable {
        tracing::warn!("Index {path}: skipping {count} unparseable line(s), first: {e}");
    }
    let other_steps = other_steps.map(|(count, param, other)| {
        format!(
            "{count} message(s) of another step than the file's {step}, first '{param}' of \
             step {other:?}"
        )
    });
    let no_window = no_window.map(|(count, param)| {
        format!("{count} maximum or minimum field(s) over no time at step 0, first '{param}'")
    });
    let left_out: Vec<String> = other_steps.into_iter().chain(no_window).collect();
    if !left_out.is_empty() {
        tracing::info!("Index {path}: leaving out {}", left_out.join(", and "));
    }
    if let Some((count, param, length)) = oversized {
        tracing::warn!(
            "Index {path}: skipping {count} message(s) longer than the {MAX_MESSAGE_LEN}-byte \
             limit, first '{param}' of {length} bytes"
        );
    }

    Ok(IndexResult {
        reference_time,
        step,
        messages,
    })
}

/// Whether `param` is a maximum or minimum over the time before its step, by
/// ECMWF's short name: since the previous post-processing step (`10fg`,
/// `mx2t`), or over the last hours the name states (`10fg3`, `mn2t6`).
///
/// Such a field does not exist at step 0, where no time has passed: ECMWF
/// publishes a placeholder, a constant 0 whose Section 4 states a maximum
/// over 0 hours, and served it is a gust of 0 m/s, or 0 K, everywhere. An
/// accumulation over no time is 0 and stays (`tp`, `ssrd`), though it is as
/// short a message, so the length does not tell the two apart. Neither
/// does the index: its lines name no statistic. `i10fg` is instantaneous,
/// and `10fgg15` a probability.
fn is_window_extremum(param: &str) -> bool {
    const NAMES: [&str; 9] = [
        "10fg", "10efg", "10nfg", "mx2t", "mn2t", "mxtpr", "mntpr", "mxcape", "mxcapes",
    ];
    NAMES.contains(&param.trim_end_matches(|c: char| c.is_ascii_digit()))
}

/// The one step an index file is catalogued at: the step of all its lines,
/// else the step of more than half of them, unless the file's name gives
/// another ([`named_step`]). `None` for a file without lines, an error for
/// one whose lines give no such step.
///
/// The name alone does not decide: `…-240h-enfo-ep.index` holds lines of
/// step 240 among those of every other step.
fn file_step(path: &str, entries: &[(Step, IndexLine)]) -> Result<Option<Step>, String> {
    let Some((first, _)) = entries.first() else {
        return Ok(None);
    };
    let Some((other, line)) = entries.iter().find(|(step, _)| step != first) else {
        return Ok(Some(*first));
    };

    let mut lines_of: BTreeMap<Step, usize> = BTreeMap::new();
    for (step, _) in entries {
        *lines_of.entry(*step).or_default() += 1;
    }
    let majority = lines_of
        .into_iter()
        .find_map(|(step, lines)| (lines > entries.len() / 2).then_some(step));
    let named = named_step(path);
    match majority {
        Some(step) if named.is_none_or(|named| named == step) => Ok(Some(step)),
        Some(step) => Err(format!(
            "it holds several forecast steps, most lines {step}, which its name does not give"
        )),
        None => Err(format!(
            "it holds several forecast steps ({first}, and {other} of '{}'), none in most \
             of its lines",
            line.param
        )),
    }
}

/// The step an ECMWF open-data file name gives: its second part,
/// `<run>-<step>h-<stream>-<type>`.
fn named_step(path: &str) -> Option<Step> {
    let name = path.rsplit('/').next()?;
    let hours = name.split('-').nth(1)?.strip_suffix('h')?.parse().ok()?;
    Some(Step::hours(hours))
}

/// The forecast step of an ECMWF index line: `"24"` in hours or, as ecCodes
/// prints sub-hourly steps, `"90m"` in minutes; or the end of the window
/// `"0-24"` that a statistic covers, as for wgrib2 windows.
fn parse_ecmwf_step(step: &str) -> Option<Step> {
    let one = |step: &str| match step.strip_suffix('m') {
        Some(minutes) => minutes.parse().ok().map(Step::minutes),
        None => step.parse().ok().map(Step::hours),
    };
    let Some((start, end)) = step.split_once('-') else {
        return one(step);
    };
    let (start, end) = (one(start)?, one(end)?);
    (start <= end).then_some(end)
}

/// Parse an ECMWF-style reference time from separate `date` (YYYYMMDD) and
/// `time` (HHMM) strings.
fn parse_ecmwf_ref_time(date: &str, time: &str) -> Option<DateTime<Utc>> {
    let nd = NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    let nt = NaiveTime::parse_from_str(time, "%H%M").ok()?;
    Some(nd.and_time(nt).and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ecmwf_json_index() {
        let content = r#"{"domain": "g", "date": "20260405", "time": "0000", "expver": "0001", "class": "od", "type": "fc", "stream": "oper", "step": "0", "levelist": "150", "levtype": "pl", "param": "q", "_offset": 0, "_length": 572555}
{"domain": "g", "date": "20260405", "time": "0000", "expver": "0001", "class": "od", "type": "fc", "stream": "oper", "step": "0", "levtype": "sfc", "param": "2d", "_offset": 572555, "_length": 688894}
{"domain": "g", "date": "20260405", "time": "0000", "expver": "0001", "class": "od", "type": "fc", "stream": "oper", "levtype": "sfc", "step": "0", "param": "ssrd", "_offset": 2557842, "_length": 224}"#;

        let result = parse_ecmwf_json("test.index", content).unwrap();
        assert_eq!(
            result.reference_time.to_rfc3339(),
            "2026-04-05T00:00:00+00:00"
        );
        assert_eq!(result.step, Step::ZERO);
        assert_eq!(result.messages.len(), 3);

        // Pressure level message
        assert_eq!(result.messages[0].param, "q");
        assert_eq!(result.messages[0].levtype, "pl");
        assert_eq!(result.messages[0].level, Some(150));
        assert_eq!(result.messages[0].offset, 0);
        assert_eq!(result.messages[0].length, Some(572555));

        // Surface message (no levelist)
        assert_eq!(result.messages[1].param, "2d");
        assert_eq!(result.messages[1].levtype, "sfc");
        assert_eq!(result.messages[1].level, None);
    }

    /// A message of exactly the limit is kept; one byte more, or a length
    /// no file can have, is left out, and a file of only such messages is
    /// refused.
    #[test]
    fn a_message_over_the_length_limit_is_left_out() {
        let line = |param: &str, length: u64| {
            serde_json::json!({
                "date": "20260405", "time": "0000", "step": "6", "param": param,
                "levtype": "sfc", "_offset": 0, "_length": length
            })
            .to_string()
        };
        let content = [
            line("2t", MAX_MESSAGE_LEN),
            line("over", MAX_MESSAGE_LEN + 1),
            line("max", u64::MAX),
        ]
        .join("\n");
        let (parsed, lines) = crate::test_support::log::capture(tracing::Level::WARN, || {
            parse_ecmwf_json("run/a.index", &content)
        });
        let kept = parsed.unwrap().messages;
        assert_eq!(kept.len(), 1);
        assert_eq!(
            (kept[0].param.as_str(), kept[0].length),
            ("2t", Some(MAX_MESSAGE_LEN))
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        let message = lines[0]["message"].as_str().unwrap();
        assert!(
            message.contains("run/a.index") && message.contains("skipping 2 message(s)"),
            "{message}"
        );
        assert!(parse_ecmwf_json("b.index", &line("over", MAX_MESSAGE_LEN + 1)).is_none());
    }

    #[test]
    fn parse_empty_index() {
        assert!(parse_ecmwf_json("test.index", "").is_none());
        assert!(parse_ecmwf_json("test.index", "   \n   \n").is_none());
    }

    /// One index line per `(step, param)`, 100 bytes each.
    fn index(lines: &[(&str, &str)]) -> String {
        lines
            .iter()
            .enumerate()
            .map(|(i, (step, param))| {
                let line = serde_json::json!({
                    "date": "20260405", "time": "0000", "type": "ep",
                    "stream": "enfo", "step": step, "levtype": "sfc",
                    "param": param, "_offset": i * 100, "_length": 100
                });
                format!("{line}\n")
            })
            .collect()
    }

    /// Not through `parse_ecmwf_json`: its warning, first raised on a thread
    /// without a subscriber, would stay off for the test that captures it.
    fn parsed_step(lines: &[(&str, &str)]) -> Option<Step> {
        Some(read_ecmwf_json("test.index", &index(lines)).ok()?.step)
    }

    #[test]
    fn a_range_step_is_its_end() {
        assert_eq!(parsed_step(&[("0-24", "tp")]), Some(Step::hours(24)));
        assert_eq!(parsed_step(&[("240-264", "tpg1")]), Some(Step::hours(264)));
        // A window ending at the file's own step belongs to it.
        assert_eq!(
            parsed_step(&[("24", "2t"), ("0-24", "tp")]),
            Some(Step::hours(24))
        );
        assert_eq!(
            parsed_step(&[("0-24", "tp"), ("24", "2t")]),
            Some(Step::hours(24))
        );
    }

    #[test]
    fn a_step_in_minutes_is_at_its_own_time() {
        assert_eq!(parsed_step(&[("90m", "2t")]), Some(Step::minutes(90)));
        assert_eq!(parsed_step(&[("0m-30m", "tp")]), Some(Step::minutes(30)));
        assert_eq!(
            parsed_step(&[("60m", "2t"), ("1", "tp")]),
            Some(Step::hours(1))
        );
        assert_eq!(parsed_step(&[("0", "2t"), ("30m", "2t")]), None);
    }

    #[test]
    fn a_step_that_cannot_be_read_refuses_the_file() {
        for step in [
            "", "abc", "m", "30s", "1h30m", "-24", "24-", "24-0", "0-24-48", "1.5",
        ] {
            assert_eq!(parsed_step(&[(step, "tp")]), None, "{step:?}");
            // Wherever the line is.
            assert_eq!(parsed_step(&[("24", "2t"), (step, "tp")]), None, "{step:?}");
        }
    }

    #[test]
    fn a_maximum_over_no_time_is_left_out_at_step_0_only() {
        let extrema = [
            "10fg", "10fg3", "10fg6", "mx2t", "mn2t", "mx2t3", "mn2t6", "mxtpr", "mntpr3",
            "mxcape6", "mxcapes6",
        ];
        // Zero accumulated, instantaneous, a probability, and near misses.
        let kept = ["tp", "ssrd", "i10fg", "10fgg15", "2t", "mx2ta", "10", ""];
        for step in ["0", "0m", "0-0", "3", "0-3"] {
            let lines: Vec<_> = kept.iter().chain(&extrema).map(|&p| (step, p)).collect();
            let parsed = read_ecmwf_json("test.index", &index(&lines)).unwrap();
            let names: Vec<_> = parsed.messages.iter().map(|m| m.param.as_str()).collect();
            let all = [&kept[..], &extrema[..]].concat();
            let expected = if step.ends_with('3') { &all[..] } else { &kept };
            assert_eq!(names, expected, "{step}");
        }
        let refused = read_ecmwf_json("test.index", &index(&[("0", "10fg")]));
        assert!(refused.is_err_and(|reason| reason.contains("'10fg'")));
    }

    #[test]
    fn a_step_longer_than_any_forecast_refuses_the_file() {
        let hours = Step::MAX.whole_hours().unwrap();
        let max = hours.to_string();
        assert_eq!(parsed_step(&[(&max, "tp")]), Some(Step::MAX));
        let past = (hours + 1).to_string();
        assert_eq!(parsed_step(&[(&past, "tp")]), None);
        assert_eq!(parsed_step(&[(&format!("0-{past}"), "tp")]), None);
    }

    #[test]
    fn steps_that_disagree_refuse_the_file() {
        assert_eq!(parsed_step(&[("75", "msl"), ("78", "msl")]), None);
        assert_eq!(parsed_step(&[("0-24", "tp"), ("12-36", "tp")]), None);
        assert_eq!(parsed_step(&[("0", "2t"), ("0-24", "tp")]), None);
    }

    #[test]
    fn a_file_is_at_the_step_of_most_of_its_lines_unless_its_name_differs() {
        let step = |path: &str, steps: &[&str]| {
            let lines: Vec<_> = steps.iter().map(|&step| (step, "2t")).collect();
            let parsed = read_ecmwf_json(path, &index(&lines)).ok()?;
            // Only the lines of that step are kept, wherever they are.
            let kept = steps
                .iter()
                .filter(|step| parse_ecmwf_step(step) == Some(parsed.step))
                .count();
            assert_eq!(parsed.messages.len(), kept, "{path} {steps:?}");
            Some(parsed.step)
        };
        let named = "20261228/00z/20261228000000-6h-oper-fc.index";
        for path in [named, "a.index", "a-b.index"] {
            assert_eq!(step(path, &["6", "6", "9"]), Some(Step::hours(6)), "{path}");
            assert_eq!(
                step(path, &["9", "6", "0-6"]),
                Some(Step::hours(6)),
                "{path}"
            );
            // Half is not most.
            assert_eq!(step(path, &["6", "9"]), None, "{path}");
            assert_eq!(step(path, &["6", "6", "9", "12"]), None, "{path}");
        }
        assert_eq!(step("a.index", &["9", "9", "6"]), Some(Step::hours(9)));
        assert_eq!(step(named, &["9", "9", "6"]), None);
        // Lines that agree are the step, whatever the name.
        assert_eq!(step(named, &["9", "9"]), Some(Step::hours(9)));
    }

    /// The 0 h index of an IFS run as ECMWF publishes it: 192 lines of step
    /// 0, and `mx2t3` and `mn2t3` at step 3 (`testdata/ecmwf-open-data`).
    const IFS_0H: &str = "20261228000000-0h-oper-fc.index";

    fn ifs_0h() -> String {
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testdata/ecmwf-open-data/"
        );
        std::fs::read_to_string(format!("{dir}{IFS_0H}")).unwrap()
    }

    #[test]
    fn the_analysis_index_of_an_ifs_run_is_its_step_0_lines() {
        let content = ifs_0h();
        assert_eq!(content.lines().count(), 194);
        let (parsed, log) = crate::test_support::log::capture(tracing::Level::INFO, || {
            parse_ecmwf_json(IFS_0H, &content)
        });
        let parsed = parsed.expect("the analysis is catalogued");
        assert_eq!(parsed.step, Step::ZERO);
        assert_eq!(
            parsed.reference_time.to_rfc3339(),
            "2026-12-28T00:00:00+00:00"
        );
        assert_eq!(parsed.messages.len(), 191);
        assert!(!parsed
            .messages
            .iter()
            .any(|m| ["mx2t3", "mn2t3", "10fg"].contains(&m.param.as_str())));
        // As short, and right: nothing has accumulated.
        assert!(parsed
            .messages
            .iter()
            .any(|m| m.param == "tp" && m.length == Some(224)));

        // One line per file, below WARN.
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0]["level"], "INFO");
        let message = log[0]["message"].as_str().unwrap();
        assert!(
            message.contains(IFS_0H)
                && message.contains("2 message(s) of another step")
                && message.contains("1 maximum or minimum field(s)")
                && message.contains("'10fg'"),
            "{message}"
        );
    }

    /// Scanned beside the run's 3 h file, the analysis is a valid time, and
    /// `mx2t3` is at 3 h only, from the 3 h file's own message.
    #[test]
    fn a_scan_advertises_the_analysis_and_takes_3_hour_extremes_from_the_3_h_file() {
        use ds_core::map_engine::MapEngine;

        const IFS_3H: &str = "20261228000000-3h-oper-fc";
        let line = |param: &str, offset: u64| {
            serde_json::json!({
                "date": "20261228", "time": "0000", "step": "3", "levtype": "sfc",
                "param": param, "_offset": offset, "_length": 600_000
            })
            .to_string()
        };
        let hour = |h: i64| {
            "2026-12-28T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + chrono::Duration::hours(h)
        };
        let scan = |parameters: Option<&[&str]>| {
            let source = crate::test_support::TestSource::new();
            std::fs::write(source.dir.join(IFS_0H), ifs_0h()).unwrap();
            let three = [line("2t", 0), line("mx2t3", 600_000)].join("\n");
            std::fs::write(source.dir.join(format!("{IFS_3H}.index")), three).unwrap();
            let mut config = source.config();
            config.index_format = None;
            config.index_suffix = None;
            config.data_suffix = Some(".grib2".into());
            config.parameters = parameters.map(|p| p.iter().map(|p| p.to_string()).collect());
            crate::GribEngine::new("ifs", &config).unwrap()
        };

        let engine = scan(None);
        assert_eq!(engine.raster_info().times.to_vec(), [hour(0), hour(3)]);
        let catalog = engine.catalog();
        let run = catalog.latest_run().unwrap();
        assert_eq!(run.steps[&Step::hours(0)].messages.len(), 191);
        let three: Vec<_> = run.steps[&Step::hours(3)]
            .messages
            .iter()
            .filter(|m| m.param == "mx2t3")
            .collect();
        assert_eq!(three.len(), 1);
        assert_eq!((three[0].offset, three[0].length), (600_000, Some(600_000)));
        let origin = three[0].source_url.as_deref().unwrap();
        assert!(origin.ends_with(&format!("{IFS_3H}.grib2")), "{origin}");

        // The filter keeps its parameters of the analysis, and an analysis
        // without any is no valid time.
        let engine = scan(Some(&["2t", "msl", "mx2t3"]));
        let catalog = engine.catalog();
        let mut params = catalog.latest_run().unwrap().steps[&Step::hours(0)].param_names();
        params.sort_unstable();
        assert_eq!(params, ["2t", "msl"]);
        let engine = scan(Some(&["mx2t3"]));
        assert_eq!(engine.raster_info().times.to_vec(), [hour(3)]);
    }

    /// ECMWF's ensemble folder holds an index per step (`-24h-enfo-ef`) and
    /// two of probabilities and means over many steps (`-240h-enfo-ep`),
    /// whose first line's step the whole file used to be served at.
    #[test]
    fn a_scan_skips_the_ensemble_products_of_many_steps_by_name() {
        let source = crate::test_support::TestSource::new();
        let write = |name: &str, lines: &[(&str, &str)]| {
            std::fs::write(source.dir.join(name), index(lines)).unwrap();
        };
        write(
            "20260405000000-24h-enfo-ef.index",
            &[("24", "msl"), ("24", "2t")],
        );
        // The first lines of the real files of 2026-12-26 00Z.
        write(
            "20260405000000-240h-enfo-ep.index",
            &[("75", "msl"), ("0-24", "tpg1"), ("240", "msl")],
        );
        write(
            "20260405000000-360h-enfo-ep.index",
            &[("228-252", "10fgg15"), ("246", "msl")],
        );
        let mut config = source.config();
        config.index_format = None;
        config.index_suffix = None;

        let log = LogBuffer::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        let engine = tracing::subscriber::with_default(subscriber, || {
            crate::GribEngine::new("enfo", &config).unwrap()
        });
        let catalog = engine.catalog();
        let run = catalog.latest_run().unwrap();
        assert_eq!(
            run.steps.keys().copied().collect::<Vec<_>>(),
            [Step::hours(24)]
        );
        assert_eq!(run.steps[&Step::hours(24)].param_names(), ["msl", "2t"]);

        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        for name in ["-240h-enfo-ep.index", "-360h-enfo-ep.index"] {
            let named = log.lines().filter(|line| line.contains(name)).count();
            assert_eq!(named, 1, "{name}: {log}");
        }
    }

    #[derive(Clone, Default)]
    struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn index_format_from_config() {
        assert_eq!(IndexFormat::from_config(None), Some(IndexFormat::EcmwfJson));
        assert_eq!(
            IndexFormat::from_config(Some("ecmwf-json")),
            Some(IndexFormat::EcmwfJson)
        );
        assert_eq!(
            IndexFormat::from_config(Some("wgrib2")),
            Some(IndexFormat::Wgrib2)
        );
        assert_eq!(IndexFormat::from_config(Some("bogus")), None);
    }
}
