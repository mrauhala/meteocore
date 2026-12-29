//! [`ds_mvt::encode_memory`] against what [`ds_mvt::encode_tile`] allocates
//! at its peak (#1611). One test in its own binary: the allocator counts the
//! whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use ds_core::feature::{Feature, Geometry, PropertyValue};
use ds_mvt::{encode_memory, encode_tile, TileEncodeOptions, TmsKind};

/// `ds_core::heap::Counting` keeps no high-water mark.
struct Peak;

static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn grew(bytes: usize) {
    let live = LIVE.fetch_add(bytes as isize, Ordering::Relaxed) + bytes as isize;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call forwards to `System` with the caller's arguments; the
// counters are bookkeeping only. The default `realloc` allocates, copies and
// frees through these, which counts both buffers as a moving one holds them.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: `ptr` came from this allocator, so from `System`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Peak = Peak;

fn ring(n: usize, x: f64, radius: f64) -> Vec<[f64; 2]> {
    (0..n)
        .map(|i| {
            let angle = i as f64 / n as f64 * std::f64::consts::TAU;
            // Jagged, so no vertex is dropped as redundant.
            let r = radius * (1.0 - 0.2 * (i % 2) as f64);
            [x + r * angle.cos(), r * angle.sin()]
        })
        .collect()
}

fn features(n: usize, geometry: impl Fn(usize) -> Geometry, properties: usize) -> Vec<Feature> {
    (0..n)
        .map(|i| Feature {
            id: i.to_string(),
            geometry: Arc::new(geometry(i)),
            properties: Arc::new(
                (0..properties)
                    .map(|p| {
                        let value = match p % 3 {
                            0 => PropertyValue::String(format!("value {p} of feature {i}")),
                            1 => PropertyValue::Float((i * 100 + p) as f64 + 0.5),
                            _ => PropertyValue::List(vec![PropertyValue::String(format!(
                                "item {p} of feature {i}"
                            ))]),
                        };
                        (format!("property_{p}"), value)
                    })
                    .collect(),
            ),
            related: Vec::new(),
        })
        .collect()
}

#[test]
fn the_estimate_covers_the_encode() {
    let polygon = |vertices: usize| {
        move |i: usize| Geometry::Polygon {
            exterior: ring(vertices, (i % 300) as f64 - 150.0, 20.0),
            holes: Vec::new(),
        }
    };
    let cases = [
        // Just past a power of two, where a doubling buffer is emptiest.
        ("one large polygon", features(1, polygon(530_000), 2)),
        ("many polygons", features(2000, polygon(300), 4)),
        (
            "many rings",
            features(
                4,
                |i| Geometry::MultiPolygon {
                    polygons: (0..5000)
                        .map(|p| (ring(20, i as f64 * 20.0 + p as f64 / 500.0, 5.0), vec![]))
                        .collect(),
                },
                1,
            ),
        ),
        (
            "points",
            features(
                20_000,
                |i| Geometry::Point {
                    x: (i % 340) as f64 - 170.0,
                    y: (i % 130) as f64 - 65.0,
                },
                9,
            ),
        ),
        (
            "bare points",
            features(20_000, |_| Geometry::Point { x: 1.0, y: 1.0 }, 0),
        ),
    ];
    let opts = TileEncodeOptions::new("layer", TmsKind::WebMercatorQuad);
    for (name, features) in cases {
        let estimate = encode_memory(&features);
        let before = LIVE.load(Ordering::SeqCst);
        PEAK.store(before, Ordering::SeqCst);
        let tile = encode_tile(&features, [-180.0, -85.0, 180.0, 85.0], &opts).unwrap();
        let peak = (PEAK.load(Ordering::SeqCst) - before) as u64;
        let ratio = estimate as f64 / peak as f64;
        println!(
            "{name}: tile {} B, peak {peak}, estimate {estimate}, {ratio:.2}",
            tile.len()
        );
        assert!(
            (1.0..=3.0).contains(&ratio),
            "{name}: estimated {estimate} B, held {peak} B"
        );
    }
}
