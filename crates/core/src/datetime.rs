use chrono::{DateTime, Duration, Utc};

use crate::error::DataServerError;

/// Parse an ISO 8601 positive duration (e.g. `"PT12H"`, `"P1D"`, `"P1DT6H"`)
/// into a `chrono::Duration`. Rejects zero-length and signed durations —
/// callers that need signed offsets should layer on top of this.
///
/// Units are weeks or days, then hours, minutes and whole seconds. Calendar
/// years and months are rejected: their length depends on the date they
/// are added to, which a fixed `Duration` cannot express. A duration too
/// long for `Duration` is an error, never a panic or a wrapped value: EDR's
/// repeating `datetime` interval (#933) passes request input here.
pub fn parse_iso8601_duration(s: &str) -> Result<Duration, DataServerError> {
    let rest = s.strip_prefix('P').ok_or_else(|| {
        DataServerError::Config(format!(
            "Invalid ISO 8601 duration '{s}': must start with 'P'"
        ))
    })?;

    let (date_part, time_part) = if let Some(t_pos) = rest.find('T') {
        (&rest[..t_pos], &rest[t_pos + 1..])
    } else {
        (rest, "")
    };

    let mut total_seconds: i64 = 0;

    // Reject any sign character anywhere in `rest` up front. ISO 8601 doesn't
    // permit negative components within a positive duration, and without this
    // check `P1DT-2H` parses as 22h because `i64::parse("-2")` succeeds — a
    // config typo would produce a surprising window length, not an error.
    if rest.contains('-') || rest.contains('+') {
        return Err(DataServerError::Config(format!(
            "Invalid ISO 8601 duration '{s}': signed components are not permitted"
        )));
    }

    if !date_part.is_empty() {
        // Years and months have no fixed length (`P1M` from 31 January), so
        // name them rather than falling into the days branch's "Invalid
        // days" / "supported units" messages below.
        if date_part.contains('Y') || date_part.contains('M') {
            return Err(DataServerError::Config(format!(
                "Invalid ISO 8601 duration '{s}': calendar years ('Y') and months ('M') are not \
                 supported, since their length varies; use days ('D') or weeks ('W')"
            )));
        }
        // Mixed week-and-day forms (`P1W2D`) are unsupported. Catch them
        // explicitly here — otherwise the parser falls into the days branch
        // below, fails on `"1W2".parse::<u64>()`, and surfaces a misleading
        // "Invalid days" message that hides the real issue.
        if date_part.contains('W') && date_part.contains('D') {
            return Err(DataServerError::Config(format!(
                "Invalid ISO 8601 duration '{s}': cannot mix 'W' with other date units"
            )));
        }
        // Weeks (`P1W`) — natural unit for meteorological archives.
        if let Some(stripped) = date_part.strip_suffix('W') {
            let weeks: u64 = stripped.parse().map_err(|_| {
                DataServerError::Config(format!("Invalid weeks in ISO 8601 duration '{s}'"))
            })?;
            total_seconds = add_component(total_seconds, weeks, 7 * 86_400, s)?;
        } else {
            let stripped = date_part.strip_suffix('D').ok_or_else(|| {
                DataServerError::Config(format!(
                    "Invalid date component in ISO 8601 duration '{s}': supported units are 'D' \
                     (days) and 'W' (weeks)"
                ))
            })?;
            let days: u64 = stripped.parse().map_err(|_| {
                DataServerError::Config(format!("Invalid days in ISO 8601 duration '{s}'"))
            })?;
            total_seconds = add_component(total_seconds, days, 86_400, s)?;
        }
    }

    // `PnDT` with no time components is not valid ISO 8601 — the `T` separator
    // must be followed by at least one of H/M/S. Reject explicitly so config
    // typos surface at load rather than silently parsing as `PnD`.
    if rest.contains('T') && time_part.is_empty() {
        return Err(DataServerError::Config(format!(
            "Invalid ISO 8601 duration '{s}': 'T' separator present but no time components follow"
        )));
    }

    if !time_part.is_empty() {
        let mut remaining = time_part;
        if let Some(pos) = remaining.find('H') {
            let v: u64 = remaining[..pos].parse().map_err(|_| {
                DataServerError::Config(format!("Invalid hours in ISO 8601 duration '{s}'"))
            })?;
            total_seconds = add_component(total_seconds, v, 3600, s)?;
            remaining = &remaining[pos + 1..];
        }
        if let Some(pos) = remaining.find('M') {
            let v: u64 = remaining[..pos].parse().map_err(|_| {
                DataServerError::Config(format!("Invalid minutes in ISO 8601 duration '{s}'"))
            })?;
            total_seconds = add_component(total_seconds, v, 60, s)?;
            remaining = &remaining[pos + 1..];
        }
        if let Some(pos) = remaining.find('S') {
            let v: u64 = remaining[..pos].parse().map_err(|_| {
                DataServerError::Config(format!("Invalid seconds in ISO 8601 duration '{s}'"))
            })?;
            total_seconds = add_component(total_seconds, v, 1, s)?;
            remaining = &remaining[pos + 1..];
        }
        // Anything left in `remaining` is unparsed — a trailing number with
        // no unit (`PT12H30` for `PT12H30M`) would otherwise be silently
        // dropped, returning a shorter window than the operator intended.
        if !remaining.is_empty() {
            return Err(DataServerError::Config(format!(
                "Invalid ISO 8601 duration '{s}': trailing characters '{remaining}' after time \
                 components"
            )));
        }
    }

    if total_seconds <= 0 {
        return Err(DataServerError::Config(format!(
            "Invalid ISO 8601 duration '{s}': zero or negative duration"
        )));
    }

    Duration::try_seconds(total_seconds).ok_or_else(|| too_long(s))
}

