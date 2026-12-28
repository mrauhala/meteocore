//! What repeated EDR queries over one STAC window cost (#1418): a window a
//! full `max_files` catalog cannot keep is not listed, a cut one is listed
//! once, and a listing ends at its request's deadline, the next request
//! going on from where it stopped.

use super::*;
use crate::stac::ListingLimits;

const PAGE: usize = stac::STAC_PAGE_LIMIT as usize;

/// A STAC API serving its items in pages, filtered by `datetime`.
fn paged() -> MockOptions {
    MockOptions {
        filter_datetime: true,
        paged: true,
        sized: true,
        ..MockOptions::default()
    }
}

fn engine_on(mock: &MockStac, max_files: Option<usize>, limits: ListingLimits) -> GeoTiffEngine {
    let (items_url, allowlist) = (mock.items_url.clone(), mock.allowlist.clone());
    let mut engine = stac_engine_with(items_url, allowlist, 0, max_files);
    let StoreMode::RemoteStac { client } = &mut engine.store_mode else {
        unreachable!("a STAC engine")
    };
    client.set_listing_limits(limits);
    engine
}

fn pages_at_most(max_pages: u32) -> ListingLimits {
    ListingLimits {
        max_pages,
        ..ListingLimits::default()
    }
}

fn after(wait: Duration) -> Option<std::time::Instant> {
    Some(std::time::Instant::now() + wait)
}

fn is_not_found(result: Result<CoverageResponse, DataServerError>) -> bool {
    matches!(result, Err(DataServerError::LocationNotFound(_)))
}

fn is_past_deadline(result: Result<CoverageResponse, DataServerError>) -> bool {
    matches!(result, Err(DataServerError::DeadlineExceeded))
}

/// The issue's probe: a full `max_files` catalog queried for a window older
/// than all it keeps. Its trim drops whatever the listing finds, so the
/// answer is no data, as before, and no query lists the window. A slot an
/// item gone from its host leaves free is one the window can fill.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_a_full_catalog_cannot_keep_is_not_listed() {
    let mock = mock_stac_with(30, paged()).await;
    let times = mock.times.clone();
    let engine = Arc::new(engine_on(&mock, Some(10), ListingLimits::default()));
    let newest = (times[20], times[29]);
    query_position(&engine, newest).await.expect("the newest");
    assert_eq!(pages(&mock), 1);

    let oldest = (times[0], times[9]);
    for _ in 0..3 {
        assert!(is_not_found(query_position(&engine, oldest).await));
    }
    assert_eq!(pages(&mock), 1, "never listed");
    assert_eq!(engine.catalog.load().entries.len(), 10);

    let catalog = engine.catalog.load_full();
    let health = catalog.entries[&times[25]].health().expect("remote");
    health.refused(ds_storage::RangeRefusal::NotFound);
    let response = query_position(&engine, oldest).await.expect("one fits");
    assert_eq!(series_times(response), [times[9]]);
    assert_eq!(pages(&mock), 2);
}

/// A window a cap cuts is listed once, with and without `max_files`. Until
/// the cut is forgotten, it and a window holding it get the same 400 without
/// a listing. Then one listing tries again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_window_is_listed_once() {
    for max_files in [None, Some(10)] {
        let mock = mock_stac_with(PAGE + 2, paged()).await;
        let times = mock.times.clone();
        let mut engine = Arc::new(engine_on(&mock, max_files, pages_at_most(1)));
        let window = (times[1], times[PAGE + 1]);
        for _ in 0..3 {
            expect_too_large(query_position(&engine, window).await, "did not finish");
        }
        let wider = (times[0], times[PAGE + 1]);
        expect_too_large(query_position(&engine, wider).await, "did not finish");
        assert_eq!(pages(&mock), 1, "{max_files:?}: listed once");
        assert_eq!(stac_failures(&engine), 0, "the STAC API did not fail");

        let narrower = (times[1], times[5]);
        query_position(&engine, narrower).await.expect("it fits");
        assert_eq!(pages(&mock), 2);

        let fresh = engine_on(&mock, max_files, pages_at_most(1));
        engine = Arc::new(fresh);
        expect_too_large(query_position(&engine, window).await, "did not finish");
        Arc::get_mut(&mut engine)
            .expect("no query is running")
            .listings
            .set_remember(Duration::ZERO);
        expect_too_large(query_position(&engine, window).await, "did not finish");
        assert_eq!(pages(&mock), 4, "listed again once forgotten");
    }
}

/// A listing ends at its request's deadline with the host still holding a
/// page, and with it the query, whose task holds the EDR query slot. The
/// next query goes on from that page and answers the whole window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listing_stops_at_the_deadline_and_the_next_query_goes_on() {
    let items_gate = Arc::new(tokio::sync::Semaphore::new(1));
    let options = MockOptions {
        items_gate: Some(Arc::clone(&items_gate)),
        ..paged()
    };
    let count = 2 * PAGE + 1;
    let mock = mock_stac_with(count, options).await;
    let times = mock.times.clone();
    let engine = Arc::new(engine_on(&mock, None, ListingLimits::default()));
    let window = Some((times[0], times[count - 1]));

    // As api-edr's executor does: the slot's permit lives in the task.
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = Arc::clone(&slots).try_acquire_owned().unwrap();
    let query = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move {
            let _permit = permit;
            query_position_at(&engine, window, after(Duration::from_secs(1))).await
        }
    });
    until_requests(&mock, 2, pages).await;
    let slot = tokio::time::timeout(Duration::from_secs(5), slots.acquire()).await;
    assert!(slot.is_ok(), "the slot is free with the page still held");
    assert!(is_past_deadline(query.await.unwrap()));
    assert!(engine.catalog.load().entries.is_empty(), "not installed");
    assert_eq!(stac_failures(&engine), 0, "the host answered a page");

    items_gate.close();
    let response = query_position_at(&engine, window, after(Duration::from_secs(30)))
        .await
        .expect("the listing ends");
    assert_eq!(series_times(response), times, "with the first page's items");
    assert_eq!(pages(&mock), 2 + 2, "the held page and the last one");
}

