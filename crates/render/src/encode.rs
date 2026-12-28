use std::time::{Duration, Instant};

use ds_core::error::DataServerError;

/// What an image was encoded as: the fixed `format` label of the server's
/// `render_image_seconds` histogram. A PNG says which of its two encodings
/// it took, which no request chooses and which cost very differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodedFormat {
    /// 8-bit palette PNG: at most 256 colours.
    Png8,
    /// 32-bit PNG: a palette scan that met a 257th colour.
    PngRgba,
    Jpeg,
    Webp,
}

impl EncodedFormat {
    pub const ALL: [Self; 4] = [Self::Png8, Self::PngRgba, Self::Jpeg, Self::Webp];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png8 => "png8",
            Self::PngRgba => "png_rgba",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }
}

/// An encoded image, what it was encoded as, and what that took.
#[derive(Clone, Debug)]
pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub format: EncodedFormat,
    /// PNG only: painting the background and scanning the pixels for a
    /// palette of at most 256 colours.
    pub palette: Option<Duration>,
    /// The encoder: filtering and deflate for PNG. For JPEG and WebP it
    /// includes painting the background.
    pub encode: Duration,
}

/// Maximum number of distinct RGBA colours that can fit in an 8-bit indexed PNG.
const PNG8_MAX_COLORS: usize = 256;

/// Slot count for the open-addressing palette probe table: a power of two at
/// 2× the palette cap, so the load factor never exceeds 50% and linear-probe
/// chains stay short even with all 256 entries occupied.
const PALETTE_TABLE_SLOTS: usize = 512;

// `palette_slot` uses `trailing_zeros()` as log2 — only valid for a
// power-of-two slot count (a non-power-of-two would silently cluster every
// key into a few slots: correct output, catastrophic probing).
const _: () = assert!(PALETTE_TABLE_SLOTS.is_power_of_two());
// The probe loop in `IndexedImage::push` terminates only because the table
// always has a free slot to land on; growing the palette cap without growing
// the table would otherwise turn the 257th-distinct-colour probe into an
// infinite loop.
const _: () = assert!(PALETTE_TABLE_SLOTS >= 2 * PNG8_MAX_COLORS);

/// Pixels of one colour compared at once when following a run of it: enough
/// to fill vector registers.
const RUN_BLOCK: usize = 16;

/// How many repeats of a colour make a run worth following by the block.
const RUN_REPEATS: u32 = 4;

/// Hash a packed RGBA pixel to a probe-table slot. FxHash-style multiplicative
/// hash (golden-ratio constant), taking the high bits — the per-pixel cost is
/// one multiply instead of a SipHash round (#376).
#[inline(always)]
fn palette_slot(key: u32) -> usize {
    (key.wrapping_mul(0x9E37_79B9) >> (u32::BITS - PALETTE_TABLE_SLOTS.trailing_zeros())) as usize
}

/// `buf` with its capacity cut to its length: the PNG and JPEG encoders
/// return through this, so an encoded image owns exactly its bytes (#1052).
///
/// They reserve their output for a worst case (half the raw RGBA,
/// `w × h / 2`, `w × h × 3`) or grow it by doubling, so the encoded image
/// sits in a larger allocation: a sparse 256×256 radar tile of about 1 KB
/// held a 32 KB PNG8 reservation. Callers cache the result as
/// `Bytes::from(vec)`, which keeps the whole allocation when
/// `len != capacity`, while the rendered-cache weigher counts the length.
/// Going through `Box<[u8]>` makes the capacity equal the length by
/// construction, for one shrinking realloc of the encoded bytes.
fn exact_len(buf: Vec<u8>) -> Vec<u8> {
    buf.into_boxed_slice().into_vec()
}

/// Encode an RGBA buffer to PNG bytes.
///
/// Auto-selects the encoding based on the buffer's colour count:
///
/// * **≤256 distinct RGBA values** → 8-bit indexed-palette PNG ("PNG8"). For
///   colormap-rendered layers (radar, classification, single-parameter
///   rasters) this produces a visually identical image at roughly 3–4×
///   smaller bytes than the 32-bit RGBA path. Matches what FMI's GeoServer
///   emits for its styled raster layers, with no client opt-in required.
/// * **>256 distinct values** → 32-bit RGBA PNG. Continuous gradients and
///   multi-band false-colour layers land here.
///
/// Content-type is `image/png` either way — there is no API knob to choose
/// between them, since the per-pixel scan is bounded (≤ one probe-table
/// lookup per output pixel, early-exit at 257) and clients can't tell the two
/// encodings apart without decoding. The scan is deterministic (palette
/// ordered by first pixel-occurrence) so two encodes of the same buffer
/// produce byte-identical output and the content-derived ETag stays stable
/// across requests + redeploys (#145 invariant).
pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DataServerError> {
    encode_png_timed(rgba, width, height).map(|image| image.bytes)
}

