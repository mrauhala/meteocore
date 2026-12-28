//! The index parsers and the catalog scan over index files as ECMWF and
//! NOAA publish them (`testdata/ecmwf-open-data`, `testdata/gfs`,
//! `testdata/hrrr`; each README names every file's source). No GRIB data is
//! committed and nothing here reads any.
//!
//! The numbers were counted from the raw files, not taken from the parser.
//! A parser change that moves one needs a reason in the published file.

use std::collections::BTreeMap;

use super::*;
use crate::index::{IndexFormat, IndexResult};
use crate::test_support::{log::capture, TestSource};
use crate::wgrib2_index::StepKind;

const IFS: &str = "ecmwf-open-data/20261228000000-";

fn read(file: &str) -> String {
    let path = format!("{}/../../testdata/{file}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn at(time: &str) -> DateTime<Utc> {
    time.parse().unwrap()
}

fn name(file: &str) -> &str {
    file.rsplit('/').next().unwrap()
}

/// The parse of `file` under its published name, and what it logged at INFO
/// and above.
fn parse(format: IndexFormat, file: &str) -> (Option<IndexResult>, Vec<serde_json::Value>) {
    let name = file.rsplit('/').next().unwrap();
    capture(tracing::Level::INFO, || {
        let parsed = GribEngine::parse_index(format, name, &read(file));
        parsed
            .map_err(|reason| tracing::warn!("{name}: {reason}"))
            .ok()
    })
}

/// A collection over `files`, copied into one folder.
fn scan(format: IndexFormat, files: &[&str]) -> GribEngine {
    let source = TestSource::new();
    for file in files {
        let name = file.rsplit('/').next().unwrap();
        std::fs::write(source.dir.join(name), read(file)).unwrap();
    }
    let mut config = source.config();
    match format {
        IndexFormat::EcmwfJson => {
            config.index_format = None;
            config.index_suffix = None;
        }
        IndexFormat::Wgrib2 => config.data_suffix = Some(String::new()),
    }
    GribEngine::new("real-index", &config).unwrap()
}

/// The steps of the one run a scan catalogued, in hours.
fn steps(engine: &GribEngine, run: &str) -> Vec<u32> {
    let catalog = engine.catalog();
    let latest = catalog.latest_run().unwrap();
    assert_eq!(latest.reference_time, at(run));
    let steps: Vec<u32> = latest.steps.keys().map(|s| s.as_minutes() / 60).collect();
    let times: Vec<_> = steps
        .iter()
        .map(|&step| at(run) + chrono::Duration::hours(step.into()))
        .collect();
    assert_eq!(engine.raster_info().times.to_vec(), times);
    steps
}

/// The steps whose catalogued messages include `param`, in hours.
fn steps_with(engine: &GribEngine, param: &str) -> Vec<u32> {
    let catalog = engine.catalog();
    let steps = &catalog.latest_run().unwrap().steps;
    steps
        .iter()
        .filter(|(_, file)| file.messages.iter().any(|m| m.param == param))
        .map(|(step, _)| step.as_minutes() / 60)
        .collect()
}

// ---------- ECMWF ----------

/// An ECMWF index file that is one step, counted from its lines.
struct Ecmwf {
    file: &'static str,
    run: &'static str,
    step: u32,
    lines: usize,
    /// Lines at pressure levels, on single levels and in soil layers, of
    /// the file's own step.
    kept: [usize; 3],
    /// The lines left out, by parameter and step: those of another step,
    /// and a maximum at step 0.
    left_out: &'static [(&'static str, &'static str)],
    /// The parameters whose name carries a window of hours, or the gust,
    /// whose name does where ECMWF publishes it so.
    windowed: &'static [&'static str],
}

/// The placeholders of a run's 0 h file: maxima and minima over no time,
/// constant fields of 0 (`testdata/ecmwf-open-data/README.md`).
const PLACEHOLDERS: &[(&str, &str)] = &[("10fg", "0"), ("mn2t3", "3"), ("mx2t3", "3")];
/// Accumulations since the start of the run.
const ACCUMULATED: [&str; 12] = [
    "cp", "ewss", "nsss", "ro", "rowe", "sf", "ssr", "ssrd", "str", "strd", "tp", "ttr",
];
const RUN: &str = "2026-12-28T00:00:00Z";
const SCDA_RUN: &str = "2026-04-05T06:00:00Z";

