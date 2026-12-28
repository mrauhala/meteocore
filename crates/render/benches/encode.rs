//! The two halves of a GetMap's `encode` phase, each from memory: colouring
//! an engine's values, and writing the RGBA image as PNG, JPEG or WebP. On
//! the server's allocator.
//!
//! Two kinds of image: a mostly transparent radar frame of under 256 colours,
//! and a continuous-tone field of many.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use ds_core::map_engine::{RasterTile, RasterValues};
use ds_render::{
    builtin_palette, encode_rgba, render_tile_rgba, ColorMap, ImageFormat, Interpolation,
    LinearColorMap, LutColorMap, Palette,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

mod support;
use support::{field_frame, radar_frame};

// The server's allocator.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// The colormap a style naming `palette` gets, or that palette's stops as
/// discrete classes.
fn colormap(palette: &str, (min, max): (f64, f64), interpolation: Interpolation) -> LutColorMap {
    let stops = builtin_palette(palette).unwrap().stops.clone();
    LutColorMap::from_palette(&Palette::new("bench", stops, interpolation), min, max)
}

const DBZ: (f64, f64) = (-32.0, 60.0);
const CELSIUS: (f64, f64) = (-90.0, 50.0);

/// The same samples boxed, as engines without a compact form give them.
fn boxed(tile: &RasterTile) -> RasterTile {
    let pixels = (tile.width * tile.height) as usize;
    RasterTile {
        width: tile.width,
        height: tile.height,
        values: RasterValues::F64((0..pixels).map(|i| tile.values.value_at(i)).collect()),
    }
}

/// `render_tile_rgba` per form of the values: a meta-tile with linear and
/// step colours, then a whole direct render. `f32_inline_stops` is a style
/// with its own `color_stops`, which are searched for every pixel.
fn bench_colorize(c: &mut Criterion) {
    let mut group = c.benchmark_group("colorize");
    let mut bench = |name: &str, tile: &RasterTile, colormap: &dyn ColorMap| {
        let (width, height) = (tile.width, tile.height);
        group.throughput(Throughput::Elements(u64::from(width * height)));
        group.bench_function(format!("{name}/{width}x{height}"), |b| {
            b.iter(|| render_tile_rgba(black_box(tile), colormap).unwrap())
        });
    };
    let radar = radar_frame(256, 256);
    let field = field_frame(256, 256);
    let field_f64 = boxed(&field);
    for (kind, interpolation) in [
        ("linear", Interpolation::Linear),
        ("step", Interpolation::Step),
    ] {
        let dbz = colormap("radar_dbz", DBZ, interpolation);
        let celsius = colormap("temperature", CELSIUS, interpolation);
        bench(&format!("u8_{kind}"), &radar, &dbz);
        bench(&format!("f32_{kind}"), &field, &celsius);
        bench(&format!("f64_{kind}"), &field_f64, &celsius);
    }
    let stops = builtin_palette("temperature").unwrap().stops.clone();
    bench("f32_inline_stops", &field, &LinearColorMap::new(stops));

    let dbz = colormap("radar_dbz", DBZ, Interpolation::Linear);
    bench("u8_linear", &radar_frame(2560, 1440), &dbz);
}

fn radar_rgba(width: u32, height: u32) -> Vec<u8> {
    let dbz = colormap("radar_dbz", DBZ, Interpolation::Linear);
    render_tile_rgba(&radar_frame(width, height), &dbz).unwrap()
}

fn field_rgba(width: u32, height: u32) -> Vec<u8> {
    let celsius = colormap("temperature", CELSIUS, Interpolation::Linear);
    render_tile_rgba(&field_frame(width, height), &celsius).unwrap()
}

/// `encode_rgba` of an image in memory. It paints the background into the
/// image, so each encode gets a fresh copy, which is not timed.
fn bench_encoders(c: &mut Criterion) {
    let white = Some([255, 255, 255]);
    let png = ImageFormat::Png;
    let jpeg = ImageFormat::Jpeg { quality: 85 };
    let webp_lossless = ImageFormat::Webp { quality: 100 };
    let webp_lossy = ImageFormat::Webp { quality: 80 };
    type Image = fn(u32, u32) -> Vec<u8>;
    let radar: Image = radar_rgba;
    let field: Image = field_rgba;
    for (group, name, image, format, background, (width, height)) in [
        ("encode_png", "radar", radar, png, None, (256u32, 256u32)),
        ("encode_png", "radar", radar, png, None, (1640, 2247)),
        ("encode_png", "radar", radar, png, None, (3640, 1650)),
        (
            "encode_png",
            "radar_background",
            radar,
            png,
            white,
            (1640, 2247),
        ),
        ("encode_png", "field", field, png, None, (768, 1500)),
        (
            "encode_png",
            "field_background",
            field,
            png,
            white,
            (768, 1500),
        ),
        ("encode_jpeg", "radar", radar, jpeg, None, (1640, 2247)),
        ("encode_jpeg", "field", field, jpeg, None, (768, 1500)),
        (
            "encode_webp_lossless",
            "radar",
            radar,
            webp_lossless,
            None,
            (768, 1500),
        ),
        (
            "encode_webp_lossless",
            "field",
            field,
            webp_lossless,
            None,
            (768, 1500),
        ),
        (
            "encode_webp_q80",
            "field",
            field,
            webp_lossy,
            None,
            (768, 1500),
        ),
    ] {
        let source = image(width, height);
        let mut rgba = source.clone();
        if format == png {
            // The colour type in the header: 3 is a palette, 6 is RGBA.
            let encoded = encode_rgba(&mut rgba, width, height, format, background).unwrap();
            assert_eq!(encoded[25], if name.starts_with("radar") { 3 } else { 6 });
        }
        let mut group = c.benchmark_group(group);
        group.throughput(Throughput::Elements(u64::from(width * height)));
        group.bench_function(format!("{name}/{width}x{height}"), |b| {
            b.iter_custom(|n| {
                let mut total = Duration::ZERO;
                for _ in 0..n {
                    rgba.copy_from_slice(&source);
                    let start = Instant::now();
                    black_box(encode_rgba(&mut rgba, width, height, format, background).unwrap());
                    total += start.elapsed();
                }
                total
            })
        });
        group.finish();
    }
}

criterion_group!(benches, bench_colorize, bench_encoders);
criterion_main!(benches);