/// [`encode_png`], with the encoding it chose and what the palette scan and
/// the encoder took.
pub(crate) fn encode_png_timed(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<EncodedImage, DataServerError> {
    // Cast to usize *before* multiplying so the product can't silently wrap
    // u32. Unreachable via the API layer (dimensions are capped well below
    // u32::MAX there), but `encode_png` has no internal cap — a non-API
    // caller (fuzz target, test, future engine code) could otherwise pass a
    // wrapped `expected_len` and slip an inconsistent buffer past this check.
    let expected_len = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected_len {
        return Err(DataServerError::Render(format!(
            "RGBA buffer length {} does not match {}x{}x4 = {}",
            rgba.len(),
            width,
            height,
            expected_len,
        )));
    }
    // Length is validated; the encoders can skip re-checking it.
    let start = Instant::now();
    let mut image = IndexedImage::new(width, height);
    let fits = image.push(rgba);
    let scanned = Instant::now();
    let (bytes, format) = if fits {
        (image.encode()?, EncodedFormat::Png8)
    } else {
        drop(image);
        (
            encode_png_rgba(rgba, width, height)?,
            EncodedFormat::PngRgba,
        )
    };
    Ok(EncodedImage {
        bytes,
        format,
        palette: Some(scanned - start),
        encode: scanned.elapsed(),
    })
}

/// Encode an RGBA buffer as a 32-bit RGBA PNG.
///
/// Internal helper for the >256-colour fallback path of [`encode_png`].
/// `rgba` length is assumed pre-validated by the caller.
pub(crate) fn encode_png_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, DataServerError> {
    // Rough estimate to limit regrowth; `exact_len` trims it on return.
    let mut buf = Vec::with_capacity(rgba.len() / 2);
    {
        let mut encoder = png::Encoder::new(&mut buf, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        // png >= 0.18 makes `Compression::Fast` imply `Filter::Adaptive`
        // (all five filters tried per row). Keep the single-pass `Sub`
        // filter png 0.17 used so the hot encode path does not change
        // cost or output. Must come AFTER `set_compression`, which resets it.
        encoder.set_filter(png::Filter::Sub);

        let mut writer = encoder
            .write_header()
            .map_err(|e| DataServerError::Render(format!("PNG header error: {e}")))?;

        writer
            .write_image_data(rgba)
            .map_err(|e| DataServerError::Render(format!("PNG write error: {e}")))?;
    }

    Ok(exact_len(buf))
}

/// An image of at most 256 colours, scanned to palette indices from RGBA
/// pixels pushed in raster order, whole or a line at a time, then encoded as
/// PNG8.
///
/// The scan is single-pass and deterministic: the palette is ordered by
/// first pixel-occurrence, so two scans of the same pixels, however they are
/// split, encode to the same bytes.
pub(crate) struct IndexedImage {
    width: u32,
    height: u32,
    palette: Vec<[u8; 4]>,
    indices: Vec<u8>,
    // Open-addressing probe table replacing the former per-pixel SipHash
    // HashMap lookup (#376): `table_idx[slot]` holds palette-index + 1
    // (0 = empty slot), `table_key[slot]` the packed RGBA it maps. Colormapped
    // rasters are extremely run-heavy, so a previous-pixel memo short-circuits
    // most probes entirely, and a run that has lasted a few pixels is
    // followed a block at a time.
    table_idx: [u16; PALETTE_TABLE_SLOTS],
    table_key: [u32; PALETTE_TABLE_SLOTS],
}

impl IndexedImage {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            palette: Vec::with_capacity(PNG8_MAX_COLORS),
            indices: Vec::with_capacity((width as usize) * (height as usize)),
            table_idx: [0; PALETTE_TABLE_SLOTS],
            table_key: [0; PALETTE_TABLE_SLOTS],
        }
    }

    /// Scan the next pixels. `false` when they bring a 257th colour: the
    /// image is no PNG8, and this value no use.
    #[must_use]
    pub(crate) fn push(&mut self, rgba: &[u8]) -> bool {
        // A local, so the hot loop keeps its length in a register.
        let mut indices = std::mem::take(&mut self.indices);
        // The colour of the pixel before, its palette index, and how many
        // pixels in a row have had it.
        let mut last: Option<(u32, u8)> = None;
        let mut repeats = 0u32;

        let pixels = rgba.as_chunks::<4>().0;
        let mut at = 0;
        while let Some(&pixel) = pixels.get(at) {
            at += 1;
            let key = u32::from_le_bytes(pixel);
            if let Some((last_key, last_idx)) = last {
                if last_key == key {
                    indices.push(last_idx);
                    repeats += 1;
                    // Tried once per run, so speckle does not pay for it.
                    if repeats == RUN_REPEATS {
                        for block in pixels[at..].as_chunks::<RUN_BLOCK>().0 {
                            // No early exit: the block folds into one vector
                            // compare.
                            let same = |all, p: &[u8; 4]| all & (u32::from_le_bytes(*p) == key);
                            if !block.iter().fold(true, same) {
                                break;
                            }
                            indices.extend_from_slice(&[last_idx; RUN_BLOCK]);
                            at += RUN_BLOCK;
                        }
                    }
                    continue;
                }
            }
            repeats = 0;
            let mut slot = palette_slot(key);
            let idx = loop {
                let stored = self.table_idx[slot];
                if stored == 0 {
                    // Empty slot — `key` is a new colour.
                    if self.palette.len() >= PNG8_MAX_COLORS {
                        // Palette would overflow — signal the caller to fall
                        // through to the RGBA path. No partial state escapes this
                        // scan.
                        return false;
                    }
                    let idx = self.palette.len() as u8;
                    self.table_idx[slot] = idx as u16 + 1;
                    self.table_key[slot] = key;
                    self.palette.push(key.to_le_bytes());
                    break idx;
                }
                if self.table_key[slot] == key {
                    break (stored - 1) as u8;
                }
                slot = (slot + 1) % PALETTE_TABLE_SLOTS;
            };
            indices.push(idx);
            last = Some((key, idx));
        }
        self.indices = indices;
        true
    }

    /// The PNG8 bytes of the image, once all its pixels are pushed.
    pub(crate) fn encode(self) -> Result<Vec<u8>, DataServerError> {
        let Self {
            width,
            height,
            palette,
            indices,
            ..
        } = self;
        // Flatten the palette into the PLTE chunk (RGB triples) and, when any
        // entry has α < 255, the tRNS chunk (per-entry alpha bytes). PNG specifies
        // tRNS as a prefix: entries beyond its length default to opaque, so we
        // emit it only up to the last non-opaque entry to keep it short.
        let mut plte = Vec::with_capacity(palette.len() * 3);
        for &[r, g, b, _] in &palette {
            plte.extend_from_slice(&[r, g, b]);
        }
        let last_non_opaque = palette
            .iter()
            .rposition(|&[_, _, _, a]| a != 255)
            .map(|i| i + 1);
        let trns: Option<Vec<u8>> = last_non_opaque.map(|len| {
            let mut v = Vec::with_capacity(len);
            for &[_, _, _, a] in &palette[..len] {
                v.push(a);
            }
            v
        });

        // Indexed PNG compresses dramatically better than RGBA at the same zlib
        // level — keep `Fast` so encoding stays well under the render budget
        // while still shrinking the body 3–4× vs the RGBA path.
        let mut buf = Vec::with_capacity((width as usize) * (height as usize) / 2);
        {
            let mut encoder = png::Encoder::new(&mut buf, width, height);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            encoder.set_filter(png::Filter::Sub); // see encode_png
            encoder.set_palette(plte);
            // Move `trns` into the encoder rather than cloning — it's a local that
            // drops right after this block, and this fires on every indexed encode
            // with a transparent class (≈ every radar tile).
            if let Some(t) = trns {
                encoder.set_trns(t);
            }

            let mut writer = encoder
                .write_header()
                .map_err(|e| DataServerError::Render(format!("PNG8 header error: {e}")))?;
            writer
                .write_image_data(&indices)
                .map_err(|e| DataServerError::Render(format!("PNG8 write error: {e}")))?;
        }

        Ok(exact_len(buf))
    }
}