#[rustfmt::skip]
const ECMWF: &[Ecmwf] = &[
    Ecmwf { file: "ecmwf-open-data/20261228000000-0h-oper-fc.index", run: RUN, step: 0,
        lines: 194, kept: [140, 43, 8], left_out: PLACEHOLDERS, windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/20261228000000-3h-oper-fc.index", run: RUN, step: 3,
        lines: 191, kept: [140, 43, 8], left_out: &[], windowed: &["10fg", "mn2t3", "mx2t3"] },
    Ecmwf { file: "ecmwf-open-data/20261228000000-6h-oper-fc.index", run: RUN, step: 6,
        lines: 191, kept: [140, 43, 8], left_out: &[], windowed: &["10fg", "mn2t3", "mx2t3"] },
    Ecmwf { file: "ecmwf-open-data/20261228000000-144h-oper-fc.index", run: RUN, step: 144,
        lines: 191, kept: [140, 43, 8], left_out: &[], windowed: &["10fg3", "mn2t3", "mx2t3"] },
    Ecmwf { file: "ecmwf-open-data/20261228000000-240h-oper-fc.index", run: RUN, step: 240,
        lines: 191, kept: [140, 43, 8], left_out: &[], windowed: &["10fg", "mn2t6", "mx2t6"] },
    Ecmwf { file: "ecmwf-open-data/ifs-0p1/20261228000000-0h-oper-fc-sfc.index", run: RUN, step: 0,
        lines: 54, kept: [0, 43, 8], left_out: PLACEHOLDERS, windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/ifs-0p1/20261228000000-0h-oper-fc-pl.index", run: RUN, step: 0,
        lines: 140, kept: [140, 0, 0], left_out: &[], windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/ifs-0p1/20261228000000-3h-oper-fc-sfc.index", run: RUN, step: 3,
        lines: 51, kept: [0, 43, 8], left_out: &[], windowed: &["10fg", "mn2t3", "mx2t3"] },
    Ecmwf { file: "ecmwf-open-data/ifs-0p1/20261228000000-3h-oper-fc-pl.index", run: RUN, step: 3,
        lines: 140, kept: [140, 0, 0], left_out: &[], windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/aifs-single/20261228000000-0h-oper-fc.index", run: RUN, step: 0,
        lines: 126, kept: [97, 25, 4], left_out: &[], windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/aifs-single/20261228000000-6h-oper-fc.index", run: RUN, step: 6,
        lines: 122, kept: [97, 21, 4], left_out: &[], windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/20260405060000-0h-scda-fc.index", run: SCDA_RUN, step: 0,
        lines: 164, kept: [117, 36, 8], left_out: PLACEHOLDERS, windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/20260405060000-3h-scda-fc.index", run: SCDA_RUN, step: 3,
        lines: 161, kept: [117, 36, 8], left_out: &[], windowed: &["10fg", "mn2t3", "mx2t3"] },
    Ecmwf { file: "ecmwf-open-data/20261228000000-3h-wave-fc.index", run: RUN, step: 3,
        lines: 13, kept: [0, 13, 0], left_out: &[], windowed: &[] },
    Ecmwf { file: "ecmwf-open-data/20261228000000-6h-enfo-ef.index", run: RUN, step: 6,
        lines: 354, kept: [252, 86, 16], left_out: &[], windowed: &["10fg", "mn2t3", "mx2t3"] },
];

#[test]
fn ecmwf_files_are_catalogued_at_their_step_with_every_line_of_it() {
    for case in ECMWF {
        let file = case.file;
        let (parsed, log) = parse(IndexFormat::EcmwfJson, file);
        let parsed = parsed.unwrap_or_else(|| panic!("{file} is refused: {log:?}"));
        assert_eq!(parsed.step, Step::hours(case.step), "{file}");
        assert_eq!(parsed.reference_time, at(case.run), "{file}");

        let raw = read(file);
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), case.lines, "{file}");
        let text = |line: &serde_json::Value, key: &str| line[key].as_str().unwrap().to_owned();
        let own_step = case.step.to_string();
        let (own, other): (Vec<_>, Vec<_>) = lines.iter().partition(|line| {
            line["step"] == own_step.as_str() && (case.step > 0 || line["param"] != "10fg")
        });

        // What is left out is what the table names, said once, at INFO, and
        // no line of it could hold a field: a message of 224 bytes is its
        // headers. Lines as short are kept: what has accumulated at step 0.
        assert!(other.iter().all(|line| line["_length"] == 224), "{file}");
        let short = own.iter().filter(|line| line["_length"] == 224);
        for param in short.map(|line| line["param"].as_str().unwrap()) {
            assert!(ACCUMULATED.contains(&param), "{file}: {param}");
            assert_eq!(case.step, 0, "{file}: {param}");
        }
        let mut left_out: Vec<_> = other
            .iter()
            .map(|line| (text(line, "param"), text(line, "step")))
            .collect();
        left_out.sort_unstable();
        let mut expected: Vec<_> = case
            .left_out
            .iter()
            .map(|(param, step)| (param.to_string(), step.to_string()))
            .collect();
        expected.sort_unstable();
        assert_eq!(left_out, expected, "{file}");
        assert_eq!(log.len(), usize::from(!expected.is_empty()), "{log:?}");
        for line in &log {
            assert_eq!(line["level"], "INFO", "{file}: {line}");
            let message = line["message"].as_str().unwrap();
            for part in [
                name(file),
                "2 message(s) of another step",
                "1 maximum",
                "'10fg'",
            ] {
                assert!(message.contains(part), "{file}: {message}");
            }
        }

        // Every line of the step is a message with its own bytes.
        let published: Vec<_> = own
            .iter()
            .map(|line| {
                let level = line.get("levelist").map(|l| l.as_str().unwrap());
                (
                    text(line, "param"),
                    text(line, "levtype"),
                    level.map(|l| l.parse::<u32>().unwrap()),
                    line["_offset"].as_u64().unwrap(),
                    line["_length"].as_u64(),
                )
            })
            .collect();
        let kept: Vec<_> = parsed
            .messages
            .iter()
            .map(|m| {
                (
                    m.param.clone(),
                    m.levtype.clone(),
                    m.level,
                    m.offset,
                    m.length,
                )
            })
            .collect();
        assert_eq!(kept, published, "{file}");
        assert!(kept.iter().all(|m| m.4.is_some_and(|l| l > 0)), "{file}");

        let count = |levtype: &str| kept.iter().filter(|m| m.1 == levtype).count();
        assert_eq!(["pl", "sfc", "sol"].map(count), case.kept, "{file}");
        assert_eq!(case.kept.iter().sum::<usize>(), kept.len(), "{file}");
        for (param, levtype, level, ..) in &kept {
            assert_eq!(level.is_some(), levtype != "sfc", "{file}: {param}");
        }

        // A JSON index states no window: the parameter's name carries it,
        // unchanged.
        let mut windowed: Vec<&str> = kept
            .iter()
            .map(|m| m.0.as_str())
            .filter(|p| p.starts_with("10fg") || p.starts_with("mx2t") || p.starts_with("mn2t"))
            .collect();
        windowed.sort_unstable();
        windowed.dedup();
        assert_eq!(windowed, case.windowed, "{file}");
        assert!(parsed
            .messages
            .iter()
            .all(|m| m.step_kind == StepKind::Instant));
    }
}

