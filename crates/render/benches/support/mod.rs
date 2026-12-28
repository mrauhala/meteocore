//! What the render benches share. Each target uses a part of it.
#![allow(dead_code)]

use ds_core::map_engine::{RasterTile, RasterValues};
use ds_core::web_mercator::{lat_to_y, lon_to_x, x_to_lon, y_to_lat};
use ds_render::TileKeyPrefix;

/// A radar-like byte tile: blocky echoes, a third of it nodata.
pub fn radar_tile(width: u32, height: u32) -> RasterTile {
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
    radar_bytes(width, height, data)
}

/// Reflectivity as bytes, 0 nodata.
fn radar_bytes(width: u32, height: u32, data: Vec<u8>) -> RasterTile {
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

/// A whole radar frame as bytes: nodata except in the middle half each way,
/// where each row has some 300 colour runs (fewer in a frame under 1200 px
/// wide) of uneven length, a third of them nodata.
pub fn radar_frame(width: u32, height: u32) -> RasterTile {
    let (w, h) = (width as usize, height as usize);
    let mut data = vec![0u8; w * h];
    let (left, right) = (w / 4, w * 3 / 4);
    // Run lengths are 1 to `longest`, so half of it on average.
    let longest = ((right - left) / 150).max(4) as u32;
    let mut seed = 0x2545_F491u32;
    let mut next = || {
        // xorshift32
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed >> 8
    };
    let mut row = vec![0u8; right - left];
    for y in h / 4..h * 3 / 4 {
        // Echoes a few rows tall.
        if y % 3 == 0 || y == h / 4 {
            let mut at = 0;
            while at < row.len() {
                let end = (at + (1 + next() % longest) as usize).min(row.len());
                let value = match next() % 3 {
                    0 => 0,
                    _ => (60 + next() % 120) as u8,
                };
                row[at..end].fill(value);
                at = end;
            }
        }
        data[y * w + left..y * w + right].copy_from_slice(&row);
    }
    radar_bytes(width, height, data)
}

/// A smooth temperature field in °C, a value at every pixel: what an NWP
/// layer gives, with far more than 256 colours.
pub fn field_frame(width: u32, height: u32) -> RasterTile {
    let data = (0..height)
        .flat_map(|y| {
            let v = f64::from(y) / f64::from(height);
            (0..width).map(move |x| {
                let u = f64::from(x) / f64::from(width);
                let waves = (u * 9.0 + v * 4.0).sin() * 8.0 + (u * 23.0 - v * 17.0).cos() * 3.0;
                (30.0 - 55.0 * v + waves) as f32
            })
        })
        .collect();
    RasterTile {
        width,
        height,
        values: RasterValues::F32 { data, nodata: None },
    }
}

/// A Web Mercator view of `width × height` at 900 m/px, as WGS84. That
/// resolution lies between two steps of the meta-tile ladder, as most views
/// do.
pub fn view_bbox(width: u32, height: u32) -> [f64; 4] {
    let (x, y) = (lon_to_x(25.0), lat_to_y(62.5));
    let (dx, dy) = (f64::from(width) * 450.0, f64::from(height) * 450.0);
    [
        x_to_lon(x - dx),
        y_to_lat(y - dy),
        x_to_lon(x + dx),
        y_to_lat(y + dy),
    ]
}

/// The meta-tile cache key of the benches' one layer.
pub fn tile_prefix() -> TileKeyPrefix {
    TileKeyPrefix {
        layer: "radar".into(),
        parameter: None,
        style: "default".into(),
        time: None,
        z: None,
        reference_time: None,
        content_version: 1,
    }
}
