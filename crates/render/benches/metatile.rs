//! Assembly of cached meta-tiles into a WMS viewport: every tile is resident,
//! so this times what a pan over a warm cache pays before the encode.
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use ds_core::map_engine::{OutputCrs, RasterTile, RasterValues};
use ds_core::web_mercator::{lat_to_y, lon_to_x, x_to_lon, y_to_lat};
use ds_render::{
    assemble_metatiled, BuiltinColormap, LutColorMap, MetaTilePixels, TileKeyPrefix, TilePixelCache,
};
use std::hint::black_box;

/// A radar-like byte tile: blocky echoes, a third of it nodata.
fn radar_tile(width: u32, height: u32) -> RasterTile {
    let data = (0..height)
        .flat_map(|y| {
            (0..width).map(move |x| {
                let echo = (x / 7) * 31 + (y / 5) * 17;
                if echo % 3 == 0 {
                    0
                } else {
                    (echo % 120 + 60) as u8
                }
            })
        })
        .collect();
    RasterTile {
        width,
        height,
        values: RasterValues::U8 {
            data,
            nodata: Some(0),
            gain: 0.5,
            offset: -32.0,
        },
    }
}

fn bench_assembly(c: &mut Criterion) {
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
    let mut group = c.benchmark_group("metatile_assembly_warm");
    // 900 m/px lies between two steps of the ladder, as most views do.
    for (width, height) in [(1280u32, 720u32), (2560, 1440)] {
        let (x, y) = (lon_to_x(25.0), lat_to_y(62.5));
        let (dx, dy) = (f64::from(width) * 450.0, f64::from(height) * 450.0);
        let bbox = [
            x_to_lon(x - dx),
            y_to_lat(y - dy),
            x_to_lon(x + dx),
            y_to_lat(y + dy),
        ];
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
            assert!(matches!(pixels, MetaTilePixels::Image { .. }));
            pixels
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