#[test]
fn ecmwf_parameters_and_levels_are_the_published_ones() {
    let distinct = |file: &str, levtype: &str| {
        let parsed = parse(IndexFormat::EcmwfJson, file).0.unwrap();
        let of_type = parsed.messages.iter().filter(|m| m.levtype == levtype);
        let (mut params, mut levels): (Vec<_>, Vec<_>) =
            of_type.map(|m| (m.param.clone(), m.level)).unzip();
        params.sort_unstable();
        params.dedup();
        levels.sort_unstable();
        levels.dedup();
        let levels: Vec<u32> = levels.into_iter().flatten().collect();
        (params.join(" "), levels)
    };
    let pressure = [
        10, 50, 100, 150, 200, 250, 300, 400, 500, 600, 700, 850, 925, 1000,
    ];

    let ifs_3h = format!("{IFS}3h-oper-fc.index");
    assert_eq!(
        distinct(&ifs_3h, "pl"),
        ("d gh q r t u v vo w z".into(), pressure.to_vec())
    );
    assert_eq!(
        distinct(&ifs_3h, "sfc").0,
        "100u 100v 10fg 10u 10v 2d 2t asn cp ewss hcc lcc lsm mcc mn2t3 msl mucape mx2t3 nsss \
         ptype ro rsn sd sf sithick skt sp ssr ssrd str strd sve svn tcc tciw tclw tcrw tcw tcwv \
         tp tprate ttr zos"
    );
    assert_eq!(
        distinct(&ifs_3h, "sol"),
        ("sot vsw".into(), vec![1, 2, 3, 4])
    );

    // The 06 and 18 UTC runs of the older `scda` stream had no 10 hPa and
    // no geopotential.
    assert_eq!(
        distinct("ecmwf-open-data/20260405060000-3h-scda-fc.index", "pl"),
        ("d gh q r t u v vo w".into(), pressure[1..].to_vec())
    );

    let aifs = "ecmwf-open-data/aifs-single/20261228000000-6h-oper-fc.index";
    assert_eq!(
        distinct(aifs, "pl"),
        ("gh q t u v w z".into(), pressure.to_vec())
    );
    assert_eq!(
        distinct(aifs, "sfc").0,
        "100u 100v 10u 10v 2d 2t cp fscov hcc lcc mcc msl rowe sf skt sp ssrd strd tcc tcw tp"
    );
    assert_eq!(distinct(aifs, "sol"), ("sot vsw".into(), vec![1, 2]));

    assert_eq!(
        distinct(&format!("{IFS}3h-wave-fc.index"), "sfc").0,
        "cdww h1012 h1214 h1417 h1721 h2125 h2530 mp2 mwd mwp pp1d swh wmb"
    );
}

/// The probabilities and means of the ensembles: every step of the
/// forecast in one file, named by the last.
const MANY_STEPS: [&str; 2] = [
    "ecmwf-open-data/20261228000000-240h-enfo-ep.index",
    "ecmwf-open-data/20261228000000-240h-waef-ep.index",
];

