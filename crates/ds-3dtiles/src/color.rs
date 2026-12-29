//! Palette colours as glTF wants them.
//!
//! A colormap's bytes are sRGB, as in a PNG or a legend. glTF 2.0 defines
//! `baseColorFactor` and `COLOR_0` as **linear**, and a renderer encodes its
//! result to sRGB for the screen. sRGB bytes written there are encoded twice and
//! draw too light and pale. (`.pnts`
//! `RGB` stays sRGB: CesiumJS converts it on load.)

/// One sRGB channel as a linear intensity, both 0–1 (IEC 61966-2-1).
fn linear(channel: u8) -> f64 {
    let c = f64::from(channel) / 255.0;
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// A palette colour as a `baseColorFactor`. Alpha is coverage, not colour, and
/// stays as it is.
pub(crate) fn linear_factor([r, g, b, a]: [u8; 4]) -> [f64; 4] {
    [linear(r), linear(g), linear(b), f64::from(a) / 255.0]
}

/// A palette colour as a normalized `UNSIGNED_BYTE` `COLOR_0`.
pub(crate) fn linear_bytes(color: [u8; 4]) -> [u8; 4] {
    linear_factor(color).map(|c| (c * 255.0).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mid_grey_is_a_fifth_of_the_light() {
        // Reference values of the sRGB transfer function.
        for (srgb, expected) in [(0, 0.0), (10, 0.003_035), (128, 0.215_861), (255, 1.0)] {
            assert!((linear(srgb) - expected).abs() < 1e-6, "{srgb}");
        }
        assert_eq!(linear_bytes([0, 128, 255, 128]), [0, 55, 255, 128]);
    }

    #[test]
    fn a_renderers_encoding_gives_the_palette_back() {
        // What a renderer shows, white light on white: sRGB of the stored value.
        let shown = |stored: u8| {
            let c = f64::from(stored) / 255.0;
            let c = if c <= 0.003_130_8 {
                c * 12.92
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
            (c * 255.0).round() as i32
        };
        // A byte of linear light is coarse in the darkest colours only.
        for srgb in 0..=255_u8 {
            let error = (shown(linear_bytes([srgb; 4])[0]) - i32::from(srgb)).abs();
            let allowed = if srgb < 64 { 7 } else { 2 };
            assert!(error <= allowed, "{srgb} is off by {error}");
        }
    }
}
