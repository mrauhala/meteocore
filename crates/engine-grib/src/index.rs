//! Parser for ECMWF `.index` sidecar files (JSON-lines format).
//!
//! Each line maps a single GRIB message to its byte range within the
//! corresponding `.grib2` file, enabling efficient HTTP Range reads.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::Deserialize;

use crate::catalog::{MessageEntry, MAX_MESSAGE_LEN, MAX_STEP_HOURS};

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
    /// Forecast step in hours.
    pub step: u32,
    /// Individual GRIB message entries.
    pub messages: Vec<MessageEntry>,
}

/// Parse the contents of an ECMWF `.index` file.
///
/// Returns `None` if the file is empty or unparseable, and, with a WARN
/// naming it by `path`, if its lines give no one step: a step that cannot be
/// read, or steps that differ. ECMWF's ensemble probabilities and means
/// (`…-240h-enfo-ep.index`) hold every step of the forecast in one file, and
/// a file is catalogued at one step.
///
/// A message longer than [`MAX_MESSAGE_LEN`] is left out, with one WARN per
/// file; a file with no other message is `None`.
pub fn parse_ecmwf_json(path: &str, content: &str) -> Option<IndexResult> {
    parse_lines(path, content).unwrap_or_else(|reason| {
        tracing::warn!("Skipping index {path}: {reason}");
        None
    })
}

/// [`parse_ecmwf_json`], with why a file is refused.
fn parse_lines(path: &str, content: &str) -> Result<Option<IndexResult>, String> {
    let mut date = String::new();
    let mut time = String::new();
    let mut step: Option<u32> = None;
    let mut messages = Vec::new();
    // Messages left out for a length past MAX_MESSAGE_LEN, with the first's
    // name and length: one warning per file, not one per message.
    let mut oversized: Option<(usize, String, u64)> = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let entry: IndexLine = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("Skipping unparseable index line: {e}");
                continue;
            }
        };

        let Some(entry_step) = parse_ecmwf_step(&entry.step) else {
            return Err(format!(
                "cannot read the step {:?} of '{}'",
                entry.step, entry.param
            ));
        };
        if entry_step > MAX_STEP_HOURS {
            return Err(format!(
                "the step {:?} of '{}' is past {MAX_STEP_HOURS} h, longer than any forecast",
                entry.step, entry.param
            ));
        }
        match step {
            None => {
                date.clone_from(&entry.date);
                time.clone_from(&entry.time);
                step = Some(entry_step);
            }
            Some(step) if step != entry_step => {
                return Err(format!(
                    "it holds several forecast steps ({step} h, and {:?} of '{}')",
                    entry.step, entry.param
                ));
            }
            Some(_) => {}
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
        });
    }

    if let Some((count, param, length)) = oversized {
        tracing::warn!(
            "Index {path}: skipping {count} message(s) longer than the {MAX_MESSAGE_LEN}-byte \
             limit, first '{param}' of {length} bytes"
        );
        if messages.is_empty() {
            return Ok(None);
        }
    }

    // Set by the first message.
    let Some(step) = step else {
        return Ok(None);
    };
    let Some(reference_time) = parse_ecmwf_ref_time(&date, &time) else {
        return Ok(None);
    };
    Ok(Some(IndexResult {
        reference_time,
        step,
        messages,
    }))
}

/// The forecast step in hours of an ECMWF index line: `"24"`, or the end of
/// the window `"0-24"` that a statistic covers, as for wgrib2 windows.
fn parse_ecmwf_step(step: &str) -> Option<u32> {
    let Some((start, end)) = step.split_once('-') else {
        return step.parse().ok();
    };
    let (start, end): (u32, u32) = (start.parse().ok()?, end.parse().ok()?);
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
        assert_eq!(result.step, 0);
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
    fn parsed_step(lines: &[(&str, &str)]) -> Option<u32> {
        let parsed = parse_lines("test.index", &index(lines)).ok()?;
        Some(parsed.expect("neither refused nor parsed").step)
    }

    #[test]
    fn a_range_step_is_its_end() {
        assert_eq!(parsed_step(&[("0-24", "tp")]), Some(24));
        assert_eq!(parsed_step(&[("240-264", "tpg1")]), Some(264));
        // A window ending at the file's own step belongs to it.
        assert_eq!(parsed_step(&[("24", "2t"), ("0-24", "tp")]), Some(24));
        assert_eq!(parsed_step(&[("0-24", "tp"), ("24", "2t")]), Some(24));
    }

    #[test]
    fn a_step_that_cannot_be_read_refuses_the_file() {
        for step in ["", "abc", "30m", "-24", "24-", "24-0", "0-24-48", "1.5"] {
            assert_eq!(parsed_step(&[(step, "tp")]), None, "{step:?}");
            // Wherever the line is.
            assert_eq!(parsed_step(&[("24", "2t"), (step, "tp")]), None, "{step:?}");
        }
    }

    #[test]
    fn a_step_longer_than_any_forecast_refuses_the_file() {
        let max = MAX_STEP_HOURS.to_string();
        assert_eq!(parsed_step(&[(&max, "tp")]), Some(MAX_STEP_HOURS));
        let past = (MAX_STEP_HOURS + 1).to_string();
        assert_eq!(parsed_step(&[(&past, "tp")]), None);
        assert_eq!(parsed_step(&[(&format!("0-{past}"), "tp")]), None);
    }

    #[test]
    fn steps_that_disagree_refuse_the_file() {
        assert_eq!(parsed_step(&[("75", "msl"), ("78", "msl")]), None);
        assert_eq!(parsed_step(&[("0-24", "tp"), ("12-36", "tp")]), None);
        assert_eq!(parsed_step(&[("0", "2t"), ("0-24", "tp")]), None);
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
        assert_eq!(run.steps.keys().copied().collect::<Vec<_>>(), [24]);
        assert_eq!(run.steps[&24].param_names(), ["msl", "2t"]);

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
