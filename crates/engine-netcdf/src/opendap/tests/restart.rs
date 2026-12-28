//! A collection read through OPeNDAP keeps serving across a restart while
//! its server throttles ([`crate::catalog_state`]).

use std::sync::Arc;

use ds_core::health::LiveStatus;
use ds_core::state::WriteOutcome;

use super::*;
use crate::catalog_state::tests::MemoryState;

fn start(config: &NetcdfConfig, state: &Arc<MemoryState>) -> NetcdfEngine {
    NetcdfEngine::new_with_state("dap", config, Some(state.clone())).unwrap()
}

/// A server of both sfc runs, and what an engine that has opened them all
/// left in the state store at its shutdown.
fn served_before(leads: &[u32]) -> (TestServer, NetcdfConfig, Arc<MemoryState>) {
    let server = TestServer::new();
    publish(&server, &sfc_files(), true, None);
    let config = config(&server, "sfc", leads, SFC_VARIABLES);
    let state = Arc::new(MemoryState::default());
    let engine = start(&config, &state);
    engine.poll_once();
    assert_eq!(engine.raster_info().reference_times.len(), 2);
    engine.shutdown();
    assert!(state.json("dap").is_some());
    drop(engine);
    crate::remote::forget_origin(&server.url);
    server.take();
    (server, config, state)
}

/// Whether `requests` opened any file: read its metadata.
fn opens(requests: &[Request]) -> Vec<&str> {
    requests
        .iter()
        .map(|r| r.path.as_str())
        .filter(|path| path.contains(".dds") || path.contains(".das"))
        .collect()
}

/// The issue: the server answers every request 429 when the collection
/// starts. It serves the runs it served before the restart, built without
/// a request, `ready`, and a poll that is refused changes nothing. Once the
/// server answers, every field, level and series is what the files hold,
/// with no file opened again.
#[test]
fn a_restart_serves_while_the_server_throttles() {
    let _pool = crate::remote::tests::query_pool_shared();
    let (server, config, state) = served_before(&[0, 1, 2]);
    let _quick = ds_storage::test_util::quick_backoff(&server.url);
    server.throttle("");

    let cold = NetcdfEngine::new("dap", &config).unwrap();
    assert!(cold.raster_info().reference_times.is_empty());
    assert!(cold.data_age().is_none(), "without the state: no data");
    server.take();

    let engine = start(&config, &state);
    assert!(server.take().is_empty(), "built without a request");
    assert_eq!(engine.raster_info().times.len(), 6);
    assert_eq!(engine.raster_info().reference_times.len(), 2);
    assert!(engine.data_age().is_some());
    assert!(matches!(engine.live_health(), Some(LiveStatus::Ready)));

    let version = engine.content_version();
    let polled = engine.catalog.load().polled_at;
    engine.poll_once();
    assert!(server.take().iter().all(|r| r.status == 429));
    assert_eq!(engine.raster_info().times.len(), 6);
    assert_eq!(engine.content_version(), version);
    // Health counts from the last poll that succeeded, so a source that
    // stays out of reach degrades the collection as it always has.
    assert_eq!(engine.catalog.load().polled_at, polled);

    server.unthrottle();
    let (_dir, local) = local(&sfc_files(), "sfc", SFC_VARIABLES);
    assert_serve_alike(&engine, &local);
    engine.poll_once();
    let asked = server.take();
    assert!(opens(&asked).is_empty(), "{asked:#?}");
    assert_eq!(engine.content_version(), version);
    assert_eq!(engine.raster_info().times.len(), 6);
}

/// Pressure levels, their stored order and the levels' grid come back too.
#[test]
fn pressure_levels_are_restored() {
    let _pool = crate::remote::tests::query_pool_shared();
    let server = TestServer::new();
    publish(&server, &pl_files(), true, None);
    let config = config(&server, "pl", &[0, 1], "");
    let state = Arc::new(MemoryState::default());
    let engine = start(&config, &state);
    engine.poll_once();
    engine.shutdown();
    drop(engine);
    crate::remote::forget_origin(&server.url);
    server.take();
    let engine = start(&config, &state);
    let (_dir, local) = local(&pl_files(), "pl", "");
    assert_serve_alike(&engine, &local);
    assert!(opens(&server.take()).is_empty());
}