#[test]
fn ecmwf_files_of_many_steps_are_refused_by_name() {
    for file in MANY_STEPS {
        let (parsed, log) = parse(IndexFormat::EcmwfJson, file);
        assert!(parsed.is_none(), "{file}");
        assert_eq!(log.len(), 1, "{file}: {log:?}");
        assert_eq!(log[0]["level"], "WARN", "{file}");
        let message = log[0]["message"].as_str().unwrap();
        let name = file.rsplit('/').next().unwrap();
        assert!(
            message.contains(name)
                && message.contains("several forecast steps")
                && message.contains("none in most of its lines"),
            "{message}"
        );
    }
    // Beside a step file of the same ensemble they add no step.
    let ensemble = "ecmwf-open-data/20261228000000-6h-enfo-ef.index";
    let engine = scan(
        IndexFormat::EcmwfJson,
        &[MANY_STEPS[0], ensemble, MANY_STEPS[1]],
    );
    assert_eq!(steps(&engine, RUN), [6]);
    assert!(steps_with(&engine, "tpg1").is_empty());
    assert!(steps_with(&engine, "swhg2").is_empty());
}

#[test]
fn a_scanned_ifs_run_has_each_window_at_the_steps_that_publish_it() {
    let files = [0, 3, 6, 144, 240].map(|step| format!("{IFS}{step}h-oper-fc.index"));
    let engine = scan(IndexFormat::EcmwfJson, &files.each_ref().map(|f| &**f));
    assert_eq!(steps(&engine, RUN), [0, 3, 6, 144, 240]);

    // Three-hour extremes while the steps are three hours apart, six-hour
    // ones after; never at the analysis, whose file only has placeholders.
    for param in ["mx2t3", "mn2t3"] {
        assert_eq!(steps_with(&engine, param), [3, 6, 144], "{param}");
    }
    for param in ["mx2t6", "mn2t6"] {
        assert_eq!(steps_with(&engine, param), [240], "{param}");
    }
    assert_eq!(steps_with(&engine, "10fg3"), [144]);
    assert_eq!(steps_with(&engine, "10fg"), [3, 6, 240]);
    for param in ["2t", "tp", "z", "vsw"] {
        assert_eq!(steps_with(&engine, param), [0, 3, 6, 144, 240], "{param}");
    }

    // The parameters' own time axes say the same.
    let hours = |param: &str| {
        let times = engine.parameter_times(param)?;
        let since = |t: &DateTime<Utc>| (*t - at(RUN)).num_hours();
        Some(times.iter().map(since).collect::<Vec<_>>())
    };
    assert_eq!(hours("mx2t3"), Some(vec![3, 6, 144]));
    assert_eq!(hours("mx2t6"), Some(vec![240]));
    assert_eq!(hours("10fg3"), Some(vec![144]));
    assert_eq!(hours("10fg"), Some(vec![3, 6, 240]));
    assert_eq!(hours("2t"), None, "at every step");

    // The 3 h maximum is the 3 h file's field, not the 0 h placeholder.
    let catalog = engine.catalog();
    let three = &catalog.latest_run().unwrap().steps[&Step::hours(3)];
    let maximum = three.find_message("mx2t3", None).unwrap();
    assert_eq!(maximum.length, Some(303_252));
    let url = three.message_url(maximum);
    assert!(
        url.ends_with("20261228000000-3h-oper-fc.grib2"),
        "read from {url}"
    );
}

/// The 0.1° product has two files per step: they are one step, each message
/// read from its own file.
#[test]
fn a_scan_joins_the_surface_and_pressure_files_of_an_0p1_step() {
    let files = [
        "0h-oper-fc-sfc",
        "0h-oper-fc-pl",
        "3h-oper-fc-sfc",
        "3h-oper-fc-pl",
    ]
    .map(|name| format!("ecmwf-open-data/ifs-0p1/20261228000000-{name}.index"));
    let engine = scan(IndexFormat::EcmwfJson, &files.each_ref().map(|f| &**f));
    assert_eq!(steps(&engine, RUN), [0, 3]);
    let catalog = engine.catalog();
    for step in [0, 3] {
        let file = &catalog.latest_run().unwrap().steps[&Step::hours(step)];
        let messages: Vec<_> = file.messages.iter().collect();
        assert_eq!(messages.len(), 140 + 43 + 8, "{step} h");
        for message in messages {
            let kind = if message.levtype == "pl" { "pl" } else { "sfc" };
            let url = file.message_url(message);
            let name = format!("20261228000000-{step}h-oper-fc-{kind}.grib2");
            assert!(url.ends_with(&name), "{} in {url}", message.param);
        }
    }
    assert_eq!(steps_with(&engine, "mx2t3"), [3]);
}