/// `total + value × unit_seconds`, or the "too long" error when that leaves
/// the `i64` range (`Duration::try_seconds` then bounds the result).
fn add_component(
    total: i64,
    value: u64,
    unit_seconds: i64,
    s: &str,
) -> Result<i64, DataServerError> {
    i64::try_from(value)
        .ok()
        .and_then(|v| v.checked_mul(unit_seconds))
        .and_then(|seconds| total.checked_add(seconds))
        .ok_or_else(|| too_long(s))
}

fn too_long(s: &str) -> DataServerError {
    DataServerError::Config(format!(
        "Invalid ISO 8601 duration '{s}': too long to represent"
    ))
}

/// Format a strictly-positive whole-second duration as a canonical ISO 8601
/// string (`300` → `"PT5M"`, `3600` → `"PT1H"`, `86400` → `"P1D"`,
/// `5400` → `"PT1H30M"`, `90000` → `"P1DT1H"`). Returns `None` for zero or
/// negative input. Used to advertise the temporal grid resolution in OGC API
/// Common Part 2 `extent.temporal.grid.resolution`.
pub fn format_iso8601_duration(seconds: i64) -> Option<String> {
    if seconds <= 0 {
        return None;
    }

    let days = seconds / 86_400;
    let mut rem = seconds % 86_400;
    let hours = rem / 3600;
    rem %= 3600;
    let minutes = rem / 60;
    let secs = rem % 60;

    let mut out = String::from("P");
    if days > 0 {
        out.push_str(&format!("{days}D"));
    }
    if hours > 0 || minutes > 0 || secs > 0 {
        out.push('T');
        if hours > 0 {
            out.push_str(&format!("{hours}H"));
        }
        if minutes > 0 {
            out.push_str(&format!("{minutes}M"));
        }
        if secs > 0 {
            out.push_str(&format!("{secs}S"));
        }
    }
    Some(out)
}