/// Straight-alpha "over" of one RGBA pixel onto an opaque background colour.
/// The one compositing formula for opaque output: [`flatten_onto`] (WMS
/// `TRANSPARENT=FALSE` / `BGCOLOR`) and [`encode_jpeg`]'s implicit white both
/// use it, so the two cannot drift.
#[inline]
fn over(pixel: [u8; 4], background: [u8; 3]) -> [u8; 3] {
    let a = pixel[3] as u32;
    match a {
        255 => [pixel[0], pixel[1], pixel[2]],
        0 => background,
        _ => {
            let blend = |ch: u8, bg: u8| ((ch as u32 * a + bg as u32 * (255 - a)) / 255) as u8;
            [
                blend(pixel[0], background[0]),
                blend(pixel[1], background[1]),
                blend(pixel[2], background[2]),
            ]
        }
    }
}

/// Composite an RGBA buffer in place over an opaque `background` colour,
/// leaving every pixel fully opaque (alpha 255).
///
/// The WMS 1.3.0 `TRANSPARENT=FALSE` contract: nodata pixels take the
/// `BGCOLOR` value and semi-transparent colormap entries blend onto it. The
/// mapping is per colour, so the distinct-colour count never grows and a
/// ≤256-colour image still encodes as PNG8, now without a `tRNS` chunk.
pub fn flatten_onto(rgba: &mut [u8], background: [u8; 3]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let [r, g, b] = over(*pixel, background);
        *pixel = [r, g, b, 255];
    }
}

/// Draw the RGBA image `above` over `below`, in place: straight-alpha
/// Porter-Duff "source over", pixel by pixel. A WMS GetMap of several layers
/// draws each layer over the ones listed before it (WMS 1.3.0 §7.3.3.3,
/// #1181), then flattens the result onto `BGCOLOR` once, at encode time.
///
/// An opaque pixel of `above` replaces the one below and a transparent one
/// keeps it. Over a transparent pixel the result is `above`'s pixel exactly,
/// so drawing an image over an empty one leaves the image unchanged; over an
/// opaque one it is [`flatten_onto`]'s blend. Between the two, the alphas
/// combine as `a + b·(1 − a)` and the colours weight by their share of it,
/// rounded. Errors when the buffers differ in length.
pub fn draw_over(below: &mut [u8], above: &[u8]) -> Result<(), DataServerError> {
    if below.len() != above.len() || !below.len().is_multiple_of(4) {
        return Err(DataServerError::Render(format!(
            "cannot draw {} RGBA bytes over {}",
            above.len(),
            below.len()
        )));
    }
    let (below, _) = below.as_chunks_mut::<4>();
    let (above, _) = above.as_chunks::<4>();
    for (pixel, &top) in below.iter_mut().zip(above) {
        over_pixel(pixel, top);
    }
    Ok(())
}

/// [`draw_over`] for one pixel: `top` over `pixel`, in place. Contour lines
/// are drawn over their fill with it (#1378).
#[inline]
pub(crate) fn over_pixel(pixel: &mut [u8; 4], top: [u8; 4]) {
    let (a, b) = (top[3] as u32, pixel[3] as u32);
    *pixel = match (a, b) {
        (255, _) | (_, 0) => top,
        (0, _) => *pixel,
        (_, 255) => {
            let [r, g, bl] = over(top, [pixel[0], pixel[1], pixel[2]]);
            [r, g, bl, 255]
        }
        _ => {
            // Both weights are scaled by 255: `a·255` for the pixel above,
            // `b·(255 − a)` for the one below; their sum is the result's
            // alpha scaled by 255, at most 255².
            let (top_weight, below_weight) = (a * 255, b * (255 - a));
            let sum = top_weight + below_weight;
            let blend = |t: u8, u: u8| {
                ((t as u32 * top_weight + u as u32 * below_weight + sum / 2) / sum) as u8
            };
            [
                blend(top[0], pixel[0]),
                blend(top[1], pixel[1]),
                blend(top[2], pixel[2]),
                ((sum + 127) / 255) as u8,
            ]
        }
    };
}

