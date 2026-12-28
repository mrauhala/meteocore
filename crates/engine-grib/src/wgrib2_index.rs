//! Parser for NOAA wgrib2-style GRIB2 index files (.idx).
//!
//! Format: colon-separated text, one message per line:
//!   record_num:byte_offset:d=YYYYMMDDHH:PARAM:level_descriptor:time_descriptor:
//!
//! Unlike ECMWF JSON indexes, wgrib2 indexes:
//!   - cover a single forecast step per file
//!   - carry only offsets (lengths must be computed from the next offset, or
//!     from a HEAD request for the last record)
//!   - use text level descriptors and time descriptors that require parsing

#![allow(dead_code)]

use std::borrow::Cow;

use chrono::{DateTime, TimeZone, Utc};

use crate::catalog::MAX_MESSAGE_LEN;
use crate::step::Step;

/// Forecast statistic and its source window after reference time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepKind {
    /// Instantaneous forecast at `nominal_step`.
    Instant,
    Accumulation {
        start: Step,
        end: Step,
    },
    Average {
        start: Step,
        end: Step,
    },
    /// Maximum over the window [start, end]; we coerce to nominal_step = end.
    MaxOverWindow {
        start: Step,
        end: Step,
    },
    /// Minimum over the window; we coerce to nominal_step = end.
    MinOverWindow {
        start: Step,
        end: Step,
    },
}

impl StepKind {
    /// Stable identifiers distinguish aggregates of different duration and
    /// statistic at the same valid time. Existing max/min names stay compatible.
    /// A window of whole hours is named in hours (`APCP_acc_6h`), any other
    /// in minutes (`APCP_acc_15min`).
    pub fn parameter_name(self, name: &str) -> String {
        // `6h`, `15min`.
        let length = |start, end: Step| end.since(start).to_string().replace(' ', "");
        match self {
            Self::Accumulation { start, end } => format!("{name}_acc_{}", length(start, end)),
            Self::Average { start, end } => format!("{name}_avg_{}", length(start, end)),
            _ => name.to_owned(),
        }
    }

    pub fn qualifier(self) -> Option<String> {
        match self {
            Self::Accumulation { start, end } => Some(format!("{} accumulation", end.since(start))),
            Self::Average { start, end } => Some(format!("{} average", end.since(start))),
            _ => None,
        }
    }
}

/// One parsed message. Length is `None` for the last record in a file
/// (resolved later by the engine from the data file size).
#[derive(Debug, Clone)]
pub struct ParsedMessage {
    pub short_name: String,
    pub levtype: Cow<'static, str>,
    pub level: Option<u32>,
    pub offset: u64,
    pub length: Option<u64>,
    pub step_kind: StepKind,
    pub nominal_step: Step,
}

/// Result of parsing a wgrib2 index file.
#[derive(Debug, Clone)]
pub struct WgribIndexResult {
    pub reference_time: DateTime<Utc>,
    pub messages: Vec<ParsedMessage>,
}