/// OGC API Common Part 2 `extent.temporal.grid` descriptor.
///
/// Serialises (via `serde`, the only serialization dependency ds-core carries)
/// to `{ "cellsCount": N, "resolution": "<ISO 8601>", "firstCoordinate": "<rfc3339>" }`
/// for a regular series or
/// `{ "cellsCount": N, "coordinates": [<rfc3339>, …] }` for an irregular one.
/// Defined here — not in the API crates — so the Maps and Tiles
/// `extent.temporal.grid` builders share one definition and the JSON shape
/// can't drift between `/maps/...` and `/tiles/...`. The API crates turn it
/// into JSON with `serde_json::to_value` (ds-core never builds `serde_json::Value`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum TemporalGrid {
    Regular {
        #[serde(rename = "cellsCount")]
        cells_count: usize,
        resolution: String,
        #[serde(rename = "firstCoordinate")]
        first_coordinate: String,
    },
    Irregular {
        #[serde(rename = "cellsCount")]
        cells_count: usize,
        coordinates: Vec<String>,
    },
}

/// Build the [`TemporalGrid`] descriptor for an ascending timestamp series: a
/// single resolution when the step is regular (see [`regular_step_duration`]),
/// else the full coordinates list. Returns `None` for fewer than two
/// timestamps.
pub fn temporal_grid(times: &[DateTime<Utc>]) -> Option<TemporalGrid> {
    if times.len() < 2 {
        return None;
    }
    let cells_count = times.len();
    if let Some(resolution) = regular_step_duration(times) {
        return Some(TemporalGrid::Regular {
            cells_count,
            resolution,
            first_coordinate: times[0].to_rfc3339(),
        });
    }
    let coordinates = times.iter().map(|t| t.to_rfc3339()).collect();
    Some(TemporalGrid::Irregular {
        cells_count,
        coordinates,
    })
}

/// Detect a regular sampling step across `times` (assumed ascending) and
/// return it as a canonical ISO 8601 duration. Returns `None` when there are
/// fewer than two timestamps or the gaps vary by more than 2 seconds (an
/// irregular series). The reported step is the rounded mean gap, so ±1 s
/// jitter on any single interval doesn't shift it or flip a regular series to
/// irregular. Shared by the Maps and Tiles `extent.temporal.grid` builders.
///
/// Caveat: the 2-second spread tolerance is absolute, sized for ±1 s clock
/// jitter on the minute-and-coarser cadences every current engine produces.
/// A truly alternating sub-minute series (e.g. gaps `[1, 3, 1, 3]`, spread 2)
/// would be reported as "regular PT2S". If a sub-minute engine is ever added,
/// revisit this threshold (e.g. make it relative to the mean step).
pub fn regular_step_duration(times: &[DateTime<Utc>]) -> Option<String> {
    if times.len() < 2 {
        return None;
    }
    let gaps: Vec<i64> = times
        .windows(2)
        .map(|w| (w[1] - w[0]).num_seconds())
        .collect();
    let min = *gaps.iter().min()?;
    let max = *gaps.iter().max()?;
    if min <= 0 || max - min > 2 {
        return None;
    }
    let count = gaps.len() as i64;
    let avg = (gaps.iter().sum::<i64>() + count / 2) / count;
    format_iso8601_duration(avg)
}

/// Parses an OGC datetime interval string like "2024-01-01T00:00:00Z/2024-01-01T06:00:00Z"
/// or a single instant "2024-01-01T00:00:00Z" (treated as a zero-width interval).
/// Also supports open intervals, in the forms [`parse_interval_bounds`] takes
/// (e.g., "../2024-01-01T06:00:00Z"); an open side is `MIN_UTC` / `MAX_UTC`.
pub fn parse_datetime_interval(
    input: &str,
) -> Result<(DateTime<Utc>, DateTime<Utc>), DataServerError> {
    if let Some((start_str, end_str)) = input.split_once('/') {
        let (start, end) = parse_interval_bounds(start_str, end_str)?;
        Ok((
            start.unwrap_or(DateTime::<Utc>::MIN_UTC),
            end.unwrap_or(DateTime::<Utc>::MAX_UTC),
        ))
    } else {
        let instant = parse_single(input)?;
        Ok((instant, instant))
    }
}

