//! What the meta-tile benches share.
use ds_core::map_engine::{RasterTile, RasterValues};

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
