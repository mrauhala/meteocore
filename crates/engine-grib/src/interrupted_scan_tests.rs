//! What a poll that panicked leaves behind: the poll loop starts again on
//! the same engine (`ds_poll::supervise`), so neither a poisoned lock nor a
//! half-made scan may fail or starve what follows.

use super::*;
use crate::test_support::{message, TestSource};
use std::panic::{catch_unwind, AssertUnwindSafe};

fn write_step(source: &TestSource, step: u32) {
    source.write(
        &format!("f{step:03}"),
        &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
        step,
    );
}

fn steps(engine: &GribEngine) -> usize {
    engine.raster_info().times.len()
}

/// A panic while the scan's and the requests' locks are held poisons them:
/// the next scan still finds the new step, and requests are answered.
#[test]
fn a_poisoned_lock_fails_neither_the_next_scan_nor_requests() {
    let source = TestSource::new();
    write_step(&source, 0);
    let engine = GribEngine::new("poisoned", &source.config()).unwrap();
    let held = catch_unwind(AssertUnwindSafe(|| {
        let _discovery = engine.source.discovery.write();
        let _metadata = engine.source.param_meta.write();
        let _known = engine.source.known_indexes.lock();
        let _evicted = engine.source.evicted_indexes.lock();
        let _settled = engine.source.settled_prefixes.lock();
        let _publication = engine.source.publication.lock();
        panic!("a malformed file");
    }));
    assert!(held.is_err());
    assert!(engine.source.discovery.is_poisoned());

    assert_eq!(steps(&engine), 1);
    write_step(&source, 1);
    engine.scan_once().unwrap();
    assert_eq!(steps(&engine), 2);
}

/// A scan that panics after it marked its index files known, before it
/// published them, forgets them: the next scan reads them again, instead of
/// skipping their steps for good.
#[test]
fn a_scan_that_panics_before_publishing_is_made_again() {
    let source = TestSource::new();
    write_step(&source, 0);
    let engine = GribEngine::new("unpublished", &source.config()).unwrap();
    write_step(&source, 1);

    let previous = engine.source.catalog.load_full();
    let scan = catch_unwind(AssertUnwindSafe(|| {
        let _undo = UnpublishedScan {
            source: &engine.source,
            previous: &previous,
        };
        let mut known = engine.source.known_indexes.lock().unwrap();
        let version = *known.values().next().unwrap();
        known.insert("f001.idx".into(), version);
        drop(known);
        engine.source.catalog.store(Arc::new(Catalog::default()));
        panic!("an absurd step");
    }));
    assert!(scan.is_err());
    assert_eq!(engine.source.known_indexes.lock().unwrap().len(), 1);

    engine.scan_once().unwrap();
    assert_eq!(steps(&engine), 2);
}