/// Canonical level type after mapping wgrib2 text descriptors.
///
/// Returns `(canonical_levtype, Option<level_value>)` or `None` if the
/// descriptor is not recognised.
///
/// The texts are those of wgrib2's `level1` and `level2` (its `src/Level.c`),
/// with NCEP's local surfaces.
pub fn level_desc_to_canonical(desc: &str) -> Option<(Cow<'static, str>, Option<u32>)> {
    let lower = desc.trim().to_ascii_lowercase();

    // These are distinct fixed surfaces/layers, not aliases for the ground.
    // Keep their identities even though they share the no-axis collection.
    match lower.as_str() {
        "surface" => return Some(("sfc".into(), None)),
        "mean sea level" => return Some(("msl".into(), None)),
        "entire atmosphere" => return Some(("atmosphere".into(), None)),
        "entire atmosphere (considered as a single layer)" => {
            return Some(("atmosphere_layer".into(), None))
        }
        "tropopause" => return Some(("tropopause".into(), None)),
        "max wind" => return Some(("max_wind".into(), None)),
        "convective cloud bottom level" => return Some(("convective_cloud_bottom".into(), None)),
        "convective cloud top level" => return Some(("convective_cloud_top".into(), None)),
        "convective cloud layer" => return Some(("convective_cloud".into(), None)),
        "planetary boundary layer" => return Some(("pbl".into(), None)),
        "cloud ceiling" => return Some(("cloud_ceiling".into(), None)),
        "0c isotherm" => return Some(("zero_isotherm".into(), None)),
        "highest tropospheric freezing level" => return Some(("highest_freezing".into(), None)),
        "cloud base" => return Some(("cloud_base".into(), None)),
        "cloud top" => return Some(("cloud_top".into(), None)),
        "level of adiabatic condensation from sfc" => {
            return Some(("adiabatic_condensation".into(), None))
        }
        "top of atmosphere" => return Some(("top_of_atmosphere".into(), None)),
        "level of free convection" => return Some(("free_convection".into(), None)),
        "boundary layer cloud layer" => return Some(("boundary_layer_cloud".into(), None)),
        "low cloud bottom level" => return Some(("low_cloud_bottom".into(), None)),
        "low cloud top level" => return Some(("low_cloud_top".into(), None)),
        "low cloud layer" => return Some(("low_cloud".into(), None)),
        "middle cloud bottom level" => return Some(("middle_cloud_bottom".into(), None)),
        "middle cloud top level" => return Some(("middle_cloud_top".into(), None)),
        "middle cloud layer" => return Some(("middle_cloud".into(), None)),
        "high cloud bottom level" => return Some(("high_cloud_bottom".into(), None)),
        "high cloud top level" => return Some(("high_cloud_top".into(), None)),
        "high cloud layer" => return Some(("high_cloud".into(), None)),
        "equilibrium level" => return Some(("equilibrium".into(), None)),
        _ => {}
    }

    // Try patterns with a numeric prefix.
    // "{N} m above ground"
    if let Some(rest) = lower.strip_suffix(" m above ground") {
        if let Some(n) = parse_nonneg_float_to_u32(rest) {
            return Some(("hag".into(), Some(n)));
        }
        return None;
    }

    // "{N} mb"
    if let Some(rest) = lower.strip_suffix(" mb") {
        if let Some(n) = parse_nonneg_float_to_u32(rest) {
            return Some(("pl".into(), Some(n)));
        }
        return None;
    }

    // "{N} hybrid level"
    if let Some(rest) = lower.strip_suffix(" hybrid level") {
        if let Some(n) = parse_nonneg_float_to_u32(rest) {
            return Some(("ml".into(), Some(n)));
        }
        return None;
    }

    // "{N} sigma level"
    if let Some(rest) = lower.strip_suffix(" sigma level") {
        if let Some(n) = parse_nonneg_float_to_u32(rest) {
            return Some(("ml".into(), Some(n)));
        }
        return None;
    }

    // "{N} K isentropic level": surface type 107, a potential temperature.
    if let Some(rest) = lower.strip_suffix(" k isentropic level") {
        return Some(("iso".into(), Some(parse_nonneg_float_to_u32(rest)?)));
    }

    // "{N} K level": surface type 20, the height where the air has that
    // temperature, such as HRRR's reflectivity at 263 K. A layer between two
    // ("261 K level - 256 K level") does not parse as a number.
    if let Some(rest) = lower.strip_suffix(" k level") {
        return Some(("isothermal".into(), Some(parse_nonneg_float_to_u32(rest)?)));
    }

    // Soil layers need both exact boundaries in their identity. The numeric
    // level remains the coarse lower-depth ordering hint used by the legacy
    // view; it is not a soil axis (soil is excluded from level collections).
    if let Some(rest) = lower.strip_suffix(" m below ground") {
        let (top, bottom) = rest.split_once('-')?;
        let top: f64 = top.trim().parse().ok()?;
        let bottom: f64 = bottom.trim().parse().ok()?;
        if !top.is_finite()
            || !bottom.is_finite()
            || top < 0.0
            || bottom <= top
            || top > u32::MAX as f64
        {
            return None;
        }
        return Some((format!("sol:{top}-{bottom}").into(), Some(top as u32)));
    }

    None
}

/// Parse a non-negative float and round to u32. Returns None if the value
/// is fractional in a way that loses precision unacceptably, or cannot be
/// parsed, or is negative.
fn parse_nonneg_float_to_u32(s: &str) -> Option<u32> {
    let s = s.trim();
    // Integer fast path.
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    // Float path: accept decimals that are effectively integers (e.g. "2.0").
    let f: f64 = s.parse().ok()?;
    if !f.is_finite() || f < 0.0 || f > u32::MAX as f64 {
        return None;
    }
    let rounded = f.round();
    if (f - rounded).abs() < 1e-6 {
        return Some(rounded as u32);
    }
    // Fractional value that does not round cleanly: skip this record.
    None
}

/// Parse a "d=YYYYMMDDHH" reference-time token.
pub fn parse_wgrib2_ref_time(token: &str) -> Option<DateTime<Utc>> {
    let digits = token.strip_prefix("d=")?;
    if digits.len() != 10 {
        return None;
    }
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i32 = digits[0..4].parse().ok()?;
    let month: u32 = digits[4..6].parse().ok()?;
    let day: u32 = digits[6..8].parse().ok()?;
    let hour: u32 = digits[8..10].parse().ok()?;

    Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).single()
}

/// Parse a wgrib2 time descriptor.
///
/// Returns `Some((nominal_step, StepKind))` for instantaneous and
/// supported windowed statistics; `None` for unsupported descriptors.
///
/// wgrib2 (`print_ftime2` in its `src/Ftime2.c`) prints an instantaneous
/// forecast in the unit the message encodes, `24 hour fcst` or, encoded in
/// days, `1 day fcst`. A window it reduces to days when its start and its
/// length are both whole days, whatever the message encodes: GFS prints
/// `0-6 hour acc fcst` at f006, `0-30 hour acc fcst` at f030 and `0-1 day
/// acc fcst` at f024. Sub-hourly output is in minutes, `15 min fcst` and
/// `45-60 min acc fcst` (HRRR `wrfsubhf`, which prints whole hours so too:
/// `60 min fcst`). Seconds, months, years and longer units, and a start and
/// a length in different units (`1 day-(1 day+6 hour)`), are refused: a
/// month has no fixed length.
pub fn parse_wgrib2_step(desc: &str) -> Option<(Step, StepKind)> {
    let lower = desc.trim().to_ascii_lowercase();

    if lower == "anl" {
        return Some((Step::ZERO, StepKind::Instant));
    }

    for unit in ["hour", "day", "min"] {
        let step = |n: &str| {
            let n: u32 = n.trim().parse().ok()?;
            match unit {
                "hour" => Some(Step::hours(n)),
                "day" => n.checked_mul(24).map(Step::hours),
                _ => Some(Step::minutes(n)),
            }
        };
        // What precedes "{unit} {statistic} fcst", so that "min" as a
        // statistic is never taken for minutes.
        let window = |statistic: &str| {
            let rest = lower.strip_suffix(" fcst")?.strip_suffix(statistic)?;
            let (start, end) = rest.trim_end().strip_suffix(unit)?.split_once('-')?;
            Some((step(start)?, step(end)?))
        };
        // A window of no length, as HRRR's analysis prints for its maxima
        // (`0-0 day max fcst`), aggregated nothing.
        let not_empty = |&(start, end): &(Step, Step)| start < end;

        if let Some((start, end)) = window(" acc").filter(not_empty) {
            return Some((end, StepKind::Accumulation { start, end }));
        }
        if let Some((start, end)) = window(" ave").filter(not_empty) {
            return Some((end, StepKind::Average { start, end }));
        }
        // The extrema of an hour window are taken as printed.
        let extremum = |w: &(Step, Step)| unit == "hour" || not_empty(w);
        if let Some((start, end)) = window(" max").filter(extremum) {
            return Some((end, StepKind::MaxOverWindow { start, end }));
        }
        if let Some((start, end)) = window(" min").filter(extremum) {
            return Some((end, StepKind::MinOverWindow { start, end }));
        }

        // "{N} hour fcst", "{N} day fcst", "{N} min fcst"
        if let Some(n) = lower
            .strip_suffix(" fcst")
            .and_then(|rest| rest.strip_suffix(unit)?.strip_suffix(' '))
        {
            return Some((step(n)?, StepKind::Instant));
        }
    }

    None
}

