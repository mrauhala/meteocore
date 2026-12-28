//! Steps of less than an hour, as wgrib2 prints them (`30 min fcst`,
//! `15-30 min acc fcst`), at their own valid times.

use super::passed_over_tests::{at, Folder, RUN};
use super::*;
use crate::test_support::message;
use crate::test_support::store::mirror;

fn minutes(n: i64) -> DateTime<Utc> {
    at(0) + chrono::Duration::minutes(n)
}

/// One file per step, its `TMP` in kelvin 280 + the file's rank, so a map
/// says which file it drew.
fn folder(files: &[(&str, &[(&str, &str)])]) -> Folder {
    let folder = Folder::new(None, None);
    for (rank, (name, records)) in files.iter().enumerate() {
        let records: Vec<_> = records
            .iter()
            .map(|&(param, time)| {
                let field = message(0, 280.0 + rank as f32, [0; 4], 103, 2);
                (param, "2 m above ground", time, field)
            })
            .collect();
        folder.source.write_run(name, RUN, &records);
    }
    mirror(&folder.source.dir, &folder.store);
    folder.scan(at(1));
    folder
}

fn drawn(folder: &Folder, parameter: &str, time: DateTime<Utc>) -> f64 {
    let tile = folder.engine.get_raster_tile(
        [0.0, 0.0, 1.0, 1.0],
        1,
        1,
        Some(time),
        &OutputCrs::Wgs84,
        Some(parameter),
        None,
        None,
    );
    tile.unwrap().values.value_at(0).unwrap() + 273.15 - 280.0
}

#[test]
fn a_step_of_minutes_is_at_its_own_time_beside_the_analysis() {
    let folder = folder(&[
        ("f0000", &[("TMP", "anl")]),
        ("f0030", &[("TMP", "30 min fcst")]),
        ("f0060", &[("TMP", "1 hour fcst")]),
        ("f0090", &[("TMP", "90 min fcst")]),
    ]);
    let times = [minutes(0), minutes(30), minutes(60), minutes(90)];
    assert_eq!(folder.times(), times);
    let engine = &folder.engine;
    assert_eq!(engine.run_times(None, at(0)).unwrap().to_vec(), times);
    assert_eq!(engine.get_instances()[0].valid_times, times);
    for (rank, &time) in times.iter().enumerate() {
        assert!((drawn(&folder, "TMP", time) - rank as f64).abs() < 1e-3);
        assert_eq!(engine.resolve_time(Some(time), None), Some(time));
    }
    // The nearest step, the earlier on a tie.
    assert!((drawn(&folder, "TMP", minutes(44)) - 1.0).abs() < 1e-3);
    assert!((drawn(&folder, "TMP", minutes(45)) - 1.0).abs() < 1e-3);
    assert!((drawn(&folder, "TMP", minutes(46)) - 2.0).abs() < 1e-3);
}

/// Windows of minutes are parameters of their own length; one of a whole
/// hour keeps the name it has in hours.
#[test]
fn windows_of_minutes_are_named_by_their_length() {
    let folder = folder(&[
        ("f0000", &[("TMP", "anl")]),
        (
            "f0030",
            &[
                ("TMP", "30 min fcst"),
                ("APCP", "15-30 min acc fcst"),
                ("DSWRF", "25-30 min ave fcst"),
                ("GUST", "15-30 min max fcst"),
            ],
        ),
        (
            "f0060",
            &[
                ("TMP", "60 min fcst"),
                ("APCP", "45-60 min acc fcst"),
                ("APCP", "0-1 hour acc fcst"),
                ("DSWRF", "55-60 min ave fcst"),
                ("GUST", "45-60 min max fcst"),
            ],
        ),
    ]);
    let engine = &folder.engine;
    let names: std::collections::BTreeSet<_> = engine.catalog().all_params().into_iter().collect();
    let expected = [
        "APCP_acc_15min",
        "APCP_acc_1h",
        "DSWRF_avg_5min",
        "GUST",
        "TMP",
    ];
    assert_eq!(names, expected.map(String::from).into());
    let times = |name: &str| engine.parameter_times(name).unwrap().to_vec();
    assert_eq!(times("APCP_acc_15min"), [minutes(30), minutes(60)]);
    assert_eq!(times("APCP_acc_1h"), [minutes(60)]);
    assert!((drawn(&folder, "APCP_acc_15min", minutes(30)) - 1.0).abs() < 1e-3);
}

const HRRR: &str = include_str!("../../../testdata/hrrr-subhourly/hrrr.t00z.wrfsubhf01.grib2.idx");

/// Every number here is counted in the raw file, not taken from the parser:
/// 49 records a step, one of them over a layer it does not know.
#[test]
fn a_real_sub_hourly_index_is_read_at_its_quarter_hours() {
    let parsed = wgrib2_index::parse_wgrib2(HRRR).unwrap();
    let steps = [15, 30, 45, 60].map(Step::minutes);
    for step in steps {
        let of_step = || parsed.messages.iter().filter(|m| m.nominal_step == step);
        assert_eq!(of_step().count(), 48, "{step}");
        let windows = of_step().filter(|m| m.step_kind != wgrib2_index::StepKind::Instant);
        let mut names: Vec<_> = windows
            .map(|m| m.step_kind.parameter_name(&m.short_name))
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "APCP_acc_15min",
                "DSWRF_avg_15min",
                "FROZR_acc_15min",
                "UGRD_avg_5min",
                "VBDSF_avg_15min",
                "VGRD_avg_5min",
                "WEASD_acc_15min",
                "WIND_avg_5min",
            ],
            "{step}"
        );
    }
    assert_eq!(parsed.messages.len(), 4 * 48);
}

/// The published file holds four steps, so it is refused, by name and with
/// two of them, and none of it stands at step 0. One file per step is served.
#[test]
fn a_real_sub_hourly_index_is_refused_whole_and_served_when_cut_by_step() {
    let folder = Folder::new(None, None);
    let put = |name: &str, content: &str| {
        std::fs::write(folder.source.dir.join(name), content).unwrap();
        mirror(&folder.source.dir, &folder.store);
    };
    put("hrrr.t00z.wrfsubhf01.idx", HRRR);
    let (_, log) = test_support::log::capture(tracing::Level::WARN, || folder.scan(at(1)));
    assert_eq!(log.len(), 1, "{log:?}");
    let message = log[0]["message"].as_str().unwrap();
    assert!(
        message.contains("wrfsubhf01.idx") && message.contains("(15 min and 30 min)"),
        "{message}"
    );
    assert!(folder.engine.catalog().runs.is_empty());

    let lines: Vec<_> = HRRR.lines().collect();
    for (records, minutes) in lines.chunks(49).zip([15, 30, 45, 60]) {
        put(&format!("subh{minutes:04}.idx"), &records.join("\n"));
    }
    folder.scan(at(2));
    let run = "2026-12-27T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let time = |minutes| run + chrono::Duration::minutes(minutes);
    assert_eq!(folder.times(), [15, 30, 45, 60].map(time));
    let catalog = folder.engine.catalog();
    let half = &catalog.runs[&run].steps[&Step::minutes(30)];
    assert_eq!(half.messages.len(), 48);
    let bytes = |name: &str, level| {
        let message = half.find_message(name, level).unwrap();
        (message.offset, message.length)
    };
    assert_eq!(bytes("TMP", Some(2)), (57_874_527, Some(1_218_276)));
    assert_eq!(bytes("APCP_acc_15min", None), (72_716_476, Some(173_719)));
}