/// What changed upstream while the server was down is found by the first
/// poll: a file at another version is opened again and moves the content
/// version, one the catalogs no longer list is dropped, and the rest are
/// not opened.
#[test]
fn the_first_poll_finds_what_changed() {
    let (server, config, state) = served_before(&[0, 1, 2]);
    let (_, late) = slots();
    // Lead 02 of the newer run is gone, lead 01 is another file.
    let mut files = sfc_files();
    files.retain(|&(_, _, lead, slot)| (lead, slot) != (2, late));
    let mut listed = Vec::new();
    for &(fixture, family, lead, slot) in &files {
        let mut bytes = std::fs::read(testdata(fixture)).unwrap().len();
        if (lead, slot) == (1, late) {
            bytes += 5000;
        }
        let (dir, name) = place(family, lead, slot);
        listed.push((dir, name, bytes));
    }
    server.remove_opendap(&dataset("sfc", 2, late));
    catalogs(&server, &listed);

    let engine = start(&config, &state);
    let version = engine.content_version();
    assert_eq!(engine.raster_info().times.len(), 6);
    server.take();
    engine.poll_once();
    let asked = server.take();
    let changed = dataset("sfc", 1, late);
    assert!(
        !opens(&asked).is_empty() && opens(&asked).iter().all(|path| path.contains(&changed)),
        "{asked:#?}"
    );
    assert!(engine.content_version() > version);
    let runs = engine.get_instances();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].valid_times.len(), 2, "lead 02 is gone");
    assert_eq!(runs[0].valid_times.len(), 3);
}

/// A run published while the server was down is found, whole, and opened
/// by the first poll, though a cold start's first scan did not run.
#[test]
fn a_run_published_meanwhile_is_opened_by_the_first_poll() {
    let (early, _) = slots();
    let server = TestServer::new();
    let all = sfc_files();
    let old: Vec<Published> = all.iter().filter(|f| f.3 == early).copied().collect();
    publish(&server, &old, true, None);
    let config = config(&server, "sfc", &[0, 1, 2], SFC_VARIABLES);
    let state = Arc::new(MemoryState::default());
    let engine = start(&config, &state);
    engine.poll_once();
    engine.shutdown();
    drop(engine);

    publish(&server, &all, true, None);
    let engine = start(&config, &state);
    assert_eq!(engine.raster_info().reference_times.len(), 1);
    engine.poll_once();
    assert_eq!(engine.raster_info().reference_times.len(), 2);
    assert_eq!(engine.get_instances()[1].valid_times.len(), 3);
}

/// The current settings decide what a snapshot gives: another allowlist
/// refuses it, fewer leads or a window past its runs drop files, and
/// titles are the configuration's.
#[test]
fn a_restore_applies_the_current_settings() {
    let (server, before, state) = served_before(&[0, 1, 2]);
    let _quick = ds_storage::test_util::quick_backoff(&server.url);
    server.throttle("");
    let runs = |config: &NetcdfConfig| {
        let engine = start(config, &state);
        engine
            .get_instances()
            .iter()
            .map(|run| run.valid_times.len())
            .collect::<Vec<_>>()
    };
    assert_eq!(runs(&before), [3, 3]);
    let other = config(&server, "sfc", &[0, 1, 2], "variables = [\"x_wind_10m\"]");
    assert_eq!(runs(&other), [] as [usize; 0], "other variables");
    assert_eq!(runs(&config(&server, "sfc", &[0], SFC_VARIABLES)), [1, 1]);
    let one = NetcdfConfig {
        max_runs: 1,
        ..before.clone()
    };
    assert_eq!(runs(&one), [3]);
    let short = NetcdfConfig {
        time_window: Some("-PT3H".into()),
        ..before.clone()
    };
    assert_eq!(runs(&short), [3], "the older run left the window");
    let mut titled = before.clone();
    titled
        .titles
        .insert("air_temperature_2m".into(), "Titled".into());
    let engine = start(&titled, &state);
    assert_eq!(engine.raster_info().parameters[0].title, "Titled");

    let mut version = state.json("dap").unwrap();
    version["version"] = 99.into();
    state.put("dap", &version);
    assert_eq!(runs(&before), [] as [usize; 0], "another version");
}

/// The poll loop's writes follow the policy: the first poll with data
/// writes, an unchanged catalog does not write again, a restored one is
/// already written, and an engine without data leaves the snapshot alone.
#[test]
fn writes_follow_the_policy_and_keep_a_good_snapshot() {
    let (server, config, state) = served_before(&[0]);
    let engine = start(&config, &state);
    assert!(matches!(
        engine.write_state(false),
        Some(WriteOutcome::NotDue)
    ));
    engine.poll_once();
    assert!(matches!(
        engine.write_state(false),
        Some(WriteOutcome::NotDue)
    ));

    let empty = Arc::new(MemoryState::default());
    let engine = start(&config, &empty);
    assert!(matches!(
        engine.write_state(false),
        Some(WriteOutcome::Written { .. })
    ));
    assert!(matches!(
        engine.write_state(false),
        Some(WriteOutcome::NotDue)
    ));

    // Nothing to serve: nothing written over what the store holds.
    let _quick = ds_storage::test_util::quick_backoff(&server.url);
    server.throttle("");
    let held = state.json("dap").unwrap();
    let other = NetcdfConfig {
        variables: Some(vec!["x_wind_10m".into()]),
        ..config.clone()
    };
    let engine = start(&other, &state);
    assert!(engine.write_state(true).is_none());
    engine.shutdown();
    assert_eq!(state.json("dap").unwrap(), held);
}