#[test]
fn a_scan_catalogues_aifs_and_the_short_cutoff_runs() {
    let engine = scan(
        IndexFormat::EcmwfJson,
        &[
            "ecmwf-open-data/aifs-single/20261228000000-0h-oper-fc.index",
            "ecmwf-open-data/aifs-single/20261228000000-6h-oper-fc.index",
        ],
    );
    assert_eq!(steps(&engine, RUN), [0, 6]);
    assert_eq!(steps_with(&engine, "tp"), [0, 6]);

    let engine = scan(
        IndexFormat::EcmwfJson,
        &[
            "ecmwf-open-data/20260405060000-0h-scda-fc.index",
            "ecmwf-open-data/20260405060000-3h-scda-fc.index",
        ],
    );
    assert_eq!(steps(&engine, SCDA_RUN), [0, 3]);
    assert_eq!(steps_with(&engine, "mx2t3"), [3]);
}

// ---------- NOAA ----------

/// A wgrib2 index file, counted from its records.
struct Noaa {
    file: &'static str,
    run: &'static str,
    step: u32,
    records: usize,
    kept: usize,
    /// The records left out, by level descriptor. `fractional mb` counts
    /// the levels between whole hectopascals, `empty window` the records of
    /// any level over `0-0 day`.
    left_out: &'static [&'static [(&'static str, usize)]],
    /// The records kept at these canonical level types.
    levels: &'static [(&'static str, usize)],
    /// Every accumulation, as `(key, window)`.
    accumulations: &'static [(&'static str, u32, u32)],
    /// The window of every average, and how many there are.
    averages: Option<(u32, u32, usize)>,
    /// The window of every maximum and minimum, and how many there are.
    extrema: Option<(u32, u32, usize)>,
}

const GFS_RUN: &str = "2026-04-08T00:00:00Z";

/// Left out of every GFS file, the analysis and the forecasts alike.
#[rustfmt::skip]
const GFS_LEFT_OUT: &[(&str, usize)] = &[
    ("fractional mb", 80),
    ("PV=2e-06 (Km^2/kg/s) surface", 6), ("PV=-2e-06 (Km^2/kg/s) surface", 6),
    ("0.995 sigma level", 6), ("0.33-1 sigma layer", 1), ("0.44-1 sigma layer", 1),
    ("0.72-0.94 sigma layer", 1), ("0.44-0.72 sigma layer", 1),
    ("10 m above mean sea level", 1), ("1829 m above mean sea level", 3),
    ("2743 m above mean sea level", 3), ("3658 m above mean sea level", 3),
    ("3000-0 m above ground", 1), ("6000-0 m above ground", 2),
    ("30-0 mb above ground", 5), ("90-0 mb above ground", 2),
    ("180-0 mb above ground", 2), ("255-0 mb above ground", 3),
];

#[rustfmt::skip]
const GFS_LEVELS: &[(&str, usize)] = &[
    ("pl", 462), ("ml", 7), ("hag", 27), ("sfc", 56), ("msl", 2), ("sol", 12),
    ("atmosphere", 3), ("atmosphere_layer", 5), ("tropopause", 7), ("max_wind", 6), ("pbl", 3),
    ("cloud_ceiling", 1), ("convective_cloud_bottom", 1), ("convective_cloud_top", 1),
    ("convective_cloud", 1), ("zero_isotherm", 2), ("highest_freezing", 2),
    ("low_cloud", 2), ("middle_cloud", 2), ("high_cloud", 2),
    ("low_cloud_bottom", 1), ("middle_cloud_bottom", 1), ("high_cloud_bottom", 1),
    ("low_cloud_top", 2), ("middle_cloud_top", 2), ("high_cloud_top", 2),
    ("boundary_layer_cloud", 1), ("top_of_atmosphere", 2),
];

/// Left out of every HRRR file, the analysis included.
#[rustfmt::skip]
const HRRR_LEFT_OUT: &[(&str, usize)] = &[
    ("0 m underground", 1), ("500-1000 mb", 1), ("261 K level - 256 K level", 1),
    ("0-500 m above ground", 1), ("0-1000 m above ground", 2), ("0-3000 m above ground", 2),
    ("0-6000 m above ground", 4), ("1000-0 m above ground", 1), ("3000-0 m above ground", 1),
    ("90-0 mb above ground", 2), ("180-0 mb above ground", 3), ("255-0 mb above ground", 3),
];

/// The named clouds and convective levels of every HRRR file.
#[rustfmt::skip]
const HRRR_NAMED_LEVELS: &[(&str, usize)] = &[
    ("low_cloud", 1), ("middle_cloud", 1), ("high_cloud", 1), ("boundary_layer_cloud", 1),
    ("cloud_base", 2), ("cloud_top", 3), ("top_of_atmosphere", 6), ("equilibrium", 1),
    ("free_convection", 1), ("adiabatic_condensation", 1),
];