/// The caps count over all the requests of one listing, so a window past
/// them is found cut however short each request is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_cap_counts_over_the_requests_of_a_listing() {
    let items_gate = Arc::new(tokio::sync::Semaphore::new(1));
    let options = MockOptions {
        items_gate: Some(Arc::clone(&items_gate)),
        ..paged()
    };
    let count = 2 * PAGE + 1;
    let mock = mock_stac_with(count, options).await;
    let engine = Arc::new(engine_on(&mock, None, pages_at_most(2)));
    let window = (mock.times[0], mock.times[count - 1]);

    let stopped = query_position_at(&engine, Some(window), after(Duration::from_secs(1)));
    assert!(is_past_deadline(stopped.await));
    assert_eq!(pages(&mock), 2);
    items_gate.close();
    expect_too_large(query_position(&engine, window).await, "did not finish");
    assert_eq!(pages(&mock), 3, "one more page reaches the cap of two");
}

/// A host may refuse the link a stopped listing kept, such as a page token
/// that ran out. The next query then lists from the first page.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listing_whose_link_ran_out_starts_again() {
    let items_gate = Arc::new(tokio::sync::Semaphore::new(1));
    let stale_link = Arc::new(AtomicBool::new(false));
    let options = MockOptions {
        items_gate: Some(Arc::clone(&items_gate)),
        stale_link: Some(Arc::clone(&stale_link)),
        ..paged()
    };
    let count = PAGE + 1;
    let mock = mock_stac_with(count, options).await;
    let times = mock.times.clone();
    let engine = Arc::new(engine_on(&mock, None, ListingLimits::default()));
    let window = Some((times[0], times[count - 1]));

    let stopped = query_position_at(&engine, window, after(Duration::from_secs(1)));
    assert!(is_past_deadline(stopped.await));
    stale_link.store(true, Ordering::SeqCst);
    items_gate.close();
    let response = query_position_at(&engine, window, None)
        .await
        .expect("listed from the first page");
    assert_eq!(series_times(response), times);
    assert_eq!(pages(&mock), 2 + 3, "the refused page, then both");
}

/// Queries over one window at once share its listing, and one waiting for
/// it waits no longer than its own deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queries_over_one_window_share_its_listing() {
    let items_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let options = MockOptions {
        items_gate: Some(Arc::clone(&items_gate)),
        ..paged()
    };
    let mock = mock_stac_with(3, options).await;
    let times = mock.times.clone();
    let engine = Arc::new(engine_on(&mock, None, ListingLimits::default()));
    let window = Some((times[0], times[2]));
    let query = |wait: u64| {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            query_position_at(&engine, window, after(Duration::from_secs(wait))).await
        })
    };

    let first = query(30);
    until_requests(&mock, 1, pages).await;
    let second = query(30);
    let short = tokio::time::timeout(Duration::from_secs(10), query(1)).await;
    assert!(is_past_deadline(
        short.expect("ends at its deadline").unwrap()
    ));
    items_gate.close();
    for query in [first, second] {
        let response = query.await.unwrap().expect("the window is listed");
        assert_eq!(series_times(response), times);
    }
    assert_eq!(pages(&mock), 1, "one listing");
}

/// A host that stops answering is a failure of the STAC API though the
/// deadline ends the wait before the page's own timeouts: the circuit breaker
/// opens. A wait shorter than that says nothing and counts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_stops_answering_opens_the_circuit_breaker() {
    let options = MockOptions {
        items_gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
        ..paged()
    };
    let mock = mock_stac_with(3, options).await;
    let window = Some((mock.times[0], mock.times[2]));
    let threshold = STAC_CIRCUIT_BREAKER_THRESHOLD as usize;

    let engine = Arc::new(engine_on(&mock, None, ListingLimits::default()));
    let short = query_position_at(&engine, window, after(Duration::from_millis(200)));
    assert!(is_past_deadline(short.await));
    assert_eq!(stac_failures(&engine), 0);

    let limits = ListingLimits {
        stalled_page: Duration::from_millis(50),
        ..ListingLimits::default()
    };
    let engine = Arc::new(engine_on(&mock, None, limits));
    for _ in 0..threshold {
        let query = query_position_at(&engine, window, after(Duration::from_millis(200)));
        assert!(is_past_deadline(query.await));
    }
    assert_eq!(stac_failures(&engine), STAC_CIRCUIT_BREAKER_THRESHOLD);
    let listed = pages(&mock);
    failure(query_position_at(&engine, window, after(Duration::from_secs(5))).await);
    assert_eq!(pages(&mock), listed, "an open breaker lists nothing");
}
