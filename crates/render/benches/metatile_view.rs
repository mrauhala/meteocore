//! A WMS viewport from cached meta-tiles to its PNG, on the server's
//! allocator. A target of its own: the allocator is the process's, and it
//! decides whether a large buffer is fresh pages on every render, so it would
//! change what the `metatile` bench measures.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use ds_core::map_engine::{OutputCrs, RasterTile, RasterValues};
use ds_core::web_mercator::{lat_to_y, lon_to_x, x_to_lon, y_to_lat};
use ds_render::{
    render_metatiled, BuiltinColormap, ImageFormat, LutColorMap, MetaTile, TileKeyPrefix,
    TilePixelCache,
};
use std::hint::black_box;

mod support;
use support::radar_tile;

// The server's allocator.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// A national composite in a larger view: echoes over a tenth of the frame,
/// a run of one colour every few pixels, and nodata everywhere else.
fn sparse_tile(bbox: [f64; 4], frame: [f64; 4], width: u32, height: u32) -> RasterTile {
    let [west, south, east, north] = bbox;
    let mut tile = radar_tile(width, height);
    let centre = [(west + east) / 2.0, (south + north) / 2.0];
    // The middle third of the frame each way.
    let inside = |axis: usize| {
        let third = (frame[axis + 2] - frame[axis]) / 3.0;
        (frame[axis] + third..frame[axis + 2] - third).contains(&centre[axis])
    };
    if !(inside(0) && inside(1)) {
        if let RasterValues::U8 { data, .. } = &mut tile.values {
            data.fill(0);
        }
    }
    tile
}

/// A mostly transparent full-screen PNG from cached tiles: the whole render,
/// and the part of it `render_phase_seconds` reports as `palette` and `encode`. Work can
/// move between the two, such as the first touch of a buffer one of them
/// allocates, so compare both. The two larger buffers are fresh pages on
/// every render under the server's allocator, which this bench runs on.
fn bench_view_png(c: &mut Criterion) {
    let colormap = LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 60.0);
    let prefix = TileKeyPrefix {
        layer: "radar".into(),
        parameter: None,
        style: "default".into(),
        time: None,
        z: None,
        reference_time: None,
        content_version: 1,
    };
    let mut group = c.benchmark_group("metatile_view_png_warm");
    for (width, height) in [(768u32, 1500u32), (1640, 2247), (3640, 1650)] {
        let (x, y) = (lon_to_x(25.0), lat_to_y(62.5));
        let (dx, dy) = (f64::from(width) * 450.0, f64::from(height) * 450.0);
        let bbox = [
            x_to_lon(x - dx),
            y_to_lat(y - dy),
            x_to_lon(x + dx),
            y_to_lat(y + dy),
        ];
        let cache = TilePixelCache::new(256);
        let render = || {
            let image = render_metatiled(
                bbox,
                &OutputCrs::WebMercator,
                width,
                height,
                &prefix,
                &colormap,
                ImageFormat::Png,
                None,
                &cache,
                |tile, w, h, _| Ok(sparse_tile(tile, bbox, w, h)),
            )
            .unwrap();
            let MetaTile::Image { bytes, stats } = image else {
                panic!("no image");
            };
            black_box(bytes);
            stats
        };
        render();
        group.throughput(Throughput::Elements(u64::from(width * height)));
        group.bench_function(format!("total/{width}x{height}"), |b| b.iter(render));
        group.bench_function(format!("encode/{width}x{height}"), |b| {
            b.iter_custom(|n| {
                (0..n)
                    .map(|_| {
                        let stats = render();
                        stats.palette + stats.encode
                    })
                    .sum()
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_view_png);
criterion_main!(benches);