#[rustfmt::skip]
const NOAA: &[Noaa] = &[
    Noaa { file: "gfs/gfs.t00z.pgrb2.0p25.f000.idx", run: GFS_RUN, step: 0,
        records: 696, kept: 569, left_out: &[GFS_LEFT_OUT],
        levels: &[
            ("pl", 462), ("ml", 7), ("hag", 25), ("sfc", 31), ("msl", 2), ("sol", 12),
            ("atmosphere", 2), ("atmosphere_layer", 4), ("tropopause", 7), ("max_wind", 6),
            ("pbl", 3), ("cloud_ceiling", 1), ("zero_isotherm", 2), ("highest_freezing", 2),
            ("low_cloud", 1), ("middle_cloud", 1), ("high_cloud", 1),
        ],
        accumulations: &[], averages: None, extrema: None },
    // Two records each of APCP and ACPCP over the same window: `0-3 hour`
    // is both the last three hours and the whole run.
    Noaa { file: "gfs/gfs.t00z.pgrb2.0p25.f003.idx", run: GFS_RUN, step: 3,
        records: 743, kept: 616, left_out: &[GFS_LEFT_OUT], levels: GFS_LEVELS,
        accumulations: &[
            ("ACPCP_acc_3h", 0, 3), ("ACPCP_acc_3h", 0, 3),
            ("APCP_acc_3h", 0, 3), ("APCP_acc_3h", 0, 3), ("WATR_acc_3h", 0, 3),
        ],
        averages: Some((0, 3, 35)), extrema: Some((0, 3, 2)) },
    Noaa { file: "gfs/gfs.t00z.pgrb2.0p25.f006.idx", run: GFS_RUN, step: 6,
        records: 743, kept: 616, left_out: &[GFS_LEFT_OUT], levels: GFS_LEVELS,
        accumulations: &[
            ("ACPCP_acc_6h", 0, 6), ("ACPCP_acc_6h", 0, 6),
            ("APCP_acc_6h", 0, 6), ("APCP_acc_6h", 0, 6), ("WATR_acc_6h", 0, 6),
        ],
        averages: Some((0, 6, 35)), extrema: Some((0, 6, 2)) },
    Noaa { file: "gfs/gfs.t00z.pgrb2.0p25.f009.idx", run: GFS_RUN, step: 9,
        records: 743, kept: 616, left_out: &[GFS_LEFT_OUT], levels: GFS_LEVELS,
        accumulations: &[
            ("ACPCP_acc_3h", 6, 9), ("ACPCP_acc_9h", 0, 9),
            ("APCP_acc_3h", 6, 9), ("APCP_acc_9h", 0, 9), ("WATR_acc_3h", 6, 9),
        ],
        averages: Some((6, 9, 35)), extrema: Some((6, 9, 2)) },
    // `0-1 day acc fcst`.
    Noaa { file: "gfs/gfs.t00z.pgrb2.0p25.f024.idx", run: GFS_RUN, step: 24,
        records: 743, kept: 616, left_out: &[GFS_LEFT_OUT], levels: GFS_LEVELS,
        accumulations: &[
            ("ACPCP_acc_24h", 0, 24), ("ACPCP_acc_6h", 18, 24),
            ("APCP_acc_24h", 0, 24), ("APCP_acc_6h", 18, 24), ("WATR_acc_6h", 18, 24),
        ],
        averages: Some((18, 24, 35)), extrema: Some((18, 24, 2)) },
    // `0-16 day acc fcst`.
    Noaa { file: "gfs/gfs.t00z.pgrb2.0p25.f384.idx", run: "2026-09-19T00:00:00Z", step: 384,
        records: 743, kept: 616, left_out: &[GFS_LEFT_OUT], levels: GFS_LEVELS,
        accumulations: &[
            ("ACPCP_acc_384h", 0, 384), ("ACPCP_acc_6h", 378, 384),
            ("APCP_acc_384h", 0, 384), ("APCP_acc_6h", 378, 384), ("WATR_acc_6h", 378, 384),
        ],
        averages: Some((378, 384, 35)), extrema: Some((378, 384, 2)) },
    // The analysis prints its windows as `0-0 day`: nothing was aggregated.
    Noaa { file: "hrrr/hrrr.t00z.wrfsfcf00.grib2.idx", run: "2026-12-27T00:00:00Z", step: 0,
        records: 170, kept: 121, left_out: &[HRRR_LEFT_OUT, &[("empty window", 27)]],
        levels: &[
            ("pl", 29), ("hag", 14), ("sfc", 38), ("msl", 1), ("atmosphere", 8),
            ("atmosphere_layer", 3), ("cloud_ceiling", 1), ("zero_isotherm", 3),
            ("highest_freezing", 3), ("isothermal", 3), ("iso", 0),
        ],
        accumulations: &[], averages: None, extrema: None },
    Noaa { file: "hrrr/hrrr.t00z.wrfsfcf06.grib2.idx", run: "2026-12-27T00:00:00Z", step: 6,
        records: 173, kept: 139,
        left_out: &[HRRR_LEFT_OUT, &[
            ("0.1 sigma level", 1), ("0.5-0.8 sigma layer", 1), ("100-1000 mb above ground", 2),
            ("1000-0 m above ground", 1), ("2000-0 m above ground", 3),
            ("3000-0 m above ground", 2), ("5000-2000 m above ground", 2),
        ]],
        levels: &[
            ("pl", 29), ("hag", 18), ("sfc", 49), ("msl", 1), ("atmosphere", 9),
            ("atmosphere_layer", 4), ("cloud_ceiling", 1), ("zero_isotherm", 3),
            ("highest_freezing", 3), ("isothermal", 4), ("iso", 0),
        ],
        accumulations: &[
            ("APCP_acc_1h", 5, 6), ("APCP_acc_6h", 0, 6), ("ASNOW_acc_6h", 0, 6),
            ("BGRUN_acc_1h", 5, 6), ("FROZR_acc_1h", 5, 6), ("FROZR_acc_6h", 0, 6),
            ("FRZR_acc_6h", 0, 6), ("SSRUN_acc_1h", 5, 6), ("WEASD_acc_1h", 5, 6),
            ("WEASD_acc_6h", 0, 6),
        ],
        averages: None, extrema: Some((5, 6, 8)) },
];