/// Parse the contents of a wgrib2 `.idx` file.
///
/// Returns `None` if the input is empty, if no messages could be parsed, or
/// if the reference times across records are inconsistent.
///
/// On success, messages are sorted by ascending byte offset, and each has a
/// concrete length running to the next record's offset, skipped records
/// included; only a message at the index's last offset has none.
pub fn parse_wgrib2(content: &str) -> Option<WgribIndexResult> {
    read_wgrib2(content).ok()
}

/// [`parse_wgrib2`], with why a file is refused. What is left out of a file
/// is logged only when it is not: the reason says it then.
pub(crate) fn read_wgrib2(content: &str) -> Result<WgribIndexResult, String> {
    let mut reference_time: Option<DateTime<Utc>> = None;
    let mut records: Vec<(u32, ParsedMessage)> = Vec::new();
    // Where every record starts, kept or skipped: a message ends where the
    // next record in the file starts. Measured to the next KEPT record, a
    // message followed by skipped ones spans them too: GFS GUST:surface,
    // followed by the fractional-mb levels, became 65 MB instead of 0.6 MB.
    let mut starts: Vec<u64> = Vec::new();
    // Records skipped for a step past Step::MAX, with the first's time
    // descriptor: one warning per file, not one per record.
    let mut implausible: Option<(usize, &str)> = None;

    for (line_no, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        // Split into at most 6 fields. After 5 colon splits, the 6th
        // (last) field absorbs any remaining colons, so a time descriptor
        // that itself contains colons is preserved intact. Lines with a
        // trailing colon leave that colon on parts[5]; we strip it below.
        let parts: Vec<&str> = line.splitn(6, ':').collect();
        if parts.len() < 6 {
            tracing::debug!(
                "wgrib2_index: skipping malformed line {} (got {} fields): {}",
                line_no + 1,
                parts.len(),
                line
            );
            continue;
        }

        let record_num_str = parts[0].trim();
        let offset_str = parts[1].trim();
        let ref_time_token = parts[2].trim();
        let param_short_name = parts[3].trim();
        let level_desc = parts[4].trim();
        // The last field may carry the terminating ":" from the line. Trim
        // trailing colons (but not internal ones — see splitn above).
        let time_desc = parts[5].trim_end_matches(':').trim();

        let record_num: u32 = match record_num_str.parse() {
            Ok(n) => n,
            Err(_) => {
                tracing::debug!(
                    "wgrib2_index: skipping line {}: bad record number {:?}",
                    line_no + 1,
                    record_num_str
                );
                continue;
            }
        };

        let byte_offset: u64 = match offset_str.parse() {
            Ok(n) => n,
            Err(_) => {
                tracing::debug!(
                    "wgrib2_index: skipping line {}: bad byte offset {:?}",
                    line_no + 1,
                    offset_str
                );
                continue;
            }
        };
        starts.push(byte_offset);

        let parsed_ref = match parse_wgrib2_ref_time(ref_time_token) {
            Some(t) => t,
            None => {
                tracing::debug!(
                    "wgrib2_index: skipping line {}: bad reference time {:?}",
                    line_no + 1,
                    ref_time_token
                );
                continue;
            }
        };

        match reference_time {
            None => reference_time = Some(parsed_ref),
            Some(existing) if existing != parsed_ref => {
                return Err(format!(
                    "its records are of several runs ({existing} and {parsed_ref})"
                ));
            }
            _ => {}
        }

        let (levtype, level) = match level_desc_to_canonical(level_desc) {
            Some(v) => v,
            None => {
                tracing::debug!(
                    "wgrib2_index: skipping line {}: unknown level descriptor {:?}",
                    line_no + 1,
                    level_desc
                );
                continue;
            }
        };

        let (nominal_step, step_kind) = match parse_wgrib2_step(time_desc) {
            Some(v) => v,
            None => {
                tracing::debug!(
                    "wgrib2_index: skipping line {}: unsupported time descriptor {:?}",
                    line_no + 1,
                    time_desc
                );
                continue;
            }
        };

        if nominal_step > Step::MAX {
            implausible.get_or_insert((0, time_desc)).0 += 1;
            continue;
        }

        records.push((
            record_num,
            ParsedMessage {
                short_name: param_short_name.to_string(),
                levtype,
                level,
                offset: byte_offset,
                length: None,
                step_kind,
                nominal_step,
            },
        ));
    }

    let Some(reference_time) = reference_time.filter(|_| !records.is_empty()) else {
        return Err(match implausible {
            Some((_, first)) => format!(
                "none of its records can be catalogued, one with a step past {}, longer than \
                 any forecast: {first:?}",
                Step::MAX
            ),
            None => "none of its lines is a record that can be catalogued".into(),
        });
    };

    // Sort by offset ascending. wgrib2 normally emits records in order, but
    // we do not rely on that.
    records.sort_by_key(|(_, m)| m.offset);

    // Deduplicate by offset: if two records share the same offset, keep the
    // first and warn, once per file.
    let mut repeated: Option<(usize, String)> = None;
    let mut deduped: Vec<(u32, ParsedMessage)> = Vec::with_capacity(records.len());
    for rec in records.into_iter() {
        if let Some(last) = deduped.last() {
            if last.1.offset == rec.1.offset {
                let first = || format!("{} of records {} and {}", rec.1.offset, last.0, rec.0);
                repeated.get_or_insert_with(|| (0, first())).0 += 1;
                continue;
            }
        }
        deduped.push(rec);
    }

    // Compute lengths from the next record's offset, skipped records
    // included.
    starts.sort_unstable();
    starts.dedup();
    for (_, message) in deduped.iter_mut() {
        let this_offset = message.offset;
        let next = starts.partition_point(|&start| start <= this_offset);
        let Some(&next_offset) = starts.get(next) else {
            // The index's last record: its length stays None and is
            // resolved later by the engine via a HEAD request on the data
            // file.
            continue;
        };
        let length = next_offset - this_offset;
        if length > MAX_MESSAGE_LEN {
            return Err(format!(
                "its message at offset {this_offset} is {length} bytes long, over the \
                 {MAX_MESSAGE_LEN}-byte limit"
            ));
        }
        message.length = Some(length);
    }

    let messages = deduped.into_iter().map(|(_, m)| m).collect();

    if let Some((count, first)) = implausible {
        tracing::warn!(
            "wgrib2_index: skipping {count} record(s) with a step past {}, longer than any \
             forecast, first {first:?}",
            Step::MAX
        );
    }
    if let Some((count, first)) = repeated {
        tracing::warn!(
            "wgrib2_index: skipping {count} record(s) at the byte offset of another, first {first}"
        );
    }

    Ok(WgribIndexResult {
        reference_time,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- Level descriptor tests ----------

    #[test]
    fn named_levels_have_distinct_identities() {
        let cases = [
            ("surface", "sfc"),
            ("mean sea level", "msl"),
            ("entire atmosphere", "atmosphere"),
            (
                "entire atmosphere (considered as a single layer)",
                "atmosphere_layer",
            ),
            ("tropopause", "tropopause"),
            ("max wind", "max_wind"),
            ("convective cloud bottom level", "convective_cloud_bottom"),
            ("convective cloud top level", "convective_cloud_top"),
            ("convective cloud layer", "convective_cloud"),
            ("planetary boundary layer", "pbl"),
            ("cloud ceiling", "cloud_ceiling"),
            ("0c isotherm", "zero_isotherm"),
            ("highest tropospheric freezing level", "highest_freezing"),
            ("cloud base", "cloud_base"),
            ("cloud top", "cloud_top"),
            (
                "level of adiabatic condensation from sfc",
                "adiabatic_condensation",
            ),
            ("top of atmosphere", "top_of_atmosphere"),
            ("level of free convection", "free_convection"),
            ("boundary layer cloud layer", "boundary_layer_cloud"),
            ("low cloud bottom level", "low_cloud_bottom"),
            ("low cloud top level", "low_cloud_top"),
            ("low cloud layer", "low_cloud"),
            ("middle cloud bottom level", "middle_cloud_bottom"),
            ("middle cloud top level", "middle_cloud_top"),
            ("middle cloud layer", "middle_cloud"),
            ("high cloud bottom level", "high_cloud_bottom"),
            ("high cloud top level", "high_cloud_top"),
            ("high cloud layer", "high_cloud"),
            ("equilibrium level", "equilibrium"),
        ];
        let mut identities = std::collections::HashSet::new();
        for (descriptor, expected) in cases {
            let mapped = level_desc_to_canonical(descriptor).unwrap();
            assert_eq!(mapped, (expected.into(), None));
            assert!(identities.insert(mapped), "collapsed {descriptor}");
        }
        assert_eq!(
            level_desc_to_canonical("  MEAN SEA LEVEL  "),
            Some(("msl".into(), None))
        );
    }

    #[test]
    fn level_height_above_ground() {
        assert_eq!(
            level_desc_to_canonical("2 m above ground"),
            Some(("hag".into(), Some(2)))
        );
        assert_eq!(
            level_desc_to_canonical("10 m above ground"),
            Some(("hag".into(), Some(10)))
        );
        assert_eq!(
            level_desc_to_canonical("80 m above ground"),
            Some(("hag".into(), Some(80)))
        );
        assert_eq!(
            level_desc_to_canonical("100 m above ground"),
            Some(("hag".into(), Some(100)))
        );
    }

    #[test]
    fn level_pressure_levels() {
        assert_eq!(
            level_desc_to_canonical("500 mb"),
            Some(("pl".into(), Some(500)))
        );
        assert_eq!(
            level_desc_to_canonical("850 mb"),
            Some(("pl".into(), Some(850)))
        );
    }

    #[test]
    fn level_model_levels() {
        assert_eq!(
            level_desc_to_canonical("1 hybrid level"),
            Some(("ml".into(), Some(1)))
        );
        assert_eq!(
            level_desc_to_canonical("20 hybrid level"),
            Some(("ml".into(), Some(20)))
        );
        assert_eq!(
            level_desc_to_canonical("5 sigma level"),
            Some(("ml".into(), Some(5)))
        );
    }

    #[test]
    fn soil_layer_boundaries_are_not_rounded_out_of_the_identity() {
        for (desc, identity, ordering) in [
            ("0-0.1 m below ground", "sol:0-0.1", 0),
            ("0.1-0.4 m below ground", "sol:0.1-0.4", 0),
            ("0-0.4 m below ground", "sol:0-0.4", 0),
            ("1-2 m below ground", "sol:1-2", 1),
            ("0.00-0.10 m below ground", "sol:0-0.1", 0),
        ] {
            assert_eq!(
                level_desc_to_canonical(desc),
                Some((identity.into(), Some(ordering)))
            );
        }
        for desc in ["NaN-1", "0-inf", "1-0", "1-1", "-1-2", "0-garbage"] {
            assert_eq!(
                level_desc_to_canonical(&format!("{desc} m below ground")),
                None
            );
        }
    }

    #[test]
    fn isentropic_and_isothermal_levels_are_told_apart() {
        for (desc, expected) in [
            ("315 K isentropic level", Some(("iso", 315))),
            ("263 K level", Some(("isothermal", 263))),
            ("263.5 K level", None),
            ("261 K level - 256 K level", None),
            ("300-320 K isentropic layer", None),
        ] {
            let expected = expected.map(|(levtype, level)| (levtype.into(), Some(level)));
            assert_eq!(level_desc_to_canonical(desc), expected, "{desc}");
        }
    }

    #[test]
    fn level_unknown() {
        assert_eq!(level_desc_to_canonical("gobbledygook"), None);
        assert_eq!(level_desc_to_canonical(""), None);
        assert_eq!(level_desc_to_canonical("500"), None);
    }

    // ---------- Reference time tests ----------

    #[test]
    fn ref_time_parses_hour_00() {
        let t = parse_wgrib2_ref_time("d=2026040800").unwrap();
        assert_eq!(t, Utc.with_ymd_and_hms(2026, 4, 8, 0, 0, 0).unwrap());
    }

    #[test]
    fn ref_time_parses_hour_12() {
        let t = parse_wgrib2_ref_time("d=2026040812").unwrap();
        assert_eq!(t, Utc.with_ymd_and_hms(2026, 4, 8, 12, 0, 0).unwrap());
    }

    #[test]
    fn ref_time_rejects_short() {
        assert!(parse_wgrib2_ref_time("d=20260408").is_none());
    }

    #[test]
    fn ref_time_rejects_missing_prefix() {
        assert!(parse_wgrib2_ref_time("20260408").is_none());
        assert!(parse_wgrib2_ref_time("2026040800").is_none());
    }

    #[test]
    fn ref_time_rejects_non_digits() {
        assert!(parse_wgrib2_ref_time("d=YYYYMMDDHH").is_none());
        assert!(parse_wgrib2_ref_time("d=20260408XX").is_none());
    }

    // ---------- Time descriptor tests ----------

    #[test]
    fn step_anl() {
        assert_eq!(
            parse_wgrib2_step("anl"),
            Some((Step::hours(0), StepKind::Instant))
        );
    }

    #[test]
    fn step_hour_fcst() {
        assert_eq!(
            parse_wgrib2_step("6 hour fcst"),
            Some((Step::hours(6), StepKind::Instant))
        );
        assert_eq!(
            parse_wgrib2_step("12 hour fcst"),
            Some((Step::hours(12), StepKind::Instant))
        );
        assert_eq!(
            parse_wgrib2_step("120 hour fcst"),
            Some((Step::hours(120), StepKind::Instant))
        );
    }

    #[test]
    fn step_min_fcst() {
        // 120 min -> 2 hours.
        assert_eq!(
            parse_wgrib2_step("120 min fcst"),
            Some((Step::hours(2), StepKind::Instant))
        );
        for minutes in [15, 30, 90] {
            assert_eq!(
                parse_wgrib2_step(&format!("{minutes} min fcst")),
                Some((Step::minutes(minutes), StepKind::Instant))
            );
        }
    }

    /// The windows of HRRR's sub-hourly files. `min` is minutes and, after
    /// a unit, the minimum.
    #[test]
    fn step_windows_in_minutes() {
        let (start, end) = (Step::minutes(15), Step::minutes(30));
        for (statistic, kind) in [
            ("acc", StepKind::Accumulation { start, end }),
            ("ave", StepKind::Average { start, end }),
            ("max", StepKind::MaxOverWindow { start, end }),
            ("min", StepKind::MinOverWindow { start, end }),
        ] {
            let parsed = parse_wgrib2_step(&format!("15-30 min {statistic} fcst"));
            assert_eq!(parsed, Some((end, kind)), "{statistic}");
        }
        let kind = StepKind::Accumulation { start, end };
        assert_eq!(kind.parameter_name("APCP"), "APCP_acc_15min");
        assert_eq!(kind.qualifier().unwrap(), "15 min accumulation");
        // A window of whole hours is the same whatever its unit.
        let hour = parse_wgrib2_step("60-120 min ave fcst");
        assert_eq!(hour, parse_wgrib2_step("1-2 hour ave fcst"));
        assert_eq!(hour.unwrap().1.parameter_name("DSWRF"), "DSWRF_avg_1h");
        assert_eq!(hour.unwrap().1.qualifier().unwrap(), "1 h average");
        for desc in [
            "0-0 min max fcst",
            "30-15 min acc fcst",
            "15-30 min fcst",
            "min fcst",
        ] {
            assert_eq!(parse_wgrib2_step(desc), None, "{desc}");
        }
    }

    #[test]
    fn step_max_window() {
        assert_eq!(
            parse_wgrib2_step("0-6 hour max fcst"),
            Some((
                Step::hours(6),
                StepKind::MaxOverWindow {
                    start: Step::hours(0),
                    end: Step::hours(6)
                }
            ))
        );
        assert_eq!(
            parse_wgrib2_step("6-12 hour max fcst"),
            Some((
                Step::hours(12),
                StepKind::MaxOverWindow {
                    start: Step::hours(6),
                    end: Step::hours(12)
                }
            ))
        );
    }

    #[test]
    fn step_min_window() {
        assert_eq!(
            parse_wgrib2_step("0-6 hour min fcst"),
            Some((
                Step::hours(6),
                StepKind::MinOverWindow {
                    start: Step::hours(0),
                    end: Step::hours(6)
                }
            ))
        );
    }

    #[test]
    fn step_acc_preserves_window() {
        assert_eq!(
            parse_wgrib2_step("0-6 hour acc fcst"),
            Some((
                Step::hours(6),
                StepKind::Accumulation {
                    start: Step::hours(0),
                    end: Step::hours(6)
                }
            ))
        );
        assert_eq!(
            parse_wgrib2_step("6-12 hour acc fcst"),
            Some((
                Step::hours(12),
                StepKind::Accumulation {
                    start: Step::hours(6),
                    end: Step::hours(12)
                }
            ))
        );
    }

    #[test]
    fn step_ave_preserves_window() {
        assert_eq!(
            parse_wgrib2_step("0-6 hour ave fcst"),
            Some((
                Step::hours(6),
                StepKind::Average {
                    start: Step::hours(0),
                    end: Step::hours(6)
                }
            ))
        );
    }

    #[test]
    fn step_unknown_dropped() {
        assert_eq!(parse_wgrib2_step(""), None);
        assert_eq!(parse_wgrib2_step("gibberish"), None);
        // Units of no whole number of minutes or no fixed length, the forms
        // wgrib2 prints for a start and a length in different units or for
        // several forecasts, and days that overflow the step in hours.
        for desc in [
            "1 month fcst",
            "0-1 month ave fcst",
            "0-1 year acc fcst",
            "0-30 sec acc fcst",
            "90 sec fcst",
            "1 day-(1 day+6 hour) acc fcst",
            "9@1 day max(0-1 day max fcst)++,missing=0",
            "0-1 day last-first fcst",
            "0-1.5 day acc fcst",
            "0-1 day fcst",
            "-1 day fcst",
            "day fcst",
            "4000000000 day fcst",
            "0-4000000000 day acc fcst",
        ] {
            assert_eq!(parse_wgrib2_step(desc), None, "{desc}");
        }
    }

    /// wgrib2 prints a window whose start and length are both whole days in
    /// days, such as GFS APCP at f024, f048 and on to f384.
    #[test]
    fn step_in_days_is_the_same_step_in_hours() {
        assert_eq!(
            parse_wgrib2_step("7 day fcst"),
            Some((Step::hours(168), StepKind::Instant))
        );
        for (days, hours) in [
            ("0-16 day acc fcst", "0-384 hour acc fcst"),
            ("1-2 day acc fcst", "24-48 hour acc fcst"),
            ("0-1 day ave fcst", "0-24 hour ave fcst"),
            ("0-1 day max fcst", "0-24 hour max fcst"),
            ("9-10 day min fcst", "216-240 hour min fcst"),
        ] {
            let parsed = parse_wgrib2_step(days);
            assert!(parsed.is_some(), "{days}");
            assert_eq!(parsed, parse_wgrib2_step(hours), "{days}");
        }
        let (step, kind) = parse_wgrib2_step("0-16 day acc fcst").unwrap();
        assert_eq!(step, Step::hours(384));
        assert_eq!(kind.parameter_name("APCP"), "APCP_acc_384h");
    }

    /// HRRR's analysis prints its maxima and averages over the empty window
    /// `0-0 day`: no hour was aggregated.
    #[test]
    fn empty_day_windows_are_dropped() {
        for desc in [
            "0-0 day max fcst",
            "0-0 day min fcst",
            "0-0 day acc fcst",
            "0-0 day ave fcst",
            "2-1 day max fcst",
        ] {
            assert_eq!(parse_wgrib2_step(desc), None, "{desc}");
        }
    }

    // ---------- Full-file happy-path tests ----------

    #[test]
    fn parses_three_record_happy_path() {
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
2:1000:d=2026040800:TMP:2 m above ground:6 hour fcst:
3:3000:d=2026040800:TMP:2 m above ground:12 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(
            result.reference_time,
            Utc.with_ymd_and_hms(2026, 4, 8, 0, 0, 0).unwrap()
        );
        assert_eq!(result.messages.len(), 3);

        assert_eq!(result.messages[0].offset, 0);
        assert_eq!(result.messages[0].length, Some(1000));
        assert_eq!(result.messages[0].nominal_step, Step::hours(0));
        assert_eq!(result.messages[0].step_kind, StepKind::Instant);
        assert_eq!(result.messages[0].levtype, "hag");
        assert_eq!(result.messages[0].level, Some(2));

        assert_eq!(result.messages[1].offset, 1000);
        assert_eq!(result.messages[1].length, Some(2000));
        assert_eq!(result.messages[1].nominal_step, Step::hours(6));

        assert_eq!(result.messages[2].offset, 3000);
        assert_eq!(result.messages[2].length, None);
        assert_eq!(result.messages[2].nominal_step, Step::hours(12));
    }

    #[test]
    fn parses_gfs_shaped_fixture() {
        let input = "\
1:0:d=2026040800:PRMSL:mean sea level:anl:
2:500:d=2026040800:TMP:2 m above ground:anl:
3:1500:d=2026040800:UGRD:10 m above ground:anl:
4:2500:d=2026040800:VGRD:10 m above ground:anl:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 4);

        assert_eq!(result.messages[0].short_name, "PRMSL");
        assert_eq!(result.messages[0].levtype, "msl");
        assert_eq!(result.messages[0].level, None);

        assert_eq!(result.messages[1].short_name, "TMP");
        assert_eq!(result.messages[1].levtype, "hag");
        assert_eq!(result.messages[1].level, Some(2));

        assert_eq!(result.messages[2].short_name, "UGRD");
        assert_eq!(result.messages[2].levtype, "hag");
        assert_eq!(result.messages[2].level, Some(10));

        assert_eq!(result.messages[3].short_name, "VGRD");
        assert_eq!(result.messages[3].levtype, "hag");
        assert_eq!(result.messages[3].level, Some(10));

        // Last record length stays None.
        assert_eq!(result.messages[3].length, None);
    }

    #[test]
    fn skipped_records_end_the_message_before_them() {
        // GFS pgrb2.0p25 f006 (testdata/gfs): GUST:surface is followed by the
        // fractional-mb levels, which the parser skips. GUST ends where the
        // next record starts, 0.6 MB on, not at the next record kept, 68 MB
        // on.
        let input = "\
13:5496266:d=2026040800:VRATE:planetary boundary layer:6 hour fcst:
14:5816976:d=2026040800:GUST:surface:6 hour fcst:
15:6442587:d=2026040800:HGT:0.01 mb:6 hour fcst:
16:7422488:d=2026040800:TMP:0.01 mb:6 hour fcst:
95:73634506:d=2026040800:HGT:1 mb:6 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        let names: Vec<_> = result
            .messages
            .iter()
            .map(|m| m.short_name.as_str())
            .collect();
        assert_eq!(names, ["VRATE", "GUST", "HGT"]);
        assert_eq!(result.messages[0].length, Some(5816976 - 5496266));
        assert_eq!(result.messages[1].length, Some(6442587 - 5816976));
        assert_eq!(result.messages[2].length, None);
    }

    #[test]
    fn last_kept_record_before_skipped_ones_has_a_length() {
        // GFS ends with PV-surface records, which the parser skips: the last
        // record kept ends where they start, and no record is left without
        // a length.
        let input = "\
731:522794567:d=2026040800:ICETMP:surface:6 hour fcst:
732:522990002:d=2026040800:UGRD:PV=2e-06 (Km^2/kg/s) surface:6 hour fcst:
733:523655849:d=2026040800:VGRD:PV=2e-06 (Km^2/kg/s) surface:6 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 1);
        assert_eq!(result.messages[0].length, Some(522990002 - 522794567));

        // A record skipped for its time descriptor bounds the one before it
        // the same way.
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:6 hour fcst:
2:1000:d=2026040800:TMP:2 m above ground:1 month fcst:
3:5000:d=2026040800:RH:2 m above ground:6 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 2);
        assert_eq!(result.messages[0].length, Some(1000));
        assert_eq!(result.messages[1].length, None);
    }

    #[test]
    fn records_with_a_step_longer_than_any_forecast_are_skipped() {
        let max = Step::MAX.whole_hours().unwrap();
        let past = max + 1;
        let input = format!(
            "1:0:d=2026040800:TMP:surface:{max} hour fcst:\n\
             2:1000:d=2026040800:RH:surface:{past} hour fcst:\n\
             3:3000:d=2026040800:APCP:surface:0-{past} hour acc fcst:\n"
        );
        let result = parse_wgrib2(&input).expect("should parse");
        assert_eq!(result.messages.len(), 1);
        assert_eq!(result.messages[0].nominal_step, Step::MAX);
        // The skipped record still ends the message before it.
        assert_eq!(result.messages[0].length, Some(1000));
        assert!(parse_wgrib2("1:0:d=2026040800:RH:surface:4000000000 hour fcst:\n").is_none());
    }

    // ---------- Aggregate mixing ----------

    #[test]
    fn aggregate_records_preserve_individual_byte_ranges() {
        let result = parse_wgrib2("1:0:d=2026040800:TMP:2 m above ground:6 hour fcst:\n2:1000:d=2026040800:APCP:surface:0-6 hour acc fcst:\n3:2000:d=2026040800:DSWRF:surface:0-6 hour ave fcst:\n").unwrap();
        assert_eq!(result.messages.len(), 3);
        assert_eq!(result.messages[0].length, Some(1000));
        assert_eq!(result.messages[1].short_name, "APCP");
        assert_eq!(result.messages[1].length, Some(1000));
        assert_eq!(result.messages[2].length, None);
        assert_eq!(parse_wgrib2_step("6-0 hour acc fcst"), None);
        assert_eq!(parse_wgrib2_step("6-6 hour ave fcst"), None);
    }

    #[test]
    fn max_aggregate_kept() {
        let input = "\
1:0:d=2026040800:GUST:surface:0-6 hour max fcst:
2:500:d=2026040800:GUST:surface:6-12 hour max fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 2);
        assert_eq!(
            result.messages[0].step_kind,
            StepKind::MaxOverWindow {
                start: Step::hours(0),
                end: Step::hours(6)
            }
        );
        assert_eq!(result.messages[0].nominal_step, Step::hours(6));
        assert_eq!(
            result.messages[1].step_kind,
            StepKind::MaxOverWindow {
                start: Step::hours(6),
                end: Step::hours(12)
            }
        );
        assert_eq!(result.messages[1].nominal_step, Step::hours(12));
    }

    // ---------- Adversarial tests ----------

    #[test]
    fn unordered_offsets_are_sorted() {
        // Records appear in the file with offsets [1000, 0, 2000]. The
        // parser must sort them and compute lengths [1000, 1000, None].
        let input = "\
2:1000:d=2026040800:TMP:2 m above ground:6 hour fcst:
1:0:d=2026040800:TMP:2 m above ground:anl:
3:2000:d=2026040800:TMP:2 m above ground:12 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 3);
        assert_eq!(result.messages[0].offset, 0);
        assert_eq!(result.messages[0].length, Some(1000));
        assert_eq!(result.messages[1].offset, 1000);
        assert_eq!(result.messages[1].length, Some(1000));
        assert_eq!(result.messages[2].offset, 2000);
        assert_eq!(result.messages[2].length, None);
    }

    #[test]
    fn length_over_1gib_rejected() {
        // Offset 0 and 10_000_000_000 produce a length >> 1 GiB, so the
        // whole file must be rejected.
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
2:10000000000:d=2026040800:TMP:2 m above ground:6 hour fcst:
";
        assert!(parse_wgrib2(input).is_none());
    }

    #[test]
    fn duplicate_offsets_are_deduped() {
        // Two records at offset 1000 — the second is a duplicate. The
        // parser keeps the first and continues.
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
2:1000:d=2026040800:TMP:2 m above ground:6 hour fcst:
3:1000:d=2026040800:TMP:2 m above ground:12 hour fcst:
4:2000:d=2026040800:TMP:2 m above ground:18 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        // 3 survivors: offsets 0, 1000, 2000.
        assert_eq!(result.messages.len(), 3);
        assert_eq!(result.messages[0].offset, 0);
        assert_eq!(result.messages[1].offset, 1000);
        assert_eq!(result.messages[2].offset, 2000);
        // The kept record at offset 1000 is the first one (6 hour fcst).
        assert_eq!(result.messages[1].nominal_step, Step::hours(6));
    }

    #[test]
    fn noncontiguous_record_numbers_ok() {
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
2:1000:d=2026040800:TMP:2 m above ground:6 hour fcst:
5:2000:d=2026040800:TMP:2 m above ground:12 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 3);
    }

    #[test]
    fn single_record_file_ok() {
        let input = "1:0:d=2026040800:TMP:2 m above ground:anl:\n";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 1);
        assert_eq!(result.messages[0].length, None);
    }

    #[test]
    fn empty_file_returns_none() {
        assert!(parse_wgrib2("").is_none());
    }

    #[test]
    fn whitespace_only_file_returns_none() {
        assert!(parse_wgrib2("   \n\t\n  ").is_none());
    }

    #[test]
    fn comments_only_file_returns_none() {
        assert!(parse_wgrib2("# header\n# more\n").is_none());
    }

    #[test]
    fn malformed_line_skipped_others_survive() {
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
garbage line with no colons
2:1000:d=2026040800:TMP:2 m above ground:6 hour fcst:
3:notanumber:d=2026040800:TMP:2 m above ground:12 hour fcst:
4:2000:d=2026040800:TMP:2 m above ground:18 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        // Survivors: records 1, 2, 4 (at offsets 0, 1000, 2000).
        assert_eq!(result.messages.len(), 3);
        assert_eq!(result.messages[0].offset, 0);
        assert_eq!(result.messages[1].offset, 1000);
        assert_eq!(result.messages[2].offset, 2000);
    }

    #[test]
    fn inconsistent_reference_times_rejected() {
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
2:1000:d=2026040900:TMP:2 m above ground:6 hour fcst:
";
        assert!(parse_wgrib2(input).is_none());
    }

    #[test]
    fn comments_and_blank_lines_interleaved() {
        let input = "\
# Generated by wgrib2
1:0:d=2026040800:TMP:2 m above ground:anl:

2:1000:d=2026040800:TMP:2 m above ground:6 hour fcst:
# trailing comment
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 2);
    }

    #[test]
    fn unknown_level_descriptor_skipped() {
        // The second record uses a level descriptor we do not know, so it
        // is skipped; the file still parses with one message.
        let input = "\
1:0:d=2026040800:TMP:2 m above ground:anl:
2:1000:d=2026040800:FOO:very weird level:anl:
3:2000:d=2026040800:TMP:2 m above ground:6 hour fcst:
";
        let result = parse_wgrib2(input).expect("should parse");
        assert_eq!(result.messages.len(), 2);
        assert_eq!(result.messages[0].short_name, "TMP");
        assert_eq!(result.messages[1].short_name, "TMP");
        // The middle record is dropped, but the first TMP still ends where
        // it starts.
        assert_eq!(result.messages[0].length, Some(1000));
    }
}
