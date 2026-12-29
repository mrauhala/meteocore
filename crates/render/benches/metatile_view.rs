//! A WMS viewport from meta-tiles to its pixels or its PNG, on the server's
//! allocator. A target of its own: the allocator is the process's, and it
//! decides whether a large buffer is fresh pages on every render, so it would
//! change what the `metatile` bench measures.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use ds_core::map_engine::{OutputCrs, RasterTile, RasterValues};
use ds_render::{
    assemble_metatiled, render_metatiled, BuiltinColormap, ColorMap, ImageFormat, LutColorMap,
    MetaTile, MetaTilePixels, MetaTileStats, TilePixelCache,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

mod support;
use support::{field_frame, radar_tile, tile_prefix, view_bbox};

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

/// One layer of a view: its colours, and its tile of a WGS84 bbox.
struct Layer {
    colormap: LutColorMap,
    tile: fn(bbox: [f64; 4], frame: [f64; 4], width: u32, height: u32) -> RasterTile,
}

fn radar() -> Layer {
    Layer {
        colormap: LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 60.0),
        tile: sparse_tile,
    }
}

/// A continuous-tone layer, every pixel with data and over 256 colours.
fn field() -> Layer {
    Layer {
        colormap: LutColorMap::from_builtin(BuiltinColormap::Temperature, -90.0, 50.0),
        tile: |_, _, width, height| field_frame(width, height),
    }
}

/// The view's PNG from `cache`, and its phase times.
fn render_png(
    layer: &Layer,
    (width, height): (u32, u32),
    background: Option<[u8; 3]>,
    cache: &TilePixelCache,
) -> (Vec<u8>, MetaTileStats) {
    let bbox = view_bbox(width, height);
    let image = render_metatiled(
        bbox,
        &OutputCrs::WebMercator,
        width,
        height,
        &tile_prefix(),
        &layer.colormap as &dyn ColorMap,
        ImageFormat::Png,
        background,
        cache,
        |tile, w, h, _| Ok((layer.tile)(tile, bbox, w, h)),
    )
    .unwrap();
    let MetaTile::Image { bytes, stats } = image else {
        panic!("no image");
    };
    (bytes, stats)
}

/// A mostly transparent full-screen PNG from cached tiles: the whole render,
/// and the part of it `render_phase_seconds` reports as `palette` and `encode`. Work can
/// move between the two, such as the first touch of a buffer one of them
/// allocates, so compare both. The two larger buffers are fresh pages on
/// every render under the server's allocator, which this bench runs on.
///
/// `total_background` fills the background a line at a time, and
/// `total_field` has over 256 colours, so its view is assembled whole after
/// all and encoded as RGBA.
fn bench_view_png(c: &mut Criterion) {
    let radar = radar();
    let mut group = c.benchmark_group("metatile_view_png_warm");
    for size @ (width, height) in [(768u32, 1500u32), (1640, 2247), (3640, 1650)] {
        let cache = TilePixelCache::new(256);
        let render = || {
            let (bytes, stats) = render_png(&radar, size, None, &cache);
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
    for (name, layer, background, size @ (width, height)) in [
        (
            "total_background",
            &radar,
            Some([255, 255, 255]),
            (1640u32, 2247u32),
        ),
        ("total_field", &field(), None, (2560, 1440)),
    ] {
        let cache = TilePixelCache::new(256);
        render_png(layer, size, background, &cache);
        group.throughput(Throughput::Elements(u64::from(width * height)));
        group.bench_function(format!("{name}/{width}x{height}"), |b| {
            b.iter(|| render_png(layer, size, background, &cache))
        });
    }
    group.finish();
}

/// The whole RGBA view from cached tiles, which several layers, JPEG and WebP
/// still build: the `metatile` bench's assembly, on the server's allocator.
/// There the buffer is fresh pages on every render, and most of the time is
/// their first touch.
fn bench_full_buffer(c: &mut Criterion) {
    let colormap = radar().colormap;
    let prefix = tile_prefix();
    let mut group = c.benchmark_group("metatile_assembly_warm_jemalloc");
    for (width, height) in [(1640u32, 2247u32), (2560, 1440)] {
        let bbox = view_bbox(width, height);
        let cache = TilePixelCache::new(256);
        let assemble = || {
            let pixels = assemble_metatiled(
                bbox,
                &OutputCrs::WebMercator,
                width,
                height,
                &prefix,
                &colormap,
                &cache,
                |_, w, h, _| Ok(radar_tile(w, h)),
            )
            .unwrap();
            let MetaTilePixels::Image { view, .. } = pixels else {
                panic!("no image");
            };
            view.into_rgba()
        };
        assemble();
        group.throughput(Throughput::Elements(u64::from(width * height)));
        group.bench_function(format!("{width}x{height}"), |b| {
            b.iter(|| black_box(assemble()))
        });
    }
    group.finish();
}

/// A view none of whose tiles is cached: colourise each, fill the cache,
/// assemble and encode. Everything but the engine's read, whose time the
/// render reports.
fn bench_view_png_cold(c: &mut Criterion) {
    let mut group = c.benchmark_group("metatile_view_png_cold");
    for (name, layer, size @ (width, height)) in [
        ("radar", radar(), (1640u32, 2247u32)),
        ("field", field(), (768, 1500)),
    ] {
        group.throughput(Throughput::Elements(u64::from(width * height)));
        group.bench_function(format!("{name}/{width}x{height}"), |b| {
            b.iter_custom(|n| {
                let mut total = Duration::ZERO;
                for _ in 0..n {
                    let cache = TilePixelCache::new(256);
                    let start = Instant::now();
                    let (bytes, stats) = render_png(&layer, size, None, &cache);
                    total += start.elapsed() - stats.engine;
                    assert_eq!(stats.misses, stats.tiles);
                    black_box(bytes);
                }
                total
            })
        });
    }
    group.finish();
}

/// Four requests at once for one view none of whose tiles is cached, as
/// clients opening a new frame send: until the last has its PNG. They render
/// each tile once between them (#512).
fn bench_concurrent_cold(c: &mut Criterion) {
    const REQUESTS: usize = 4;
    let layer = field();
    let size @ (width, height) = (768u32, 1500u32);
    let mut group = c.benchmark_group("metatile_view_png_cold_concurrent");
    group.throughput(Throughput::Elements(u64::from(width * height)));
    group.bench_function(format!("field/{width}x{height}/{REQUESTS}"), |b| {
        b.iter_batched(
            || TilePixelCache::new(256),
            |cache| {
                std::thread::scope(|scope| {
                    for _ in 0..REQUESTS {
                        scope.spawn(|| black_box(render_png(&layer, size, None, &cache)));
                    }
                });
                cache
            },
            criterion::BatchSize::PerIteration,
        )
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_view_png,
    bench_full_buffer,
    bench_view_png_cold,
    bench_concurrent_cold
);
criterion_main!(benches);