/// GFS's averages, once for each level it prints them at.
const GFS_AVERAGES: &str = "ALBDO CFRZR CICEP CPRAT CRAIN CSNOW CWORK DLWRF DSWRF GFLUX HCDC \
                            LCDC LHTFL MCDC PRATE PRES PRES PRES PRES PRES PRES SHTFL TCDC \
                            TCDC TMP TMP TMP U-GWD UFLX ULWRF ULWRF USWRF USWRF V-GWD VFLX";

/// One record as printed: offset, parameter, level and forecast time.
fn records(raw: &str) -> Vec<(u64, &str, &str, &str)> {
    raw.lines()
        .map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            assert_eq!((fields.len(), fields[6]), (7, ""), "{line}");
            (fields[1].parse().unwrap(), fields[3], fields[4], fields[5])
        })
        .collect()
}

#[test]
fn noaa_files_keep_the_supported_records_and_their_windows() {
    for case in NOAA {
        let file = case.file;
        let (parsed, log) = parse(IndexFormat::Wgrib2, file);
        let parsed = parsed.unwrap_or_else(|| panic!("{file} is refused: {log:?}"));
        assert!(log.is_empty(), "{file}: {log:?}");
        assert_eq!(parsed.step, Step::hours(case.step), "{file}");
        assert_eq!(parsed.reference_time, at(case.run), "{file}");
        assert_eq!(parsed.messages.len(), case.kept, "{file}");

        let raw = read(file);
        let records = records(&raw);
        assert_eq!(records.len(), case.records, "{file}");

        // Each message is its record, and ends where the next record starts.
        let mut left_out: BTreeMap<&str, usize> = BTreeMap::new();
        let mut messages = parsed.messages.iter().peekable();
        for (i, &(offset, param, level, time)) in records.iter().enumerate() {
            let Some(message) = messages.next_if(|m| m.offset == offset) else {
                let reason = if time.starts_with("0-0 day") {
                    "empty window"
                } else if level.strip_suffix(" mb").is_some_and(|l| l.contains('.')) {
                    "fractional mb"
                } else {
                    level
                };
                *left_out.entry(reason).or_default() += 1;
                continue;
            };
            let next = records.get(i + 1).map(|r| r.0);
            assert_eq!(message.length, next.map(|next| next - offset), "{file}");
            assert!(message.length != Some(0), "{file}: {param}");
            // A parameter wgrib2 has no name for is printed as its codes.
            if !param.starts_with("var ") {
                assert!(
                    message.param.starts_with(param),
                    "{file}: {param} as {}",
                    message.param
                );
            }
            let number = level.split_once(' ').and_then(|(n, _)| n.parse().ok());
            if level.ends_with(" mb") {
                assert_eq!((&*message.levtype, message.level), ("pl", number));
            } else if level.ends_with(" m above ground") {
                assert_eq!((&*message.levtype, message.level), ("hag", number));
            } else if level.ends_with(" hybrid level") {
                assert_eq!((&*message.levtype, message.level), ("ml", number));
            } else if level.ends_with(" K level") {
                assert_eq!((&*message.levtype, message.level), ("isothermal", number));
            }
        }
        assert!(messages.next().is_none(), "{file}: a message of no record");
        let mut expected: BTreeMap<&str, usize> = BTreeMap::new();
        for (reason, count) in case.left_out.iter().copied().flatten() {
            *expected.entry(reason).or_default() += count;
        }
        assert_eq!(left_out, expected, "{file}");

        let hrrr = if file.starts_with("hrrr") {
            HRRR_NAMED_LEVELS
        } else {
            &[]
        };
        for &(levtype, count) in case.levels.iter().chain(hrrr) {
            let found = parsed
                .messages
                .iter()
                .filter(|m| m.levtype.split(':').next() == Some(levtype))
                .count();
            assert_eq!(found, count, "{file}: {levtype}");
        }

        let mut accumulations = Vec::new();
        let mut averages = Vec::new();
        let mut extrema = Vec::new();
        for message in &parsed.messages {
            match message.step_kind {
                StepKind::Instant => {}
                StepKind::Accumulation { start, end } => accumulations.push((
                    message.param.as_str(),
                    start.as_minutes() / 60,
                    end.as_minutes() / 60,
                )),
                StepKind::Average { start, end } => averages.push((
                    message.param.as_str(),
                    start.as_minutes() / 60,
                    end.as_minutes() / 60,
                )),
                StepKind::MaxOverWindow { start, end } | StepKind::MinOverWindow { start, end } => {
                    extrema.push((
                        message.param.as_str(),
                        start.as_minutes() / 60,
                        end.as_minutes() / 60,
                    ))
                }
            }
        }
        accumulations.sort_unstable();
        assert_eq!(accumulations, case.accumulations, "{file}");
        let (start, end, count) = case.averages.unwrap_or_default();
        assert_eq!(averages.len(), count, "{file}: {averages:?}");
        if count > 0 {
            averages.sort_unstable();
            let expected: Vec<_> = GFS_AVERAGES
                .split(' ')
                .map(|name| format!("{name}_avg_{}h", end - start))
                .collect();
            let names: Vec<_> = averages.iter().map(|a| a.0).collect();
            assert_eq!(names, expected, "{file}");
        }
        assert!(averages.iter().all(|a| (a.1, a.2) == (start, end)));
        let (start, end, count) = case.extrema.unwrap_or_default();
        assert_eq!(extrema.len(), count, "{file}: {extrema:?}");
        assert!(extrema.iter().all(|a| (a.1, a.2) == (start, end)));
        if file.starts_with("gfs") && count > 0 {
            extrema.sort_unstable();
            assert_eq!([extrema[0].0, extrema[1].0], ["TMAX", "TMIN"], "{file}");
        }
    }
}

