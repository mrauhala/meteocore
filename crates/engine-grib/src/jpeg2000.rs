//! What the JPEG 2000 decoder (data representation template 5.40) takes on
//! trust, checked before a full decode runs it.
//!
//! `grib` decodes Section 7 with `hayro-jpeg2000`, which sizes its buffers
//! by the image the codestream declares, not by the field. The declared
//! image must therefore hold exactly the field's encoded values, one
//! component of them at full resolution, before the decoder sees it.

use grib::def::grib2::DataRepresentationTemplate;

/// The most tiles a codestream may have: a tile's index is 16 bits
/// (ITU-T T.800 A.4.2).
const MAX_TILES: u64 = 65_535;

/// Check the codestream in `payload`, Section 7's data, of a template 5.40
/// field of `values` encoded values: it starts with the SOC and SIZ markers
/// (ITU-T T.800 A.5.1), and SIZ declares an image of `values` samples, one
/// component without subsampling, in at most [`MAX_TILES`] tiles. A
/// constant field (zero bits) never reaches the decoder, and other templates
/// pass.
pub(crate) fn check_codestream(
    template: &DataRepresentationTemplate,
    values: usize,
    payload: &[u8],
) -> Result<(), String> {
    let DataRepresentationTemplate::_5_40(template) = template else {
        return Ok(());
    };
    if template.simple.num_bits == 0 {
        return Ok(());
    }
    if !payload.starts_with(&[0xff, 0x4f, 0xff, 0x51]) {
        return Err("Section 7 is not a JPEG 2000 codestream".into());
    }
    // After the two markers: Lsiz and Rsiz (2 octets each), eight 4-octet
    // sizes, then Csiz (2) and per component Ssiz, XRsiz and YRsiz (1 each).
    let fields = payload.get(4..45).ok_or("truncated JPEG 2000 header")?;
    let size = |k: usize| {
        let at = 4 + 4 * k;
        u64::from(u32::from_be_bytes([
            fields[at],
            fields[at + 1],
            fields[at + 2],
            fields[at + 3],
        ]))
    };
    let [x, y, x_offset, y_offset, tile_x, tile_y, tile_x_offset, tile_y_offset] =
        std::array::from_fn(size);
    let components = u16::from_be_bytes([fields[36], fields[37]]);
    let (sub_x, sub_y) = (fields[39], fields[40]);
    if components != 1 || (sub_x, sub_y) != (1, 1) {
        return Err("a JPEG 2000 image of other than one full-resolution component".into());
    }
    let samples = x
        .checked_sub(x_offset)
        .zip(y.checked_sub(y_offset))
        .and_then(|(width, height)| width.checked_mul(height));
    if samples != Some(values as u64) {
        return Err("the JPEG 2000 image differs from the encoded values".into());
    }
    let tiles = |end: u64, offset: u64, tile: u64| {
        (tile > 0 && offset <= end).then(|| (end - offset).div_ceil(tile))
    };
    match tiles(x, tile_x_offset, tile_x).zip(tiles(y, tile_y_offset, tile_y)) {
        // Each at most 2^32, so the product cannot overflow.
        Some((across, down)) if across.saturating_mul(down) <= MAX_TILES => Ok(()),
        _ => Err("the JPEG 2000 image has invalid tiles".into()),
    }
}

#[cfg(test)]
mod tests {
    use crate::reader::{decode_message, decoder_runs};

    const FIXTURE: &[u8] = include_bytes!("../../../testdata/grib-jpeg2000/synthetic.grib2");

    /// Where the codestream starts: after Section 7's five octets.
    fn codestream() -> usize {
        FIXTURE
            .windows(4)
            .position(|bytes| bytes == [0xff, 0x4f, 0xff, 0x51])
            .unwrap()
    }

    /// Every node holds the value the fixture was written with.
    #[test]
    fn a_jpeg_2000_field_decodes_to_the_values_written() {
        let grid = decode_message(FIXTURE, "j2k-values").unwrap();
        assert_eq!((grid.ni, grid.nj), (24, 13));
        assert_eq!((grid.lon_first, grid.lat_first), (5.0, 60.0));
        for (k, &value) in grid.values.iter().enumerate() {
            let (row, col) = (k / 24, k % 24);
            let bump = if k % 7 == 0 { 3.0 } else { 0.0 };
            let written = 270.0 + 0.5 * col as f32 - 0.25 * row as f32 + bump;
            assert_eq!(value, written, "row {row}, column {col}");
        }
    }

    /// An image other than the field's is refused before the decoder
    /// allocates for it, and a damaged or cut codestream is an error.
    #[test]
    fn an_image_that_is_not_the_field_is_refused_before_the_decoder() {
        let start = codestream();
        let edited = |at: usize, bytes: &[u8]| {
            let mut message = FIXTURE.to_vec();
            message[start + at..start + at + bytes.len()].copy_from_slice(bytes);
            message
        };
        let runs = decoder_runs("j2k-refused");
        for (case, message, reason) in [
            (
                "a wider image",
                edited(8, &u32::MAX.to_be_bytes()),
                "differs from the encoded values",
            ),
            (
                "an offset past the image",
                edited(16, &100u32.to_be_bytes()),
                "differs from the encoded values",
            ),
            (
                "no tile width",
                edited(24, &0u32.to_be_bytes()),
                "invalid tiles",
            ),
            (
                "three components",
                edited(40, &3u16.to_be_bytes()),
                "one full-resolution component",
            ),
            (
                "a subsampled component",
                edited(43, &[2]),
                "one full-resolution component",
            ),
            ("no SOC marker", edited(0, &[0]), "not a JPEG 2000"),
        ] {
            let error = decode_message(&message, "j2k-refused").unwrap_err();
            assert!(error.to_string().contains(reason), "{case}: {error}");
        }
        assert_eq!(decoder_runs("j2k-refused"), runs, "the decoder ran");

        // Past the checks, the decoder itself answers an error or a field of
        // the grid's size, never a panic.
        for at in 45..FIXTURE.len() - 4 - start {
            let flipped = FIXTURE[start + at] ^ 0xff;
            if let Ok(grid) = decode_message(&edited(at, &[flipped]), "j2k-damaged") {
                assert_eq!(grid.values.len(), 24 * 13);
            }
        }
    }
}
