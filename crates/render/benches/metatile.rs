//! Assembly of cached meta-tiles into a WMS viewport: every tile is resident,
//! so this times what a pan over a warm cache pays before the encode, with the
//! whole RGBA view that several layers, JPEG and WebP need. On the system
//! allocator; `metatile_view` has the same assembly on the server's.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use ds_core::map_engine::OutputCrs;
use ds_render::{assemble_metatiled, BuiltinColormap, LutColorMap, MetaTilePixels, TilePixelCache};
use std::hint::black_box;

mod support;
use support::{radar_tile, tile_prefix, view_bbox};

fn bench_assembly(c: &mut Criterion) {
    let colormap = LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 60.0);
    let prefix = tile_prefix();
    let mut group = c.benchmark_group("metatile_assembly_warm");
    for (width, height) in [(1280u32, 720u32), (2560, 1440)] {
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

criterion_group!(benches, bench_assembly);
criterion_main!(benches);
