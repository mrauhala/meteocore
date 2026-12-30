//! [`UnstructuredGrid::heap_bytes`] against the heap a grid holds, measured
//! with a counting allocator. One test: every thread's allocations count.

use ds_core::heap::Counting;
use ds_core::resample::UnstructuredGrid;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_grid_holds_what_it_reports() {
    let (lon, lat): (Vec<f32>, Vec<f32>) = (0..10_000)
        .map(|k| ((k % 100) as f32 * 0.1, 50.0 + (k / 100) as f32 * 0.1))
        .unzip();
    let before = Counting::live();
    let grid = UnstructuredGrid::new(&lon, &lat, 0.05).unwrap();
    let held = (Counting::live() - before) as f64;
    let reported = grid.heap_bytes() as f64;
    assert!(
        (reported - held).abs() <= 0.25 * held,
        "reported {reported}, held {held}"
    );
}
