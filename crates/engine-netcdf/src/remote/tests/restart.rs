//! A collection read by HTTP range across a restart
//! ([`crate::catalog_state`]): its files are listed at once and opened by
//! the first read of a field, or by the first poll the server answers.

use ds_core::health::LiveStatus;

use super::*;
use crate::catalog_state::tests::MemoryState;

fn start(server: &TestServer, extra: &str, state: &Arc<MemoryState>) -> NetcdfEngine {
    NetcdfEngine::build(
        "remote",
        &config(server, extra),
        TUNING,
        Some(state.clone()),
    )
    .unwrap()
}

/// What an engine over `server` left at its shutdown, the process's caches
/// of its files dropped as a restart drops them.
fn stopped(server: &TestServer, extra: &str) -> Arc<MemoryState> {
    let state = Arc::new(MemoryState::default());
    let engine = start(server, extra, &state);
    engine.poll_once();
    assert_eq!(engine.times(), [at(LEAD_0), at(LEAD_1)]);
    engine.shutdown();
    drop(engine);
    forget_origin(&server.url);
    server.take();
    state
}

/// While the server answers 429 the restarted collection lists its times
/// and is `ready`, and a field read is an error, never nodata.
#[test]
fn a_restart_lists_its_files_while_the_server_throttles() {
    let server = server();
    let state = stopped(&server, "");
    let _quick = ds_storage::test_util::quick_backoff(&server.url);
    server.throttle("");
    let engine = start(&server, "", &state);
    assert!(server.take().is_empty(), "built without a request");
    assert_eq!(engine.times(), [at(LEAD_0), at(LEAD_1)]);
    assert_eq!(engine.raster_info().reference_times, [at(RUN)]);
    assert!(matches!(engine.live_health(), Some(LiveStatus::Ready)));
    let refused = render_within(&engine, 300, LEAD_0, "air_temperature_2m").unwrap_err();
    assert!(refused.class().is_transient(), "{refused:?}");
}

/// A restored file's field is drawn as the file holds it, without waiting
/// for a poll. The poll then opens the files under the ids they were
/// restored with: nothing cached is lost and the content version stays.
#[test]
fn a_restored_file_is_opened_by_a_read_or_the_first_poll() {
    let server = server();
    let state = stopped(&server, "");
    let engine = start(&server, "", &state);
    let version = engine.content_version();
    let drawn = render(&engine, LEAD_0, "air_temperature_2m").unwrap();
    let local = local();
    assert_eq!(drawn, render(&local, LEAD_0, "air_temperature_2m").unwrap());
    server.take();

    engine.poll_once();
    let polled = server.take();
    // The sentinels' checks, and lead 01's open; of lead 00
    // only the blocks its read did not fetch.
    let headed = |lead| {
        let path = key(slot(), lead);
        polled.iter().any(|r| r.method == "HEAD" && r.path == path)
    };
    assert!(headed(0) && !headed(1), "{polled:#?}");
    assert!(
        gets(&polled)
            .iter()
            .all(|r| r.path == key(slot(), 1) || r.range.is_some_and(|(start, _)| start > 0)),
        "{polled:#?}"
    );
    let awaiting = |engine: &NetcdfEngine| {
        let catalog = engine.catalog.load();
        catalog
            .runs
            .values()
            .flat_map(|run| run.steps.values())
            .filter(|step| step.file.reader.awaits_open())
            .count()
    };
    assert_eq!(awaiting(&engine), 0, "every file is open");
    assert_eq!(engine.content_version(), version);
    let decodes = engine.field_decodes();
    render(&engine, LEAD_0, "air_temperature_2m").unwrap();
    assert_eq!(engine.field_decodes(), decodes, "the field is still cached");
    for parameter in ["air_temperature_2m", "wind_speed_of_gust"] {
        assert_eq!(
            render(&engine, LEAD_1, parameter).unwrap(),
            render(&local, LEAD_1, parameter).unwrap()
        );
    }
    server.take();
    engine.poll_once();
    assert!(gets(&server.take()).is_empty(), "opened once");
}

/// A file replaced while the server was down is never read as the old one:
/// a read before the poll is conditional and fails, and the poll reads the
/// new file.
#[test]
fn a_file_replaced_meanwhile_is_read_again() {
    for read_first in [false, true] {
        let server = server();
        let state = stopped(&server, "");
        server.put(
            &key(slot(), 0),
            retimed(fixture(0), &[(LEAD_0, "2026-10-15T09:00:00Z")]),
            old() + chrono::Duration::minutes(5),
        );
        let engine = start(&server, "", &state);
        let version = engine.content_version();
        if read_first {
            let replaced = render(&engine, LEAD_0, "air_temperature_2m");
            assert!(
                matches!(replaced, Err(DataServerError::ResourceExhausted)),
                "{replaced:?}"
            );
        }
        engine.poll_once();
        assert!(engine.content_version() > version);
        assert!(
            engine
                .raster_info()
                .times
                .contains(&at("2026-10-15T09:00:00Z")),
            "{:?}",
            engine.raster_info().times
        );
    }
}

/// Found through a catalog, the files' own versions and the catalog's are
/// both restored: the first poll looks every file up there and HEADs none.
#[test]
fn a_catalog_checks_restored_files_without_a_head() {
    let server = server();
    let catalog = put_catalogs(&server);
    let state = stopped(&server, &catalog);
    let engine = start(&server, &catalog, &state);
    assert!(server.take().is_empty());
    assert_eq!(engine.times(), [at(LEAD_0), at(LEAD_1)]);
    let version = engine.content_version();
    engine.poll_once();
    let polled = server.take();
    assert!(polled.iter().all(|r| r.method != "HEAD"), "{polled:#?}");
    assert_eq!(engine.times(), [at(LEAD_0), at(LEAD_1)]);
    assert_eq!(engine.content_version(), version);
    // And the state it writes next still holds the catalog's versions.
    engine.shutdown();
    let held = state.json("remote").unwrap();
    assert!(held["files"][0]["listed"].is_object(), "{held}");
}