#[test]
fn a_scanned_gfs_run_has_each_window_at_the_steps_that_end_it() {
    let files = ["f000", "f003", "f006", "f009", "f024"]
        .map(|step| format!("gfs/gfs.t00z.pgrb2.0p25.{step}.idx"));
    let engine = scan(IndexFormat::Wgrib2, &files.each_ref().map(|f| &**f));
    assert_eq!(steps(&engine, GFS_RUN), [0, 3, 6, 9, 24]);
    for (param, expected) in [
        ("TMP", &[0, 3, 6, 9, 24][..]),
        ("TMAX", &[3, 6, 9, 24]),
        ("PRATE_avg_3h", &[3, 9]),
        ("PRATE_avg_6h", &[6, 24]),
        ("APCP_acc_3h", &[3, 9]),
        ("APCP_acc_6h", &[6, 24]),
        ("APCP_acc_9h", &[9]),
        ("APCP_acc_24h", &[24]),
    ] {
        assert_eq!(steps_with(&engine, param), expected, "{param}");
    }
}

#[test]
fn a_scanned_hrrr_run_has_no_window_at_its_analysis() {
    let engine = scan(
        IndexFormat::Wgrib2,
        &[
            "hrrr/hrrr.t00z.wrfsfcf00.grib2.idx",
            "hrrr/hrrr.t00z.wrfsfcf06.grib2.idx",
        ],
    );
    assert_eq!(steps(&engine, "2026-12-27T00:00:00Z"), [0, 6]);
    for (param, expected) in [
        ("TMP", &[0, 6][..]),
        ("APCP_acc_1h", &[6]),
        ("APCP_acc_6h", &[6]),
    ] {
        assert_eq!(steps_with(&engine, param), expected, "{param}");
    }
}

/// Newly read levels add parameters and take none from the level it was
/// served at: a flux at the surface stays that, beside the one at the top of
/// the atmosphere. Isothermal levels belong to no level view.
#[test]
fn named_cloud_levels_are_single_levels_behind_the_surface() {
    let engine = scan(IndexFormat::Wgrib2, &["gfs/gfs.t00z.pgrb2.0p25.f006.idx"]);
    let catalog = engine.catalog();
    let keys = catalog.parameter_keys(&at(GFS_RUN)).unwrap();
    for (param, levtype) in [
        ("LCDC", "low_cloud"),
        ("TMP_avg_6h", "high_cloud_top"),
        ("TCDC_avg_6h", "atmosphere"),
        ("ULWRF_avg_6h", "sfc"),
        ("USWRF_avg_6h", "sfc"),
    ] {
        assert_eq!(keys[param].levtype, levtype, "{param}");
    }

    let hrrr = parse(IndexFormat::Wgrib2, "hrrr/hrrr.t00z.wrfsfcf06.grib2.idx");
    let messages = hrrr.0.unwrap().messages;
    let mut isothermal = messages.iter().filter(|m| m.levtype == "isothermal");
    assert!(isothermal.all(|m| m.level_type().is_none()));
    let top = messages.iter().find(|m| m.levtype == "cloud_top").unwrap();
    assert_eq!(
        top.level_type(),
        Some(ds_core::config::GribLevelType::Single)
    );
}