/// Encode an RGBA buffer to JPEG bytes at `quality` (1–100).
///
/// Drops the alpha channel (JPEG doesn't support transparency), compositing
/// non-opaque pixels over white. A caller wanting another background (WMS
/// `BGCOLOR`) flattens with [`flatten_onto`] first — an opaque buffer passes
/// through unchanged.
/// The request default, [`DEFAULT_JPEG_QUALITY`](crate::DEFAULT_JPEG_QUALITY)
/// (85), gives a good size/quality tradeoff; `jpeg-encoder` clamps `quality`
/// to 1–100 and switches from 4:2:0 chroma subsampling to none at 90.
pub fn encode_jpeg(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, DataServerError> {
    let expected_len = (width * height * 4) as usize;
    if rgba.len() != expected_len {
        return Err(DataServerError::Render(format!(
            "RGBA buffer length {} does not match {}x{}x4 = {}",
            rgba.len(),
            width,
            height,
            expected_len,
        )));
    }

    // Convert RGBA to RGB (drop alpha)
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for pixel in rgba.as_chunks::<4>().0 {
        // Composite non-opaque pixels over a white background.
        rgb.extend_from_slice(&over(*pixel, [255, 255, 255]));
    }

    let mut buf = Vec::with_capacity((width * height * 3) as usize);
    let encoder = jpeg_encoder::Encoder::new(&mut buf, quality);
    encoder
        .encode(
            &rgb,
            width as u16,
            height as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .map_err(|e| DataServerError::Render(format!("JPEG encode error: {e}")))?;
    Ok(exact_len(buf))
}

/// libwebp effort (`method`, 0–6) of a lossy WebP encode: 0, the fastest.
///
/// On a 2310×1734 continuous-tone IR frame (M2 Max, quality
/// 80) method 0 encodes in ~53 ms, method 2 in ~100 ms and libwebp's default
/// 4 in ~200 ms, while method 4's output is only ~15% smaller at the same
/// PSNR. Method 4 would encode slower than the lossless path it replaces for
/// such frames, and the encode runs on the render path, so speed wins.
const WEBP_LOSSY_METHOD: i32 = 0;

/// libwebp's lossless effort (`WebPConfig::quality` with `lossless = 1`,
/// method 0). 25 instead of the earlier 75: measured on 2310×1734 RGBA
/// frames, a release build on an M2 Max, it encodes 1.6–3.2× faster for
/// 6–8% more bytes on continuous-tone satellite IR:
///
/// | frame | effort 75 | effort 25 |
/// |---|---|---|
/// | IR, 1×1 source px | 1,486,936 B, 696 ms | 1,582,630 B, 216 ms |
/// | IR, 2×2 source px | 575,300 B, 184 ms | 615,196 B, 77 ms |
/// | IR, 4×4 source px | 212,102 B, 63 ms | 228,418 B, 39 ms |
/// | radar-like, 11 classes | 36,414 B, 25 ms | 35,154 B, 16 ms |
///
/// Palette imagery such as radar even comes out smaller. Methods 1–4 would
/// be 25–30% smaller but 5–9× slower, and lossy WebP (`QUALITY` < 100) is the
/// way to make continuous-tone frames small.
const WEBP_LOSSLESS_EFFORT: f32 = 25.0;

/// Encode an RGBA buffer to WebP bytes at `quality`.
///
/// `quality` [`MAX_QUALITY`](crate::MAX_QUALITY) (100, the default) is
/// lossless; 1–99 is lossy at that quality.
///
/// **Lossless** suits colormapped radar/NWP tiles: hard class boundaries
/// drawn from a small palette. Lossy WebP introduces ringing around those
/// edges and can shift pixels off the palette, which effectively corrupts the
/// encoded data values. Lossless preserves every pixel exactly while still
/// compressing the limited palette well. WebP supports alpha channel natively,
/// so no transparency compositing needed.
///
/// We set libwebp's `exact` flag so the RGB channels are preserved even under
/// fully transparent (alpha == 0) pixels. By default libwebp's lossless mode
/// rewrites the RGB of transparent regions to improve compression, which would
/// make the output not byte-exact. For nodata pixels the RGB is irrelevant to
/// the viewer, but keeping the encode truly exact avoids surprises and keeps
/// the round-trip guarantee unconditional.
///
/// **Lossy** suits continuous-tone imagery such as satellite IR, where it is
/// several times smaller and faster to encode. The alpha plane stays
/// lossless (`alpha_quality` 100, losslessly compressed), so transparent
/// nodata keeps exact edges and `TRANSPARENT=TRUE` output stays transparent;
/// only the colour under full transparency may change. See
/// [`WEBP_LOSSY_METHOD`] for the effort.
pub fn encode_webp(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, DataServerError> {
    let expected_len = (width * height * 4) as usize;
    if rgba.len() != expected_len {
        return Err(DataServerError::Render(format!(
            "RGBA buffer length {} does not match {}x{}x4 = {}",
            rgba.len(),
            width,
            height,
            expected_len,
        )));
    }

    let encoder = webp::Encoder::from_rgba(rgba, width, height);

    // `WebPConfig::new()` only fails if libwebp's version doesn't match the
    // header — treat that as a render error rather than panic.
    let mut config = webp::WebPConfig::new()
        .map_err(|()| DataServerError::Render("WebP config init failed".to_string()))?;
    if quality >= crate::MAX_QUALITY {
        // Lossless, with `exact` to keep transparent pixels' RGB intact.
        // `method = 0` is the fastest lossless method (`WebPConfig::new()`
        // defaults to 4); `quality` is the effort within it, see
        // [`WEBP_LOSSLESS_EFFORT`].
        config.lossless = 1;
        config.method = 0;
        config.alpha_compression = 0;
        config.quality = WEBP_LOSSLESS_EFFORT;
        config.exact = 1;
    } else {
        config.lossless = 0;
        config.quality = f32::from(quality);
        config.method = WEBP_LOSSY_METHOD;
        config.alpha_compression = 1;
        config.alpha_quality = 100;
    }

    let memory = encoder
        .encode_advanced(&config)
        .map_err(|e| DataServerError::Render(format!("WebP encode error: {e:?}")))?;
    // libwebp owns the encoded buffer; `to_vec` copies it into an allocation
    // of exactly its length, so no `exact_len` is needed here.
    Ok(memory.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_pixels_survive_runs_of_every_length() {
        // Runs of 1 to 40 pixels of changing colour, across row ends.
        let (width, height) = (97u32, 61u32);
        let mut rgba = Vec::new();
        for run in 0u32.. {
            let colour = [(run % 7) as u8 * 30, (run % 5) as u8 * 40, 9, 255];
            for _ in 0..run % 40 + 1 {
                rgba.extend_from_slice(&colour);
            }
            if rgba.len() >= (width * height * 4) as usize {
                break;
            }
        }
        rgba.truncate((width * height * 4) as usize);
        let png = encode_png(&rgba, width, height).unwrap();

        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info().unwrap();
        let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut decoded).unwrap();
        assert!(decoded == rgba);
    }

    #[test]
    fn test_encode_png_valid() {
        let rgba = vec![255u8; 4 * 4 * 4]; // 4x4 white
        let result = encode_png(&rgba, 4, 4);
        assert!(result.is_ok());
        let bytes = result.unwrap();
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn test_encode_png_wrong_size() {
        let rgba = vec![0u8; 10]; // wrong size
        let result = encode_png(&rgba, 4, 4);
        assert!(result.is_err());
    }

    #[test]
    fn test_encode_jpeg_valid() {
        let rgba = vec![255u8; 4 * 4 * 4]; // 4x4 white
        let result = encode_jpeg(&rgba, 4, 4, crate::DEFAULT_JPEG_QUALITY);
        assert!(result.is_ok());
        let bytes = result.unwrap();
        assert!(bytes[0] == 0xFF && bytes[1] == 0xD8); // JPEG SOI marker
    }

    #[test]
    fn test_encode_webp_valid() {
        let rgba = vec![255u8; 4 * 4 * 4]; // 4x4 white
        let result = encode_webp(&rgba, 4, 4, crate::MAX_QUALITY);
        assert!(result.is_ok());
        let bytes = result.unwrap();
        // WebP files start with RIFF header
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
    }

    #[test]
    fn test_encode_webp_lossless_roundtrip() {
        // 4x4 RGBA with sharp edges, distinct per-channel values, and varied
        // alpha (incl. a non-opaque pixel) so the decoder takes the RGBA path.
        // Lossy WebP would shift these values; lossless must reproduce them
        // byte-for-byte.
        let width = 4u32;
        let height = 4u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                if x == 0 && y == 0 {
                    // Fully transparent pixel with NON-ZERO RGB: proves the
                    // RGB channels survive even where alpha == 0. A lossy (or
                    // alpha-discarding) codec would not reproduce (200,100,50,0).
                    rgba.extend_from_slice(&[200, 100, 50, 0]);
                    continue;
                }
                let r = (x * 60) as u8;
                let g = (y * 60) as u8;
                let b = ((x + y) * 30) as u8;
                // Hard edge: half opaque.
                let a = if (x + y) % 2 == 0 { 128 } else { 255 };
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }

        let bytes =
            encode_webp(&rgba, width, height, crate::MAX_QUALITY).expect("encode should succeed");

        let decoded = webp::Decoder::new(&bytes)
            .decode()
            .expect("encoded WebP should decode");
        assert_eq!(decoded.width(), width);
        assert_eq!(decoded.height(), height);
        assert!(decoded.is_alpha(), "decoded image should retain alpha");

        // WebPImage derefs to its raw RGBA bytes.
        assert_eq!(
            &*decoded,
            rgba.as_slice(),
            "lossless WebP must reproduce the input RGBA exactly"
        );
    }

    /// The first chunk of a WebP file: `VP8L` is the lossless bitstream,
    /// `VP8 ` lossy without alpha, `VP8X` the extended container libwebp
    /// writes for lossy with an `ALPH` chunk.
    fn webp_first_chunk(bytes: &[u8]) -> &[u8] {
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
        &bytes[12..16]
    }

    /// A smooth continuous-tone field (IR-like) with a fully transparent
    /// left third, as nodata off the edge of coverage.
    fn continuous_tone(width: u32, height: u32) -> Vec<u8> {
        rgba_from(width, height, |x, y| {
            if x < width / 3 {
                [0, 0, 0, 0]
            } else {
                let v = ((x * 3 + y * 5) % 256) as u8;
                [v, v / 2 + 40, 255 - v, 255]
            }
        })
    }

    #[test]
    fn lossy_webp_decodes_with_exact_alpha() {
        let (width, height) = (96u32, 64u32);
        let rgba = continuous_tone(width, height);
        let bytes = encode_webp(&rgba, width, height, 80).expect("lossy encode");
        assert_eq!(webp_first_chunk(&bytes), b"VP8X", "lossy with alpha");

        let decoded = webp::Decoder::new(&bytes).decode().expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (width, height));
        assert!(decoded.is_alpha(), "TRANSPARENT output must keep alpha");
        let mut abs_err = 0u64;
        let mut opaque = 0u64;
        for (src, out) in rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(decoded.as_chunks::<4>().0)
        {
            // The alpha plane is lossless: nodata stays exactly transparent
            // and data exactly opaque.
            assert_eq!(src[3], out[3], "alpha must survive lossy encoding");
            if src[3] == 255 {
                abs_err += (0..3).map(|c| src[c].abs_diff(out[c]) as u64).sum::<u64>();
                opaque += 3;
            }
        }
        let mean = abs_err as f64 / opaque as f64;
        assert!(mean < 6.0, "mean channel error {mean} too large for q=80");
    }

    #[test]
    fn lossy_webp_of_opaque_image_has_no_alpha_chunk() {
        let rgba = rgba_from(64, 64, |x, y| [(x * 4) as u8, (y * 4) as u8, 128, 255]);
        let bytes = encode_webp(&rgba, 64, 64, 75).unwrap();
        assert_eq!(webp_first_chunk(&bytes), b"VP8 ");
        let decoded = webp::Decoder::new(&bytes).decode().unwrap();
        assert!(!decoded.is_alpha());
    }

    #[test]
    fn webp_quality_selects_lossless_only_at_100() {
        let rgba = continuous_tone(96, 64);
        assert_eq!(
            webp_first_chunk(&encode_webp(&rgba, 96, 64, crate::MAX_QUALITY).unwrap()),
            b"VP8L"
        );
        for quality in [1, 50, 99] {
            let bytes = encode_webp(&rgba, 96, 64, quality).unwrap();
            assert_ne!(webp_first_chunk(&bytes), b"VP8L", "quality {quality}");
        }
        // Lower quality, fewer bytes: the value reaches the encoder.
        let low = encode_webp(&rgba, 96, 64, 10).unwrap();
        let high = encode_webp(&rgba, 96, 64, 95).unwrap();
        assert!(low.len() < high.len(), "{} vs {}", low.len(), high.len());
    }

    #[test]
    fn lossy_webp_is_much_smaller_than_lossless_for_continuous_tone() {
        // Smooth gradient plus deterministic per-pixel noise: many distinct
        // colours, the case lossy WebP exists for.
        let rgba = rgba_from(256, 256, |x, y| {
            let mut s = x
                .wrapping_mul(1_103_515_245)
                .wrapping_add(y.wrapping_mul(12_345));
            s ^= s >> 13;
            let n = (s % 7) as u8;
            [
                (x as u8).wrapping_add(n),
                (y as u8).wrapping_add(n),
                128 + n,
                255,
            ]
        });
        let lossless = encode_webp(&rgba, 256, 256, crate::MAX_QUALITY).unwrap();
        let lossy = encode_webp(&rgba, 256, 256, 80).unwrap();
        assert!(
            lossy.len() * 3 < lossless.len(),
            "lossy {} B should be well under a third of lossless {} B",
            lossy.len(),
            lossless.len()
        );
    }

    #[test]
    fn jpeg_quality_reaches_the_encoder() {
        let rgba = continuous_tone(96, 64);
        let low = encode_jpeg(&rgba, 96, 64, 20).unwrap();
        let default = encode_jpeg(&rgba, 96, 64, crate::DEFAULT_JPEG_QUALITY).unwrap();
        let high = encode_jpeg(&rgba, 96, 64, 100).unwrap();
        assert!(low.len() < default.len() && default.len() < high.len());
    }

    #[test]
    fn test_encode_jpeg_transparent_to_white() {
        // Fully transparent pixel → white background in JPEG
        let rgba = vec![0, 0, 0, 0, 255, 0, 0, 255]; // 2x1: transparent, red
        let result = encode_jpeg(&rgba, 2, 1, crate::DEFAULT_JPEG_QUALITY);
        assert!(result.is_ok());
    }

    #[test]
    fn flatten_onto_composites_over_the_background() {
        let bg = [0x33, 0x66, 0x99];
        let mut rgba = vec![
            0, 0, 0, 0, // nodata → the background itself
            200, 100, 50, 0, // transparent with stray RGB → still the background
            10, 20, 30, 255, // opaque → unchanged
            255, 0, 0, 100, // semi-transparent → blended
        ];
        flatten_onto(&mut rgba, bg);
        assert_eq!(
            rgba,
            vec![
                0x33, 0x66, 0x99, 255, //
                0x33, 0x66, 0x99, 255, //
                10, 20, 30, 255, //
                131, 62, 93, 255, // (c·100 + bg·155) / 255 per channel
            ]
        );
    }

    /// `draw_over` is source-over: opaque replaces, transparent keeps, over
    /// a transparent pixel the pixel above is kept exactly, over an opaque
    /// one it is `flatten_onto`'s blend, and two translucent pixels combine.
    #[test]
    fn draw_over_is_source_over() {
        let mut below = vec![
            1, 2, 3, 255, // opaque, under an opaque pixel
            1, 2, 3, 255, // opaque, under a transparent one with stray RGB
            0, 0, 0, 0, // transparent, under a translucent one
            0x33, 0x66, 0x99, 255, // opaque, under a translucent one
            0, 0, 255, 128, // translucent, under a translucent one
        ];
        let above = [
            9, 8, 7, 255, //
            200, 100, 50, 0, //
            255, 0, 0, 100, //
            255, 0, 0, 100, //
            255, 0, 0, 100, //
        ];
        draw_over(&mut below, &above).unwrap();
        assert_eq!(
            below,
            vec![
                9, 8, 7, 255, //
                1, 2, 3, 255, //
                255, 0, 0, 100, //
                131, 62, 93, 255, // flatten_onto's blend over 0x336699
                143, 0, 112, 178, // a + b·(1 − a) ≈ 0.697
            ]
        );
    }

    /// Over an opaque image, `draw_over` is `flatten_onto` onto each pixel
    /// below, for every alpha: a layer over an opaque one looks the same as
    /// that layer over BGCOLOR of the same colour.
    #[test]
    fn draw_over_an_opaque_pixel_is_flatten_onto() {
        let bg = [0x33, 0x66, 0x99];
        let above: Vec<u8> = (0..=255u8).flat_map(|a| [200, 100, 50, a]).collect();
        let mut below = [bg[0], bg[1], bg[2], 255].repeat(256);
        draw_over(&mut below, &above).unwrap();
        let mut flat = above.clone();
        flatten_onto(&mut flat, bg);
        assert_eq!(below, flat);
    }

    #[test]
    fn draw_over_rejects_buffers_of_other_sizes() {
        assert!(draw_over(&mut [0; 8], &[0; 4]).is_err());
        assert!(draw_over(&mut [0; 6], &[0; 6]).is_err());
    }

    #[test]
    fn jpeg_white_matches_explicit_white_flatten() {
        // `encode_jpeg`'s implicit white and `flatten_onto(white)` share one
        // formula, so pre-flattening onto white changes no byte.
        let rgba = rgba_from(8, 8, |x, y| {
            [x as u8 * 30, y as u8 * 30, 90, (x * y * 4) as u8]
        });
        let mut flat = rgba.clone();
        flatten_onto(&mut flat, [255, 255, 255]);
        assert_eq!(
            encode_jpeg(&rgba, 8, 8, crate::DEFAULT_JPEG_QUALITY).unwrap(),
            encode_jpeg(&flat, 8, 8, crate::DEFAULT_JPEG_QUALITY).unwrap()
        );
    }

    #[test]
    fn flattened_png8_stays_indexed_without_trns() {
        // Opaque output of a ≤256-colour image: still PNG8, but every palette
        // entry is opaque, so no tRNS chunk and nodata decodes to the background.
        let rgba = rgba_from(4, 4, |x, _| {
            if x < 2 {
                [0, 0, 0, 0]
            } else {
                [255, 0, 0, 255]
            }
        });
        let mut flat = rgba.clone();
        flatten_onto(&mut flat, [0x33, 0x66, 0x99]);
        let bytes = encode_png(&flat, 4, 4).unwrap();
        assert!(!png_has_trns(&bytes), "opaque output must not carry tRNS");
        let (_, _, ct, decoded) = decode_png_to_rgba(&bytes);
        assert_eq!(ct, png::ColorType::Indexed);
        assert_eq!(&decoded[..4], &[0x33, 0x66, 0x99, 255]);
        assert_eq!(&decoded[8..12], &[255, 0, 0, 255]);
    }

    // --- Auto-PNG8 (indexed-palette) --------------------------------------

    /// Build a `width × height` RGBA tile by mapping each pixel through `f`.
    fn rgba_from<F: Fn(u32, u32) -> [u8; 4]>(width: u32, height: u32, f: F) -> Vec<u8> {
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                out.extend_from_slice(&f(x, y));
            }
        }
        out
    }

    /// Decode a PNG back to straight RGBA so the per-pixel-equivalence
    /// roundtrip assertions stay framework-agnostic. Returns the colour
    /// type too so a test can assert which branch (indexed vs RGBA) ran.
    fn decode_png_to_rgba(bytes: &[u8]) -> (u32, u32, png::ColorType, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().unwrap();
        let info = reader.info().clone();
        let mut raw = vec![
            0u8;
            reader
                .output_buffer_size()
                .expect("png buffer size overflow")
        ];
        let frame = reader.next_frame(&mut raw).unwrap();
        let w = frame.width;
        let h = frame.height;
        let used = &raw[..frame.buffer_size()];
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        match frame.color_type {
            png::ColorType::Indexed => {
                // An indexed PNG without a PLTE is malformed; `.expect` keeps
                // the failure legible instead of an opaque OOB index panic on
                // the next line (the encoder always writes one, so this only
                // fires on a truncated/foreign fixture).
                let plte = info
                    .palette
                    .as_deref()
                    .expect("indexed PNG must carry a PLTE chunk");
                let trns = info.trns.as_deref().unwrap_or(&[]);
                for &idx in used {
                    let p = idx as usize;
                    let r = plte[p * 3];
                    let g = plte[p * 3 + 1];
                    let b = plte[p * 3 + 2];
                    let a = if p < trns.len() { trns[p] } else { 255 };
                    rgba.extend_from_slice(&[r, g, b, a]);
                }
            }
            png::ColorType::Rgba => rgba.extend_from_slice(used),
            other => panic!("unexpected decoded colour type: {other:?}"),
        }
        (w, h, frame.color_type, rgba)
    }

    /// Whether a PNG stream carries a `tRNS` chunk, determined by decoding
    /// the header rather than scanning raw bytes — a raw `b"tRNS"` search
    /// can match inside the DEFLATE-compressed IDAT payload and fire
    /// spuriously on larger images.
    fn png_has_trns(bytes: &[u8]) -> bool {
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let reader = decoder.read_info().unwrap();
        reader.info().trns.is_some()
    }

    #[test]
    #[ignore = "ad-hoc timing, run manually with --release"]
    fn bench_palette_scan() {
        let palette: [[u8; 4]; 16] = [
            [0, 0, 0, 0],
            [10, 20, 30, 255],
            [200, 0, 0, 255],
            [0, 200, 0, 255],
            [0, 0, 200, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
            [128, 128, 128, 200],
            [64, 64, 64, 150],
            [255, 128, 0, 255],
            [128, 0, 255, 255],
            [0, 128, 255, 255],
            [128, 255, 0, 255],
            [255, 0, 128, 255],
            [0, 255, 128, 255],
        ];
        // Run-heavy variant (realistic colormapped raster)
        let runs = rgba_from(1024, 1024, |x, y| {
            palette[((x / 32 + y / 32) % 16) as usize]
        });
        // Noisy variant (worst case for the memo)
        let noisy = rgba_from(1024, 1024, |x, y| {
            let mut s: u32 = x
                .wrapping_mul(1_103_515_245)
                .wrapping_add(y.wrapping_mul(12_345));
            s ^= s >> 16;
            palette[(s as usize) & 0xF]
        });
        for (name, buf) in [("runs", &runs), ("noisy", &noisy)] {
            // Warmup
            for _ in 0..3 {
                let _ = encode_png(buf, 1024, 1024).unwrap();
            }
            let n = 20;
            let t0 = std::time::Instant::now();
            for _ in 0..n {
                let _ = encode_png(buf, 1024, 1024).unwrap();
            }
            println!("{name}: {:?}/encode", t0.elapsed() / n);
        }
    }

    #[test]
    fn encode_png_auto_palettes_when_under_256_colors() {
        // 16-colour pattern over 256×256: `encode_png` must auto-select the
        // indexed-palette path and round-trip every pixel byte-for-byte.
        // Pixel-equivalence is the headline correctness guarantee for a
        // colormap-output layer.
        let palette: [[u8; 4]; 16] = [
            [0, 0, 0, 0],
            [10, 20, 30, 255],
            [200, 0, 0, 255],
            [0, 200, 0, 255],
            [0, 0, 200, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
            [128, 128, 128, 200],
            [64, 64, 64, 150],
            [255, 128, 0, 255],
            [128, 0, 255, 255],
            [0, 128, 255, 255],
            [128, 255, 0, 255],
            [255, 0, 128, 255],
            [0, 255, 128, 255],
        ];
        let rgba = rgba_from(256, 256, |x, y| palette[((x + y) % 16) as usize]);
        let bytes = encode_png(&rgba, 256, 256).unwrap();
        let (w, h, ct, decoded) = decode_png_to_rgba(&bytes);
        assert_eq!((w, h), (256, 256));
        assert_eq!(
            ct,
            png::ColorType::Indexed,
            "≤256-colour input must auto-emit an indexed PNG"
        );
        assert_eq!(
            decoded, rgba,
            "auto-PNG8 path must round-trip every pixel exactly"
        );
    }

    #[test]
    fn encode_png_auto_palette_is_at_least_three_times_smaller() {
        // Issue #252 sets the bar at "≥3× smaller for the same image" — pit
        // the auto-PNG8 path against the explicit RGBA fallback on a frame
        // with entropy-rich pixel-to-pixel transitions (not just big
        // contiguous bands, which compress trivially under both encoders).
        // Use a 16-entry palette in a noisy pseudo-random pattern so RGBA
        // gets its realistic ~3 byte/px DEFLATE share and the indexed path
        // lands near 1 byte/px.
        let palette: [[u8; 4]; 16] = [
            [0, 0, 0, 0],
            [0, 128, 255, 255],
            [0, 200, 0, 255],
            [255, 255, 0, 255],
            [255, 128, 0, 255],
            [255, 0, 0, 255],
            [180, 0, 180, 255],
            [255, 255, 255, 255],
            [0, 50, 200, 255],
            [0, 230, 0, 255],
            [200, 200, 0, 255],
            [255, 100, 0, 255],
            [200, 0, 0, 255],
            [150, 0, 150, 255],
            [80, 80, 80, 255],
            [40, 40, 40, 200],
        ];
        // Cheap, deterministic LCG so each pixel picks an unrelated palette
        // entry — defeats run-length compression on the RGBA side while still
        // keeping the buffer in-palette for the indexed path.
        let rgba = rgba_from(1024, 1024, |x, y| {
            let mut s: u32 = x
                .wrapping_mul(1_103_515_245)
                .wrapping_add(y.wrapping_mul(12_345));
            s ^= s >> 16;
            palette[(s as usize) & 0xF]
        });
        // Public auto path: hits the indexed branch.
        let auto = encode_png(&rgba, 1024, 1024).unwrap();
        // Forced RGBA path for the size comparison — accessible because
        // tests live inside the same module.
        let rgba_only = encode_png_rgba(&rgba, 1024, 1024).unwrap();
        assert!(
            (rgba_only.len() as f64 / auto.len() as f64) >= 3.0,
            "auto-PNG8 {} bytes vs forced-RGBA {} bytes — ratio {:.2}× must clear 3×",
            auto.len(),
            rgba_only.len(),
            rgba_only.len() as f64 / auto.len() as f64,
        );
    }

    #[test]
    fn encode_png_is_deterministic() {
        // ETag stability hinges on byte-identical output for byte-identical
        // input. Two encodes of the same buffer must produce the same bytes —
        // no encoder-side timestamps or randomisation.
        //
        // The pattern is constrained to 16 distinct colours so this test
        // exercises the **indexed-palette path** specifically — that path's
        // determinism is *our* invariant (palette ordered by first
        // pixel-occurrence). The RGBA fallback's determinism is the `png`
        // crate's responsibility and is incidentally covered elsewhere.
        let rgba = rgba_from(64, 64, |x, y| {
            [((x % 4) * 64) as u8, ((y % 4) * 64) as u8, 0, 255]
        });
        let a = encode_png(&rgba, 64, 64).unwrap();
        let b = encode_png(&rgba, 64, 64).unwrap();
        assert_eq!(a, b, "PNG encoding must be deterministic for a given input");
        // Guard against a silent regression: if this test ever falls back to
        // RGBA (e.g. someone widens the colour range above 256), it would
        // stop testing the invariant it claims to.
        let decoder = png::Decoder::new(std::io::Cursor::new(&a[..]));
        let reader = decoder.read_info().unwrap();
        assert_eq!(
            reader.info().color_type,
            png::ColorType::Indexed,
            "this test must exercise the indexed-palette path, not the RGBA fallback"
        );
    }

    #[test]
    fn encode_png_stays_indexed_at_exactly_256_colors() {
        // Exactly 256 distinct colours — the palette cap and the probe
        // table's maximum load. Must still take the indexed path and
        // round-trip every pixel exactly (exercises full probe chains and
        // the stored-index encoding at the boundary, #376).
        let rgba = rgba_from(256, 16, |x, _| {
            [x as u8, (x as u8).wrapping_mul(37), 99, 255]
        });
        let bytes = encode_png(&rgba, 256, 16).unwrap();
        let (w, h, ct, decoded) = decode_png_to_rgba(&bytes);
        assert_eq!((w, h), (256, 16));
        assert_eq!(
            ct,
            png::ColorType::Indexed,
            "exactly 256 colours must still take the indexed path"
        );
        assert_eq!(decoded, rgba, "256-colour boundary must round-trip exactly");
    }

    #[test]
    fn encode_png_falls_back_to_rgba_above_256_colors() {
        // 257 distinct opaque colours along a row → palette overflow forces
        // the RGBA fallback. Decoded output must declare RGBA colour type so
        // we know which branch ran.
        let mut rgba = Vec::with_capacity(257 * 4);
        for i in 0..257u32 {
            rgba.extend_from_slice(&[(i & 0xFF) as u8, (i >> 8) as u8, 0, 255]);
        }
        let bytes = encode_png(&rgba, 257, 1).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(&bytes[..]));
        let reader = decoder.read_info().unwrap();
        assert_eq!(
            reader.info().color_type,
            png::ColorType::Rgba,
            "above 256 colours must fall back to RGBA"
        );
    }

    #[test]
    fn encode_png_writes_trns_only_when_palette_has_alpha() {
        // All-opaque palette → no `tRNS` chunk (saves bytes; matches GeoServer).
        let rgba = rgba_from(4, 4, |x, y| [x as u8 * 10, y as u8 * 10, 128, 255]);
        let bytes = encode_png(&rgba, 4, 4).unwrap();
        assert!(
            !png_has_trns(&bytes),
            "fully-opaque palette must not emit a tRNS chunk"
        );

        // Add a transparent entry → `tRNS` chunk must appear.
        let rgba_alpha = rgba_from(4, 4, |x, y| {
            if x == 0 && y == 0 {
                [0, 0, 0, 0]
            } else {
                [x as u8 * 10, y as u8 * 10, 128, 255]
            }
        });
        let bytes = encode_png(&rgba_alpha, 4, 4).unwrap();
        assert!(
            png_has_trns(&bytes),
            "palette with any non-opaque entry must emit tRNS"
        );
    }

    // --- Exact-length output (#1052) ---------------------------------------

    /// A 256×256 tile, transparent but for a 16×16 block of one colour: a
    /// sparse radar tile, which encodes to a small fraction of any
    /// worst-case reservation.
    fn sparse_tile() -> Vec<u8> {
        rgba_from(256, 256, |x, y| {
            if x < 16 && y < 16 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
    }

    #[test]
    fn png8_owns_no_spare_capacity() {
        // Reserved at `w × h / 2` = 32 KB; the tile encodes to about 1 KB.
        // `Bytes::from` would keep the rest alive, unweighed.
        let bytes = encode_png(&sparse_tile(), 256, 256).unwrap();
        assert_eq!(decode_png_to_rgba(&bytes).2, png::ColorType::Indexed);
        assert_eq!(bytes.capacity(), bytes.len(), "PNG8 spare capacity");
    }

    #[test]
    fn rgba_png_owns_no_spare_capacity() {
        // 65 536 colours take the RGBA path, reserved at half the raw buffer
        // (128 KB); the gradient compresses to well under that.
        let rgba = rgba_from(256, 256, |x, y| [x as u8, y as u8, 128, 255]);
        let bytes = encode_png(&rgba, 256, 256).unwrap();
        assert_eq!(decode_png_to_rgba(&bytes).2, png::ColorType::Rgba);
        assert_eq!(bytes.capacity(), bytes.len(), "RGBA PNG spare capacity");
    }

    #[test]
    fn jpeg_owns_no_spare_capacity() {
        // Reserved at `w × h × 3` = 192 KB.
        let bytes = encode_jpeg(&sparse_tile(), 256, 256, crate::DEFAULT_JPEG_QUALITY).unwrap();
        assert_eq!(bytes.capacity(), bytes.len(), "JPEG spare capacity");
    }

    #[test]
    fn webp_owns_no_spare_capacity() {
        for quality in [crate::MAX_QUALITY, 80] {
            let bytes = encode_webp(&sparse_tile(), 256, 256, quality).unwrap();
            assert_eq!(
                bytes.capacity(),
                bytes.len(),
                "WebP spare capacity at quality {quality}"
            );
        }
    }
}