/// An interval's `(start, end)`, `None` for an open side.
pub type OpenInterval = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// The bounds of an interval written `start/end`.
///
/// An open side is `..`, or empty beside a date-time: OGC API - Features
/// Part 1 (`/req/core/fc-time-definition`) and EDR write a half-bounded
/// interval `[".."] "/" date-time` or `date-time "/" [".."]`. The grammar has
/// no interval without a date-time, so an empty side beside another open one
/// (`/`, `../`, `/..`) is an error; `../..` is accepted as a leniency.
pub fn parse_interval_bounds(start: &str, end: &str) -> Result<OpenInterval, DataServerError> {
    let bound = |side: &str, other: &str| {
        if side == ".." || (side.is_empty() && !matches!(other, "" | "..")) {
            Ok(None)
        } else {
            parse_single(side).map(Some)
        }
    };
    Ok((bound(start, end)?, bound(end, start)?))
}

fn parse_single(s: &str) -> Result<DateTime<Utc>, DataServerError> {
    s.parse::<DateTime<Utc>>()
        .map_err(|e| DataServerError::InvalidDatetime(format!("{s}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_interval() {
        let (start, end) =
            parse_datetime_interval("2024-01-01T00:00:00Z/2024-01-01T06:00:00Z").unwrap();
        assert_eq!(start.to_rfc3339(), "2024-01-01T00:00:00+00:00");
        assert_eq!(end.to_rfc3339(), "2024-01-01T06:00:00+00:00");
    }

    #[test]
    fn test_parse_instant() {
        let (start, end) = parse_datetime_interval("2024-01-01T03:00:00Z").unwrap();
        assert_eq!(start, end);
    }

    #[test]
    fn test_parse_open_start() {
        let (start, end) = parse_datetime_interval("../2024-01-01T06:00:00Z").unwrap();
        assert_eq!(start, DateTime::<Utc>::MIN_UTC);
        assert_eq!(end.to_rfc3339(), "2024-01-01T06:00:00+00:00");
    }

    /// A half-bounded interval's open side is `..` or empty, alike; no other
    /// form with an empty side is an interval.
    #[test]
    fn an_empty_side_beside_a_date_time_is_open() {
        const T: &str = "2024-01-01T06:00:00Z";
        let t: DateTime<Utc> = T.parse().unwrap();
        let (min, max) = (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
        for open in [format!("../{T}"), format!("/{T}")] {
            assert_eq!(parse_datetime_interval(&open).unwrap(), (min, t), "{open}");
        }
        for open in [format!("{T}/.."), format!("{T}/")] {
            assert_eq!(parse_datetime_interval(&open).unwrap(), (t, max), "{open}");
        }
        assert_eq!(parse_datetime_interval("../..").unwrap(), (min, max));
        for bad in ["", "/", "../", "/..", " /", "//"] {
            assert!(parse_datetime_interval(bad).is_err(), "{bad:?}");
        }
        for bad in [format!("{T}//"), format!("//{T}"), format!("/{T}/")] {
            assert!(parse_datetime_interval(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn iso8601_duration_basic() {
        assert_eq!(
            parse_iso8601_duration("PT12H").unwrap(),
            Duration::seconds(12 * 3600)
        );
        assert_eq!(
            parse_iso8601_duration("P1D").unwrap(),
            Duration::seconds(86_400)
        );
        assert_eq!(
            parse_iso8601_duration("P1DT6H").unwrap(),
            Duration::seconds(86_400 + 6 * 3600)
        );
        assert_eq!(
            parse_iso8601_duration("PT30M").unwrap(),
            Duration::seconds(1800)
        );
    }

    #[test]
    fn iso8601_duration_rejects_bad_input() {
        assert!(parse_iso8601_duration("").is_err());
        assert!(parse_iso8601_duration("12H").is_err());
        assert!(parse_iso8601_duration("PT0H").is_err());
        assert!(parse_iso8601_duration("P0D").is_err());
        assert!(parse_iso8601_duration("-PT2H").is_err());
        // Empty T segment is technically invalid; surface the typo.
        assert!(parse_iso8601_duration("P1DT").is_err());
        assert!(parse_iso8601_duration("PT").is_err());
    }

    #[test]
    fn iso8601_duration_rejects_signed_components() {
        // Pre-fix, `P1DT-2H` parsed as 22h because `i64::parse("-2")` succeeds
        // and `86400 - 7200 > 0` passed the zero-check. A config typo would
        // produce a window of surprising length, not an error.
        assert!(parse_iso8601_duration("P1DT-2H").is_err());
        assert!(parse_iso8601_duration("P-1DT2H").is_err());
        assert!(parse_iso8601_duration("PT2H-30M").is_err());
        assert!(parse_iso8601_duration("PT+2H").is_err());
    }

    #[test]
    fn iso8601_duration_supports_weeks() {
        assert_eq!(
            parse_iso8601_duration("P1W").unwrap(),
            Duration::seconds(7 * 86_400)
        );
        assert_eq!(
            parse_iso8601_duration("P2W").unwrap(),
            Duration::seconds(14 * 86_400)
        );
        // `P1W2D` mixes weeks with other date units — surface a message that
        // names the actual problem, not "Invalid days" (which is what we
        // got before the explicit guard; an operator reading logs would have
        // started staring at the days value, not the structure).
        let err = parse_iso8601_duration("P1W2D").unwrap_err().to_string();
        assert!(
            err.contains("cannot mix 'W'"),
            "Expected 'cannot mix W' message, got: {err}"
        );
    }

    /// Years and months are named, not reported as "Invalid days" (#933).
    #[test]
    fn iso8601_duration_rejects_calendar_years_and_months() {
        for s in ["P1M", "P1Y", "P1Y2M3D", "P2MT6H"] {
            let err = parse_iso8601_duration(s).unwrap_err().to_string();
            assert!(err.contains("years ('Y') and months ('M')"), "{s}: {err}");
        }
        // `M` after `T` is minutes.
        assert_eq!(
            parse_iso8601_duration("P1DT1M").unwrap(),
            Duration::seconds(86_400 + 60)
        );
    }

    /// Request input reaches this parser since EDR's repeating `datetime`
    /// (#933): a huge component is an error, never an overflow panic in a
    /// debug build, a wrapped value in a release one, or the
    /// `Duration::seconds` out-of-range panic.
    #[test]
    fn iso8601_duration_too_long_is_an_error_not_a_panic() {
        for s in [
            "P9999999999999999999D",               // u64, past i64
            "P999999999999999D",                   // × 86 400 past i64
            "P200000000000W",                      // × 604 800 past i64
            "PT9223372036854775807S",              // i64::MAX s, past `Duration`
            "PT9300000000000000S",                 // past `Duration`, inside i64
            "P100000000000000DT1000000000000000H", // each fits, the sum overflows
        ] {
            let err = parse_iso8601_duration(s).unwrap_err().to_string();
            assert!(err.contains("too long"), "{s}: {err}");
        }
        // Past `u64`, the component is not a number at all.
        assert!(parse_iso8601_duration("P99999999999999999999D").is_err());
        // The largest whole-second `Duration` still parses.
        let max = i64::MAX / 1000;
        assert_eq!(
            parse_iso8601_duration(&format!("PT{max}S")).unwrap(),
            Duration::seconds(max)
        );
    }

    #[test]
    fn format_iso8601_duration_canonical_forms() {
        assert_eq!(format_iso8601_duration(300).as_deref(), Some("PT5M"));
        assert_eq!(format_iso8601_duration(3600).as_deref(), Some("PT1H"));
        assert_eq!(format_iso8601_duration(86_400).as_deref(), Some("P1D"));
        assert_eq!(format_iso8601_duration(5400).as_deref(), Some("PT1H30M"));
        assert_eq!(format_iso8601_duration(90).as_deref(), Some("PT1M30S"));
        assert_eq!(format_iso8601_duration(90_000).as_deref(), Some("P1DT1H"));
        assert_eq!(format_iso8601_duration(45).as_deref(), Some("PT45S"));
    }

    #[test]
    fn format_iso8601_duration_rejects_non_positive() {
        assert_eq!(format_iso8601_duration(0), None);
        assert_eq!(format_iso8601_duration(-300), None);
    }

    #[test]
    fn regular_step_duration_detects_regular_series() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        // Exactly regular.
        let times = [
            t("2024-01-01T00:00:00Z"),
            t("2024-01-01T00:05:00Z"),
            t("2024-01-01T00:10:00Z"),
        ];
        assert_eq!(regular_step_duration(&times).as_deref(), Some("PT5M"));
        // ±1 s jitter on the first interval is still regular -> mean PT1H.
        let jittered = [
            t("2024-01-01T00:00:00Z"),
            t("2024-01-01T00:59:59Z"),
            t("2024-01-01T02:00:00Z"),
            t("2024-01-01T03:00:00Z"),
        ];
        assert_eq!(regular_step_duration(&jittered).as_deref(), Some("PT1H"));
    }

    #[test]
    fn temporal_grid_picks_regular_or_irregular_variant() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(temporal_grid(&[]), None);
        let regular = [t("2024-01-01T00:00:00Z"), t("2024-01-01T00:05:00Z")];
        assert_eq!(
            temporal_grid(&regular),
            Some(TemporalGrid::Regular {
                cells_count: 2,
                resolution: "PT5M".to_string(),
                first_coordinate: "2024-01-01T00:00:00+00:00".to_string(),
            })
        );
        let irregular = [
            t("2024-01-01T00:00:00Z"),
            t("2024-01-01T01:00:00Z"),
            t("2024-01-01T03:00:00Z"),
        ];
        assert_eq!(
            temporal_grid(&irregular),
            Some(TemporalGrid::Irregular {
                cells_count: 3,
                coordinates: vec![
                    "2024-01-01T00:00:00+00:00".to_string(),
                    "2024-01-01T01:00:00+00:00".to_string(),
                    "2024-01-01T03:00:00+00:00".to_string(),
                ]
            })
        );
    }

    #[test]
    fn regular_step_duration_rejects_irregular_and_short() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(regular_step_duration(&[]), None);
        assert_eq!(regular_step_duration(&[t("2024-01-01T00:00:00Z")]), None);
        // 1 h then 2 h -> irregular.
        let irregular = [
            t("2024-01-01T00:00:00Z"),
            t("2024-01-01T01:00:00Z"),
            t("2024-01-01T03:00:00Z"),
        ];
        assert_eq!(regular_step_duration(&irregular), None);
    }

    #[test]
    fn format_iso8601_duration_roundtrips_through_parser() {
        for secs in [60_i64, 300, 900, 3600, 10_800, 86_400, 90_000] {
            let formatted = format_iso8601_duration(secs).unwrap();
            assert_eq!(
                parse_iso8601_duration(&formatted).unwrap(),
                Duration::seconds(secs),
                "roundtrip failed for {secs}s -> {formatted}"
            );
        }
    }

    #[test]
    fn iso8601_duration_rejects_trailing_digits_without_unit() {
        // Without the trailing-content check, `PT12H30` (operator typo for
        // `PT12H30M`) silently parsed as 12h, dropping the 30. The
        // surrounding behaviour — start with PT, end with a unit suffix —
        // would otherwise hide the typo.
        assert!(parse_iso8601_duration("PT12H30").is_err());
        assert!(parse_iso8601_duration("PT30M5").is_err());
        assert!(parse_iso8601_duration("PT1H2M3").is_err());
        // The valid forms are still accepted.
        assert_eq!(
            parse_iso8601_duration("PT12H30M").unwrap(),
            Duration::seconds(12 * 3600 + 30 * 60)
        );
        assert_eq!(
            parse_iso8601_duration("PT1H2M3S").unwrap(),
            Duration::seconds(3600 + 120 + 3)
        );
    }
}
