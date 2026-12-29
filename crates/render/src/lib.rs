pub mod background;
pub mod colormap;
pub mod composite;
pub mod contour;
pub mod defaults;
mod encode;
/// 5×7 bitmap font for in-image text (legend labels). Crate-internal — an
/// implementation detail of the legend renderer, not part of the public API.
pub(crate) mod font;
mod layer_style;
pub mod metatile;
pub mod palette;
pub mod palette_formats;
pub mod plot;
pub mod rasterize;
pub mod station_symbols;
pub mod style;

pub use background::{
    parse_background, web_color, Background, BackgroundQuery, Fill, DEFAULT_BGCOLOR,
};
pub use colormap::{
    parse_hex_color, BuiltinColormap, ColorMap, ColorStop, IntegerLutColorMap, LinearColorMap,
    LutColorMap, OverlayColorMap, SymbolColorMap,
};
pub use composite::{
    compose_rgb, compose_tiles, composite_legend_json, composite_units, render_composite,
    render_composite_legend, render_composite_tiles, render_composite_tiles_rgba, ChannelSource,
    ChannelSpec, CompositeSpec, COMPOSITE_STYLE,
};
pub use contour::{
    render_contour_legend, source_spacing_deg, ContourPaint, ContourPlan, ContourStyle,
    CONTOUR_STYLE,
};
pub use encode::{
    draw_over, encode_jpeg, encode_png, encode_webp, flatten_onto, EncodedFormat, EncodedImage,
};
pub use layer_style::{
    collection_style_offers, resolve_layer_style, LayerStyle, LayerStyleError, StyleOffer,
};
pub use metatile::{
    assemble_metatiled, assemble_metatiled_composite, assemble_metatiled_contours,
    render_metatiled, render_metatiled_composite, EncodedView, MetaTile, MetaTilePixels,
    MetaTileStats, MetaTileView, TileKeyPrefix, TilePixelCache,
};
pub use palette::{
    builtin_palette, builtin_palette_arc, builtin_palettes, Interpolation, Palette, PaletteInsert,
    PaletteRegistry,
};
pub use palette_formats::{parse_cpt, parse_gdal_txt, parse_pal};
pub use plot::{
    render_chart, render_heatmap, render_time_height, Heatmap, OverlayLine, Panel, Series,
    TimeHeight, TimeHeightColumn, CHART_MIN_PANEL_PX, HEATMAP_MAX_HEIGHT_PX, HEATMAP_MIN_PANEL_PX,
};
pub use rasterize::{fill_polygon, Combine};
pub use style::{ResolvedColormap, StyleContext, StyleSpec};

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use chrono::{DateTime, Utc};

use ds_core::error::DataServerError;
use ds_core::map_engine::RasterTile;

/// Output image format, with the encoder quality it is written at.
///
/// [`Png`] auto-selects an 8-bit indexed-palette encoding ("PNG8") when the
/// rendered image carries ≤256 distinct RGBA colours — typical of every
/// colormap-rendered layer (radar, classification, single-parameter rasters).
/// Bytes are roughly 3–4× smaller than the 32-bit RGBA path for the same
/// image; content-type is `image/png` either way. See [`encode_png`] for the
/// byte-level contract.
///
/// `Jpeg` and `Webp` carry a quality from 1 to [`MAX_QUALITY`]: the JPEG
/// quality factor, and for WebP 1–99 lossy encoding at that quality and 100
/// lossless (see [`encode_webp`]). The quality is part of the value, so every
/// cache key holding a format (the rendered-image [`CacheKey`]) keeps a lossy
/// and a lossless encode of one view apart. [`ImageFormat::JPEG`] and
/// [`ImageFormat::WEBP`] are the defaults a request gets without a quality.
///
/// [`Png`]: ImageFormat::Png
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg { quality: u8 },
    Webp { quality: u8 },
}

/// The highest encoder quality. For WebP it selects lossless encoding.
pub const MAX_QUALITY: u8 = 100;

/// JPEG quality when a request names none.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;

impl ImageFormat {
    /// JPEG at [`DEFAULT_JPEG_QUALITY`].
    pub const JPEG: Self = Self::Jpeg {
        quality: DEFAULT_JPEG_QUALITY,
    };

    /// Lossless WebP, the WebP default.
    pub const WEBP: Self = Self::Webp {
        quality: MAX_QUALITY,
    };

    /// Every media type a request can name, in the order the APIs advertise
    /// them: WMS `FORMAT`, Maps and map tiles `f` (#167). The one list their
    /// validation, error messages, capabilities and OpenAPI documents read;
    /// [`Self::from_mime`] parses exactly these.
    ///
    /// `image/png` covers both encodings (see the type's docs), so it needs
    /// no second value.
    pub const MIME_TYPES: &'static [&'static str] = &["image/png", "image/jpeg", "image/webp"];

    /// The format a media type names, at its default quality; `None` for one
    /// not in [`Self::MIME_TYPES`]. Exact, so another case or a parameter is
    /// `None` too. The inverse of [`Self::content_type`].
    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            "image/png" => Some(ImageFormat::Png),
            "image/jpeg" => Some(ImageFormat::JPEG),
            "image/webp" => Some(ImageFormat::WEBP),
            _ => None,
        }
    }

    pub fn content_type(&self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg { .. } => "image/jpeg",
            ImageFormat::Webp { .. } => "image/webp",
        }
    }

    /// The encoder quality, `None` for PNG.
    pub fn quality(&self) -> Option<u8> {
        match *self {
            ImageFormat::Png => None,
            ImageFormat::Jpeg { quality } | ImageFormat::Webp { quality } => Some(quality),
        }
    }

    /// This format at the quality a request without one gets.
    pub fn with_default_quality(self) -> Self {
        match self {
            ImageFormat::Png => ImageFormat::Png,
            ImageFormat::Jpeg { .. } => ImageFormat::JPEG,
            ImageFormat::Webp { .. } => ImageFormat::WEBP,
        }
    }

    /// The format a request is encoded in: its explicit `quality`, else for
    /// WebP the collection's `webp_default` (`[wms] webp_quality`), else the
    /// format's own default (JPEG 85, lossless WebP). PNG has no quality;
    /// [`parse_quality`] rejects one for it, so PNG is returned as is.
    pub fn with_quality(self, requested: Option<u8>, webp_default: Option<u8>) -> Self {
        match self {
            ImageFormat::Png => ImageFormat::Png,
            ImageFormat::Jpeg { quality } => ImageFormat::Jpeg {
                quality: requested.unwrap_or(quality),
            },
            ImageFormat::Webp { quality } => ImageFormat::Webp {
                quality: requested.or(webp_default).unwrap_or(quality),
            },
        }
    }

    /// One byte per media type for the key-derived ETag, fixed so a
    /// default-quality key keeps the ETag it had before formats carried one.
    fn etag_code(&self) -> u8 {
        match self {
            ImageFormat::Png => 0,
            ImageFormat::Jpeg { .. } => 1,
            ImageFormat::Webp { .. } => 2,
        }
    }
}

/// Parse a request's encoder quality: WMS `QUALITY`, Maps and Tiles
/// `quality`. `param` is the parameter's name as the request spells it, for
/// the error message.
///
/// An integer from 1 to [`MAX_QUALITY`]; omitted or blank is `None`. It
/// applies to JPEG and WebP only, so any value with `format` PNG is an error
/// rather than silently ignored. The `Err` is the client-facing message for
/// the API's 400.
pub fn parse_quality(
    param: &str,
    raw: Option<&str>,
    format: ImageFormat,
) -> Result<Option<u8>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let quality = raw
        .parse::<u8>()
        .ok()
        .filter(|q| (1..=MAX_QUALITY).contains(q))
        .ok_or_else(|| format!("{param} '{raw}' must be an integer from 1 to {MAX_QUALITY}"))?;
    if format == ImageFormat::Png {
        return Err(format!(
            "{param} applies only to image/jpeg and image/webp, not image/png"
        ));
    }
    Ok(Some(quality))
}

// ---------------------------------------------------------------------------
// Shared types for rendered image caching (used by api-wms and api-maps)
// ---------------------------------------------------------------------------

/// A named style with its colormap and value range.
#[derive(Clone)]
pub struct StyleInfo {
    pub name: String,
    pub title: String,
    pub colormap: Arc<dyn ColorMap>,
    /// The palette the colormap was built from — stops, interpolation mode
    /// and title, kept for machine-readable legends. `colormap` is the
    /// render-ready (possibly integer-LUT-wrapped, possibly overlay-wrapped)
    /// form of this palette sampled over `min..max`.
    pub palette: Arc<Palette>,
    pub min: f64,
    pub max: f64,
    /// Data parameter to render. For multi-parameter engines, selects which
    /// parameter's data is returned by `get_raster_tile()`. None = engine default.
    pub parameter: Option<String>,
    /// Contour lines this style draws (#1378), over `colormap` when the
    /// contour style has a fill. `None` for a colour fill alone.
    pub contour: Option<Arc<ContourStyle>>,
}

/// Cache key for rendered map images.
/// Bbox values are quantized to microdegrees (6 decimal places) for stable hashing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub layer: String,
    pub style: String,
    /// The format as encoded, quality included: the request's effective
    /// quality (after the collection's WebP default), so a lossy and a
    /// lossless response never share an entry.
    pub format: ImageFormat,
    pub crs: String,
    pub bbox: [i64; 4], // bbox quantized to microdegrees (6 decimal places)
    pub width: u32,
    pub height: u32,
    pub time: Option<DateTime<Utc>>,
    /// Optional parameter name override (e.g. `parameter-name=temperature`).
    /// Distinct cache entries for the same (layer, style, bbox, time) when
    /// the caller asks for a different parameter than the style's default.
    pub parameter: Option<String>,
    /// Optional vertical level, quantized to millidegrees/milli-units so the
    /// key stays `Hash`/`Eq`. Use [`quantize_z`] to build it.
    pub z: Option<i64>,
    /// Optional forecast model run (reference time). Distinct cache entries for
    /// the same (layer, time, bbox, …) when a client pins a non-latest run via
    /// the WMS `reference_time` dimension. `None` = the engine's latest run.
    pub reference_time: Option<DateTime<Utc>>,
    /// The engine's `MapEngine::content_version()` at request time: content
    /// revised in place under the same `(time, reference_time)` (a push-fed
    /// alert set) gets a fresh entry instead of serving the stale one
    /// forever. `0` for engines whose timesteps are immutable.
    pub content_version: u64,
    /// How the encoded image painted its empty pixels ([`Background`]): an
    /// opaque colour it was composited over (WMS `TRANSPARENT=FALSE` /
    /// `BGCOLOR`, Maps `transparent=false`, and JPEG's always-opaque
    /// output), the alpha kept (the default), or the OGC API - Maps
    /// `bgcolor` and void fills (#894). Part of the key because it changes
    /// the encoded bytes — the meta-tile pixel cache stays background-free,
    /// so transparent and opaque views share its RGBA tiles. WMS builds it
    /// from its `Option<[u8; 3]>` with `.into()`.
    pub background: Background,
}

/// Quantize a vertical level for use in a [`CacheKey`] — millidegrees /
/// milli-units, enough to keep distinct elevation sweeps apart.
///
/// `z` must be finite; a non-finite value would saturate the `as i64`
/// cast to a meaningless key. Callers validate `z` at the API boundary.
pub fn quantize_z(z: f64) -> i64 {
    debug_assert!(z.is_finite(), "quantize_z requires a finite z value");
    (z * 1000.0).round() as i64
}

/// FNV-1a 64-bit mix. Fixed algorithm — safe to serialise into HTTP `ETag`
/// headers because the output does not change with a rustc upgrade. The
/// stdlib `DefaultHasher` is explicitly unspecified across releases and
/// must not leave the process.
const FNV1A_OFFSET: u64 = 0xcbf29ce484222325;
const FNV1A_PRIME: u64 = 0x100000001b3;

#[inline]
fn fnv1a_mix(state: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *state ^= b as u64;
        *state = state.wrapping_mul(FNV1A_PRIME);
    }
}

impl CacheKey {
    /// Compute an ETag from the cache key for HTTP caching.
    pub fn etag(&self) -> String {
        let mut h = FNV1A_OFFSET;
        fnv1a_mix(&mut h, self.layer.as_bytes());
        fnv1a_mix(&mut h, b"|");
        fnv1a_mix(&mut h, self.style.as_bytes());
        fnv1a_mix(&mut h, b"|");
        fnv1a_mix(&mut h, &[self.format.etag_code()]);
        fnv1a_mix(&mut h, self.crs.as_bytes());
        fnv1a_mix(&mut h, b"|");
        for v in &self.bbox {
            fnv1a_mix(&mut h, &v.to_le_bytes());
        }
        fnv1a_mix(&mut h, &self.width.to_le_bytes());
        fnv1a_mix(&mut h, &self.height.to_le_bytes());
        match self.time {
            Some(t) => {
                fnv1a_mix(&mut h, &[1u8]);
                // `timestamp_nanos_opt` returns None for dates outside [1677-2262];
                // for radar data we never come anywhere near those bounds, but the
                // fallback to `timestamp_millis()` keeps the ETag deterministic
                // even for pathological values rather than panicking.
                let ts = t
                    .timestamp_nanos_opt()
                    .unwrap_or_else(|| t.timestamp_millis().saturating_mul(1_000_000));
                fnv1a_mix(&mut h, &ts.to_le_bytes());
            }
            None => fnv1a_mix(&mut h, &[0u8]),
        }
        match &self.parameter {
            Some(p) => {
                fnv1a_mix(&mut h, &[1u8]);
                fnv1a_mix(&mut h, p.as_bytes());
            }
            None => fnv1a_mix(&mut h, &[0u8]),
        }
        match self.z {
            Some(z) => {
                fnv1a_mix(&mut h, &[1u8]);
                fnv1a_mix(&mut h, &z.to_le_bytes());
            }
            None => fnv1a_mix(&mut h, &[0u8]),
        }
        match self.reference_time {
            Some(rt) => {
                fnv1a_mix(&mut h, &[1u8]);
                // Mirror the `time` mixing: nanos when in range, else a
                // saturating millis fallback so the ETag stays deterministic
                // for pathological dates rather than panicking.
                let ts = rt
                    .timestamp_nanos_opt()
                    .unwrap_or_else(|| rt.timestamp_millis().saturating_mul(1_000_000));
                fnv1a_mix(&mut h, &ts.to_le_bytes());
            }
            None => fnv1a_mix(&mut h, &[0u8]),
        }
        // Mixed only when set: `0` ("never revised", every immutable-timestep
        // engine) leaves the ETag exactly as before this field existed, so a
        // deploy does not invalidate every radar/NWP tile held downstream.
        if self.content_version != 0 {
            fnv1a_mix(&mut h, b"|v");
            fnv1a_mix(&mut h, &self.content_version.to_le_bytes());
        }
        // Likewise only when set, so a transparent key keeps its old ETag,
        // and an opaque one the ETag it had as an `Option<[u8; 3]>`.
        match self.background {
            Background {
                fill: Fill::Keep,
                void: Fill::Keep,
            } => {}
            Background {
                fill: Fill::Opaque(bg),
                void: Fill::Opaque(void),
            } if bg == void => {
                fnv1a_mix(&mut h, b"|bg");
                fnv1a_mix(&mut h, &bg);
            }
            Background { fill, void } => {
                fnv1a_mix(&mut h, b"|bk");
                fnv1a_mix(&mut h, &fill.etag_bytes());
                fnv1a_mix(&mut h, &void.etag_bytes());
            }
        }
        // The encoder quality, only when it is not the format's default
        // (JPEG 85, lossless WebP), so default-quality keys keep theirs.
        if self.format != self.format.with_default_quality() {
            if let Some(quality) = self.format.quality() {
                fnv1a_mix(&mut h, b"|q");
                fnv1a_mix(&mut h, &[quality]);
            }
        }
        format!("\"{h:016x}\"")
    }
}

/// Quantize a floating-point bbox to integer microdegrees for cache key stability.
pub fn quantize_bbox(bbox: &[f64; 4]) -> [i64; 4] {
    [
        (bbox[0] * 1_000_000.0).round() as i64,
        (bbox[1] * 1_000_000.0).round() as i64,
        (bbox[2] * 1_000_000.0).round() as i64,
        (bbox[3] * 1_000_000.0).round() as i64,
    ]
}

/// Cached rendered image payload plus its content-derived ETag.
///
/// The ETag hashes the encoded bytes themselves via FNV-1a so two cache
/// entries under the same `CacheKey` with different content (e.g. data
/// refresh, encoder change, colormap fix) produce different ETags. A
/// stable key-derived ETag would let stale browser caches survive a
/// server-side fix indefinitely, since `If-None-Match` would keep
/// returning 304 against fresh content (the bug #145 fixed for raster
/// tiles, mirroring #136's fix for vector tiles).
/// Both fields are private to seal the invariant `etag == FNV-1a(bytes)`.
/// `bytes` was previously `pub`, which let a caller mutate the payload
/// without updating the ETag and silently break `If-None-Match`
/// (a browser holding the real ETag would get a full 200 instead of 304,
/// or vice-versa).
#[derive(Debug, Clone)]
pub struct CachedRendered {
    bytes: Bytes,
    etag: String,
}

impl CachedRendered {
    /// Build a cache entry from encoded bytes, deriving the ETag from
    /// the content via FNV-1a. Strong, `"<16 hex>"`: the entry is an
    /// image, which the server's `CompressionLayer` never encodes
    /// (tower-http's default predicate skips `image/*`), so the tag names
    /// exactly the bytes sent. `ds_mvt::CachedTile`'s tag is weak: a
    /// vector tile is compressed (#1500). Both are compared by
    /// `ds_core::http_cache::if_none_match_matches`. FNV-1a (not the stdlib
    /// `DefaultHasher`) so the ETag is stable across rustc versions —
    /// a binary rebuild against unchanged content keeps the same ETag
    /// and browser caches survive the redeploy.
    pub fn new(bytes: Bytes) -> Self {
        let mut h = FNV1A_OFFSET;
        fnv1a_mix(&mut h, bytes.as_ref());
        let etag = format!("\"{h:016x}\"");
        Self { bytes, etag }
    }

    /// Quoted 16-hex-char (64-bit FNV-1a) ETag string suitable for the
    /// `ETag` response header.
    pub fn etag(&self) -> &str {
        &self.etag
    }

    /// Borrow the cached bytes — e.g. for byte-length accounting in the
    /// cache weighter.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// Consume the entry and yield the bytes — used by the handlers when
    /// building the HTTP response body. Move semantics keep the invariant
    /// intact: there is no way to retain the `CachedRendered` while
    /// swapping out its bytes.
    pub fn into_bytes(self) -> Bytes {
        self.bytes
    }
}

/// Which deterministic solid image a [`SOLID_IMAGE_CACHE`] entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SolidImage {
    /// The all-nodata image ([`background_tile`]): every pixel transparent.
    Empty,
    /// The WMS error tile ([`error_tile`]): every pixel [`ERROR_TILE_RGBA`].
    Error,
}

/// The pixel of the WMS error tile: semi-transparent red, which makes the
/// failed area of a map visible without hiding the layers under it.
const ERROR_TILE_RGBA: [u8; 4] = [255, 0, 0, 100];

/// `(image, width, height, fill, format)` of a memoized solid image. The
/// format carries its encoder quality, so a PNG, a JPEG and a lossy and a
/// lossless WebP of one size are four entries (#1091).
type SolidImageKey = (SolidImage, u32, u32, Fill, ImageFormat);

/// Byte budget of [`SOLID_IMAGE_CACHE`]. A solid lossless WebP stays a few
/// dozen bytes at any size, but the other formats grow with the pixel count.
/// A solid 1920 × 1080 image is about 13 kB in PNG and 33 kB in JPEG at the
/// default quality. At 8000 × 8000, the API cap, which only a raised
/// `MC_RENDER_MEMORY_MB` admits, about 0.4 MB in PNG, 1 MB in JPEG and nearly
/// 2 MB in JPEG at quality 100, scaled from measurements at 2048 × 2048.
/// 32 MiB keeps several hundred full-screen viewports. The 64-entry bound it
/// replaces let a WIDTH/HEIGHT/FORMAT fan-out pin over 100 MB.
const SOLID_IMAGE_CACHE_BYTES: u64 = 32 * ds_cache::MIB;

/// Process-global memo of the all-nodata images and the WMS error tile, keyed
/// by [`SolidImageKey`], as ready-to-serve [`CachedRendered`] entries (bytes +
/// their stable FNV-1a ETag).
///
/// WMS / Maps / Tiles take an all-nodata fast path on off-coverage views, and
/// WMS answers a failed render with the error tile; the encoded image and its
/// ETag are identical for a given key, so encoding once per distinct key and
/// cloning the `Arc`-backed bytes is far cheaper than re-allocating
/// `width·height·4` bytes and re-encoding + re-hashing on every such response
/// (#171, #1093). The Tiles service's 256×256 PNG global is sourced from here
/// too, so all three raster APIs share one mechanism.
///
/// Bounded by bytes ([`SOLID_IMAGE_CACHE_BYTES`]), not entries, so a
/// `?WIDTH=…&HEIGHT=…&BGCOLOR=…&FORMAT=…` fan-out can't pin unbounded memory
/// whatever the sizes: an abuser just cycles the LRU; a real client uses a
/// handful of viewport sizes. One shard, so an entry up to nearly the whole
/// budget is admitted: the default sharding would split the budget into
/// slices smaller than one large JPEG, and never keep it.
static SOLID_IMAGE_CACHE: std::sync::LazyLock<
    ds_cache::ByteBoundedCache<SolidImageKey, CachedRendered>,
> = std::sync::LazyLock::new(|| {
    ds_cache::ByteBoundedCache::new_single_shard(
        SOLID_IMAGE_CACHE_BYTES,
        4 * 1024,
        weigh_cached::<SolidImageKey>,
    )
    .registered(
        "solid_image_cache",
        ds_cache::plan::Scope::Process,
        ds_cache::plan::SizeSource::Constant,
    )
});

/// Build the solid-image memo now, which enters it in the memory plan
/// (#1306); otherwise the first all-nodata or error image builds it.
pub fn init_solid_image_cache() {
    std::sync::LazyLock::force(&SOLID_IMAGE_CACHE);
}

/// The solid-image memo's hits, misses, bytes and capacity, and its entry
/// count, for `/metrics` (#1307).
pub fn solid_image_cache_metrics() -> (ds_cache::CacheMetrics, u64) {
    (SOLID_IMAGE_CACHE.metrics(), SOLID_IMAGE_CACHE.len() as u64)
}

/// An all-nodata `width`×`height` image in `format` as a ready-to-serve
/// [`CachedRendered`], encoded once per distinct size and format and cloned
/// thereafter (#171): transparent in PNG and WebP, white in JPEG, which has
/// no alpha (what [`encode_jpeg`] makes of a transparent pixel). Use this for
/// the all-nodata fast path instead of allocating and encoding a fresh image
/// on every empty response.
///
/// A miss encodes on the calling thread, and a concurrent caller for the same
/// image waits for that encode: call it from a blocking worker, such as the
/// render job that found the view empty (#1093), never from an async request
/// worker.
pub fn empty_tile(
    width: u32,
    height: u32,
    format: ImageFormat,
) -> Result<CachedRendered, DataServerError> {
    background_tile(width, height, None, format)
}

/// [`empty_tile`] for a request that may ask for opaque output: `None` is the
/// transparent image, `Some(rgb)` a solid opaque image of that colour — what
/// an all-nodata WMS `TRANSPARENT=FALSE` or JPEG view renders to (every pixel
/// is background). Encoded by [`encode_rgba`], the entry point every
/// populated render goes through, so an empty image is the format and quality
/// the request asked for (#1091). Memoized per
/// `(width, height, background, format)`; like [`empty_tile`], call it from a
/// blocking worker.
pub fn background_tile(
    width: u32,
    height: u32,
    background: Option<[u8; 3]>,
    format: ImageFormat,
) -> Result<CachedRendered, DataServerError> {
    filled_tile(width, height, Fill::from(background), format)
}

/// [`background_tile`] for any [`Fill`]: the all-nodata image of a map whose
/// every pixel takes `fill`, as an OGC API - Maps `bgcolor` paints it
/// (#894). Memoized per `(width, height, fill, format)`; call it from a
/// blocking worker.
pub fn filled_tile(
    width: u32,
    height: u32,
    fill: Fill,
    format: ImageFormat,
) -> Result<CachedRendered, DataServerError> {
    solid_image(SolidImage::Empty, width, height, fill, format)
}

/// The all-nodata image of a map painted with `background` (#894): the
/// memoized [`filled_tile`] of its fill, or of its void fill when no pixel
/// lies on the Earth. `earth` is, per row, the columns on the Earth
/// (`ds_core::map_engine::OutputCrs::earth_columns`), `None` when all are.
/// Only an image whose void and other pixels differ, both present, is
/// painted and encoded here, unmemoized: the OGC API - Maps `void-color` or
/// `void-transparent` over a map reaching past its CRS. Call it from a
/// blocking worker.
pub fn empty_map(
    width: u32,
    height: u32,
    background: Background,
    earth: Option<&[std::ops::Range<u32>]>,
    format: ImageFormat,
) -> Result<CachedRendered, DataServerError> {
    let solid = match earth {
        Some(rows) if !background.is_uniform() => rows
            .iter()
            .all(std::ops::Range::is_empty)
            .then_some(background.void),
        _ => Some(background.fill),
    };
    match solid {
        Some(fill) => filled_tile(width, height, fill, format),
        None => {
            let mut rgba = vec![0u8; width as usize * height as usize * 4];
            Ok(CachedRendered::new(Bytes::from(encode_map(
                &mut rgba, width, height, format, background, earth,
            )?)))
        }
    }
}

/// The WMS error tile: a `width`×`height` image of semi-transparent red that
/// a GetMap whose render failed answers with, so the failed area stays
/// visible. In `format` at its quality like any map image (#1091), composited
/// over `background` when the request asked for opaque output (always for
/// JPEG, which has no alpha), so PNG and WebP keep the alpha a JPEG cannot.
///
/// Memoized like [`background_tile`], per
/// `(width, height, background, format)` (#1093): during an engine outage
/// every GetMap fails, and each would otherwise re-encode the same image.
/// Single-flight, so concurrent failures of one size share one encode. Like
/// [`empty_tile`], call it from a blocking worker, such as the render job
/// whose render failed.
pub fn error_tile(
    width: u32,
    height: u32,
    background: Option<[u8; 3]>,
    format: ImageFormat,
) -> Result<CachedRendered, DataServerError> {
    solid_image(
        SolidImage::Error,
        width,
        height,
        Fill::from(background),
        format,
    )
}

/// One [`SOLID_IMAGE_CACHE`] entry, encoded by [`encode_rgba`] on a miss.
/// Concurrent callers for one key share one encode: `get_or_insert_with` is
/// single-flight, and a failed encode inserts nothing.
fn solid_image(
    image: SolidImage,
    width: u32,
    height: u32,
    fill: Fill,
    format: ImageFormat,
) -> Result<CachedRendered, DataServerError> {
    SOLID_IMAGE_CACHE.get_or_insert_with(&(image, width, height, fill, format), || {
        let pixel = match image {
            SolidImage::Empty => [0u8; 4],
            SolidImage::Error => ERROR_TILE_RGBA,
        };
        let mut rgba = pixel.repeat(width as usize * height as usize);
        Ok(CachedRendered::new(Bytes::from(encode_map(
            &mut rgba,
            width,
            height,
            format,
            Background::uniform(fill),
            None,
        )?)))
    })
}

/// Weight function: count the byte size of each cached rendered image
/// (bytes + 18-byte quoted 16-hex-char ETag string + 64-byte overhead).
/// The length is the whole allocation only because the encoders return
/// exact-length buffers (#1052): `Bytes::from(vec)` keeps spare capacity.
/// Shared by the rendered cache and the solid-image memo, whatever the key.
fn weigh_cached<K>(_key: &K, val: &CachedRendered) -> u64 {
    val.bytes().len() as u64 + val.etag().len() as u64 + 64
}

/// Cache for rendered map images (Tier 2), weighted by byte size.
/// Keys are quantized to improve hit rates for tiled clients.
/// No TTL — radar measurements are immutable once produced.
/// Cache is invalidated on collection reload.
pub struct RenderedCache {
    cache: ds_cache::ByteBoundedCache<CacheKey, CachedRendered>,
}

impl RenderedCache {
    pub fn new(capacity_mb: u64) -> Self {
        // Estimate ~60 KB per tile for initial hash map sizing. A ghost ring
        // tells whether a larger cache would hit more (#1308).
        Self {
            cache: ds_cache::ByteBoundedCache::new(
                capacity_mb.saturating_mul(ds_cache::MIB),
                60 * 1024,
                weigh_cached::<CacheKey>,
            )
            .with_ghosts(),
        }
    }

    /// Resize to `capacity_mb` in place, keeping the images that fit
    /// ([`ds_cache::ByteBoundedCache::set_capacity`]). A shrink stops where
    /// its shards' slices still hold 32 images each: check
    /// [`Self::resizes_in_place_to`] first.
    pub fn resize(&self, capacity_mb: u64) {
        self.cache
            .set_capacity(capacity_mb.saturating_mul(ds_cache::MIB));
    }

    /// Whether to keep this cache and [`Self::resize`] it to `capacity_mb`
    /// rather than build one at that size
    /// ([`ds_cache::ByteBoundedCache::resizes_in_place_to`]).
    pub fn resizes_in_place_to(&self, capacity_mb: u64) -> bool {
        self.cache
            .resizes_in_place_to(capacity_mb.saturating_mul(ds_cache::MIB))
    }

    pub fn get(&self, key: &CacheKey) -> Option<CachedRendered> {
        self.cache.get(key)
    }

    pub fn insert(&self, key: CacheKey, value: CachedRendered) {
        self.cache.insert(key, value);
    }

    /// Time the render of a missed image, from the miss to its insert: the
    /// cache's miss cost (#1314). Dropped unfinished, it counts nothing.
    pub fn fill_timer(&self) -> ds_cache::FillTimer {
        self.cache.fill_timer()
    }

    /// Return (hits, misses) counters.
    pub fn stats(&self) -> (u64, u64) {
        self.cache.stats()
    }

    /// Current weight (bytes used) of the cache.
    pub fn weight(&self) -> u64 {
        self.cache.weight()
    }

    /// Maximum weight (bytes) the cache will hold.
    pub fn capacity(&self) -> u64 {
        self.cache.capacity_bytes()
    }

    /// Number of entries currently in the cache.
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Whether the cache is currently empty.
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Snapshot for `/metrics`.
    pub fn metrics(&self) -> ds_cache::CacheMetrics {
        self.cache.metrics()
    }

    /// Enter this cache in the memory plan (#1306), sized from `source`,
    /// which gives it `configured_mb`: a reload keeps the cache, and in
    /// `[memory] mode = "auto"` its capacity may be the plan's (#1312).
    pub fn register(&self, source: ds_cache::plan::SizeSource, configured_mb: u64) {
        self.cache.register_sized(
            "rendered_cache",
            ds_cache::plan::Scope::Process,
            source,
            configured_mb.saturating_mul(ds_cache::MIB),
        );
    }

    /// Drop every cached image belonging to `collection` — targeted
    /// invalidation for a reload that rebuilt (or removed) one collection
    /// while the rest of the cache stays warm. See
    /// [`layer_belongs_to_collection`] for the layer-name match rule.
    pub fn evict_collection(&self, collection: &str) {
        self.evict_collections(std::slice::from_ref(&collection));
    }

    /// [`Self::evict_collection`] for a batch of collections in ONE pass over
    /// the cache — `retain` visits every entry, so evicting N collections
    /// one-by-one would do N full scans.
    pub fn evict_collections(&self, collections: &[&str]) {
        if collections.is_empty() {
            return;
        }
        self.cache.retain(|k, _| {
            !collections
                .iter()
                .any(|c| layer_belongs_to_collection(&k.layer, c))
        });
    }
}

/// Whether a cached layer name belongs to `collection`, for per-collection
/// eviction. Matches the exact id, a `{collection}/{parameter}` multi-parameter
/// layer (WMS layer names carry the parameter after a `/`), and a
/// `{collection}-{suffix}` derived id (odim-volume per-site collections are
/// `{base}-{nod}`). The dash rule can catch a sibling collection that happens
/// to share the id as a dash-prefix — over-eviction costs one re-render, while
/// under-eviction serves stale pixels, so err on the broad side.
pub(crate) fn layer_belongs_to_collection(layer: &str, collection: &str) -> bool {
    layer
        .strip_prefix(collection)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('-'))
}

/// Render a raster tile to image bytes using the given colormap and format.
///
/// If the tile is entirely nodata (all values are `None`), skips colorization
/// and produces a fully transparent image directly. This is significantly faster
/// for large tiles since it avoids iterating every pixel through the colormap.
pub fn render_tile(
    tile: &RasterTile,
    colormap: &dyn ColorMap,
    format: ImageFormat,
) -> Result<Vec<u8>, DataServerError> {
    render_tile_with_background(tile, colormap, format, None)
}

/// [`render_tile`] with an optional opaque `background`: `Some(rgb)` composites
/// the colorized image over that colour before encoding (WMS
/// `TRANSPARENT=FALSE` / `BGCOLOR`), `None` keeps the alpha channel.
pub fn render_tile_with_background(
    tile: &RasterTile,
    colormap: &dyn ColorMap,
    format: ImageFormat,
    background: Option<[u8; 3]>,
) -> Result<Vec<u8>, DataServerError> {
    let mut rgba = render_tile_rgba(tile, colormap)?;
    encode_rgba(&mut rgba, tile.width, tile.height, format, background)
}

/// The RGBA pixels [`render_tile_with_background`] encodes: the tile
/// through `colormap`, with no background. A WMS GetMap of several layers
/// draws each layer's pixels over the last with [`draw_over`] and encodes
/// the result once (#1181).
pub fn render_tile_rgba(
    tile: &RasterTile,
    colormap: &dyn ColorMap,
) -> Result<Vec<u8>, DataServerError> {
    ds_core::deadline::check()?;
    // Short-circuit for empty tiles: skip colorization, produce transparent RGBA directly.
    Ok(if tile.is_empty() {
        vec![0u8; (tile.width * tile.height * 4) as usize]
    } else {
        colorize(tile, colormap)
    })
}

/// Encode a rendered RGBA image in `format` at its quality, first
/// compositing it over `background` when one is given (opaque output).
/// `None` keeps the alpha channel; JPEG, which has none, then flattens onto
/// white itself.
///
/// The one encoder entry point for map images: colormapped and composite
/// renders, meta-tile assembly, the all-nodata image ([`background_tile`])
/// and the WMS error tile ([`error_tile`]) all go through it, so they cannot
/// drift apart in format, quality or background handling.
pub fn encode_rgba(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    format: ImageFormat,
    background: Option<[u8; 3]>,
) -> Result<Vec<u8>, DataServerError> {
    encode_map(rgba, width, height, format, background.into(), None)
}

/// [`encode_rgba`] for any [`Background`]: the image painted with it
/// ([`Background::paint`], `earth` per row the columns on the Earth, `None`
/// when all are), then encoded. The OGC API - Maps routes encode through
/// it, with their `bgcolor`, `transparent` and void fills (#894).
pub fn encode_map(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    format: ImageFormat,
    background: Background,
    earth: Option<&[std::ops::Range<u32>]>,
) -> Result<Vec<u8>, DataServerError> {
    encode_image(rgba, width, height, format, background, earth).map(|image| image.bytes)
}

/// [`encode_map`], with what the image was encoded as and what each step
/// took, for the render phases an API layer reports.
pub fn encode_image(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    format: ImageFormat,
    background: Background,
    earth: Option<&[std::ops::Range<u32>]>,
) -> Result<EncodedImage, DataServerError> {
    let start = Instant::now();
    background.paint(rgba, width, earth);
    let (bytes, format) = match format {
        ImageFormat::Png => {
            let painted = start.elapsed();
            let mut image = encode::encode_png_timed(rgba, width, height)?;
            image.palette = image.palette.map(|scan| painted + scan);
            return Ok(image);
        }
        ImageFormat::Jpeg { quality } => (
            encode::encode_jpeg(rgba, width, height, quality)?,
            EncodedFormat::Jpeg,
        ),
        ImageFormat::Webp { quality } => (
            encode::encode_webp(rgba, width, height, quality)?,
            EncodedFormat::Webp,
        ),
    };
    Ok(EncodedImage {
        bytes,
        format,
        palette: None,
        encode: start.elapsed(),
    })
}

/// Render a raster tile to PNG bytes using the given colormap.
pub fn render_tile_png(
    tile: &RasterTile,
    colormap: &dyn ColorMap,
) -> Result<Vec<u8>, DataServerError> {
    render_tile(tile, colormap, ImageFormat::Png)
}

/// "Nice" round tick values to label a legend gradient over `[min, max]`.
///
/// Reuses the chart axis tick generator ([`plot::nice_ticks`], the shared 1-2-5
/// nice-number algorithm) and clips to `[min, max]` — a colorbar tick must map
/// onto the gradient, so unlike a chart axis it can't extend a half-step past
/// the data extent. Aims for ~6 ticks; an empty result (degenerate / inverted
/// range) means the caller draws no ticks.
fn legend_ticks(min: f64, max: f64) -> Vec<f64> {
    plot::nice_ticks(min, max, 6)
        .into_iter()
        .filter(|&v| v >= min && v <= max)
        .collect()
}

/// Format a tick value for a legend label with the *fewest* decimals (0–6) that
/// reproduce it, so round numbers stay clean (`10`, `0.2`) while a small-range
/// gradient keeps its digits (a `[0, 0.001]` scale labels `0.0002`, not `0`).
/// A fixed decimal count can't do both — too few collapses tiny ticks to `0`,
/// too many leaves trailing zeros on round ones. Values too small to show at
/// 6 dp fall back to scientific notation (`2e-8`) so sub-µ ranges stay legible.
pub(crate) fn format_tick(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string(); // also catches -0.0
    }
    // Smallest precision whose round-trip is within a relative epsilon of `v`.
    // The ticks come from `(t/step).round()*step` so they carry float noise
    // (0.30000000000000004); the tolerance snaps that back to "0.3".
    let mut chosen = format!("{v:.6}");
    for prec in 0..=6 {
        let s = format!("{v:.prec$}");
        if s.parse::<f64>()
            .is_ok_and(|p| (p - v).abs() <= v.abs() * 1e-9)
        {
            chosen = s;
            break;
        }
    }
    // A value too small to show at 6 dp prints as all zeros — fall back to
    // scientific notation ("2e-8") so a sub-µ range's ticks stay distinct
    // instead of all collapsing to "0" (the font renders `e`/`-`/digits).
    if chosen
        .trim_start_matches('-')
        .bytes()
        .all(|b| b == b'0' || b == b'.')
    {
        format!("{v:e}")
    } else {
        chosen
    }
}

/// Default legend image size — large enough for the title and the value-tick
/// labels (#371). Shared by every service that renders one (WMS
/// `GetLegendGraphic` without WIDTH/HEIGHT, the Maps/Tiles legend endpoints)
/// so a legend looks the same whichever API served it.
pub const LEGEND_DEFAULT_WIDTH: u32 = 180;
pub const LEGEND_DEFAULT_HEIGHT: u32 = 300;

/// `Cache-Control` for a legend response (image or JSON). A day is plenty for
/// a palette, but deliberately NOT `immutable`: colormaps and styles are
/// hot-reloadable, so a client must be able to revalidate.
pub const LEGEND_CACHE_CONTROL: &str = "public, max-age=86400";

/// Machine-readable legend description for a style, so a map client can draw
/// its own legend instead of embedding the rendered PNG.
///
/// One builder shared by WMS `GetLegendGraphic&FORMAT=application/json`, OGC
/// API Maps and OGC API Tiles — the three services must emit the identical
/// shape, and a copy per API layer would drift.
///
/// `parameter` and `unit` are resolved by the caller (the API layer knows its
/// own layer-name conventions and holds the engine's `RasterInfo`); empty or
/// absent values are omitted from the payload rather than emitted as `""`.
/// `nodataColor` appears only when the palette carries an explicit one.
/// An RGB composite has no stops; [`composite_legend_json`] is its variant.
///
/// A contour style (#1378) adds a `contour` member: `interval`, `base`,
/// `color`, `width`, `fill` and `description` (`"every 4 hPa"`). Lines
/// alone have no colour scale, so that legend has no `min`, `max`,
/// `interpolation` or `stops`; lines over a fill keep the fill's.
pub fn legend_json(
    style: &StyleInfo,
    parameter: Option<&str>,
    unit: Option<&str>,
) -> serde_json::Value {
    let unit = unit.map(str::trim).filter(|u| !u.is_empty());
    if let Some(contour) = style.contour.as_deref().filter(|c| !c.fill) {
        let mut legend = serde_json::json!({
            "style": style.name,
            "title": style.title,
            "contour": contour.legend_json(unit),
        });
        if let Some(p) = parameter.map(str::trim).filter(|p| !p.is_empty()) {
            legend["parameter"] = serde_json::json!(p);
        }
        if let Some(u) = unit {
            legend["unit"] = serde_json::json!(u);
        }
        return legend;
    }
    // domain_stops: a .pal display-threshold guard (one ULP below the
    // real minimum, or above the maximum in a palette reversed by a
    // high-to-low range, #872) is excluded so the end stop's value equals
    // the reported "min" — below-min values are simply absent from a
    // legend client's colormap, which reproduces the threshold behavior.
    // The style's palette carries that reversal and its `min` <= `max`.
    let stops: Vec<serde_json::Value> = style
        .palette
        .domain_stops()
        .iter()
        .map(|s| {
            serde_json::json!({
                "value": s.value,
                "color": Palette::color_hex(s.color),
            })
        })
        .collect();

    let mut legend = serde_json::json!({
        "style": style.name,
        "title": style.title,
        "min": style.min,
        "max": style.max,
        "interpolation": style.palette.interpolation.as_str(),
        "stops": stops,
    });

    if let Some(p) = parameter.map(str::trim).filter(|p| !p.is_empty()) {
        legend["parameter"] = serde_json::json!(p);
    }
    if let Some(u) = unit {
        legend["unit"] = serde_json::json!(u);
    }
    if let Some(nodata) = style.palette.nodata_color {
        legend["nodataColor"] = serde_json::json!(Palette::color_hex(nodata));
    }
    if let Some(contour) = &style.contour {
        legend["contour"] = contour.legend_json(unit);
    }

    legend
}

/// The legend image of `style`, the one entry point WMS GetLegendGraphic
/// and the Maps and Tiles legend endpoints render with: a contour style's
/// line swatch ([`render_contour_legend`], #1378), else the colour bar
/// ([`render_legend`]). `title` comes from [`legend_title`]; `unit` labels
/// the contour interval.
pub fn render_style_legend(
    style: &StyleInfo,
    unit: Option<&str>,
    width: u32,
    height: u32,
    format: ImageFormat,
    title: Option<&str>,
) -> Result<Vec<u8>, DataServerError> {
    match style.contour.as_deref() {
        Some(contour) => render_contour_legend(style, contour, unit, width, height, format, title),
        None => render_legend(
            style.colormap.as_ref(),
            style.min,
            style.max,
            width,
            height,
            format,
            title,
        ),
    }
}

/// Resolve the `(parameter, unit)` a legend describes from a style plus the
/// engine's raster metadata: the explicit request, then the style's parameter (set for
/// per-parameter styles) falling back to the collection's default parameter,
/// and that parameter's unit. Empty strings mean "unknown" and become
/// `None`, so the pair can be handed straight to [`legend_json`] /
/// [`legend_title`].
///
/// WMS resolves the parameter itself — a WMS layer name may carry it as a
/// `collection/parameter` segment, which takes precedence over the engine
/// default. Maps and Tiles have no such layer syntax and use this directly.
pub fn legend_parameter_unit(
    style: &StyleInfo,
    info: &ds_core::map_engine::RasterInfo,
    requested_parameter: Option<&str>,
) -> (Option<String>, Option<String>) {
    let parameter = requested_parameter
        .map(str::to_string)
        .or_else(|| style.parameter.clone())
        .or_else(|| Some(info.parameter.clone()).filter(|p| !p.is_empty()));
    let unit = info
        .parameter_unit(parameter.as_deref())
        .map(str::to_string);
    (parameter, unit)
}

/// The title for a rendered legend image: `"<parameter> (<unit>)"`, with the
/// style's own title on a second line for non-default styles.
///
/// Shared by every service that renders a legend PNG (WMS, Maps, Tiles) so the
/// three cannot drift. `parameter`/`unit` are resolved by the caller, as for
/// [`legend_json`]. `None` when nothing informative is known.
pub fn legend_title(
    style: &StyleInfo,
    parameter: Option<&str>,
    unit: Option<&str>,
) -> Option<String> {
    let parameter = parameter.map(str::trim).filter(|p| !p.is_empty());
    let unit = unit.map(str::trim).filter(|u| !u.is_empty());
    let param_unit = match (parameter, unit) {
        (Some(p), Some(u)) => Some(format!("{p} ({u})")),
        (Some(s), None) | (None, Some(s)) => Some(s.to_string()),
        (None, None) => None,
    };
    // "default"/"Default" carries no information — the colours already come
    // from the selected style, so only a named style earns the second line.
    let style_line = (style.name != "default")
        .then(|| style.title.trim().to_string())
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("default"));
    match (param_unit, style_line) {
        (Some(pu), Some(sl)) => Some(format!("{pu}\n{sl}")),
        (Some(s), None) | (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// Render a legend image showing the colormap scale.
///
/// Produces a vertical colour gradient (top = `max`, bottom = `min`) with a
/// bordered swatch, a nice-number tick scale with numeric value labels, and an
/// optional `title` (e.g. `"reflectivity (dBZ)"`). The title may contain
/// newlines to stack multiple lines — the WMS handler uses a second line for the
/// selected style's name. Labels are drawn with the embedded [`font`] so
/// `ds-render` stays framework-free.
///
/// The layout adapts to the requested size: the title and the tick labels are
/// each drawn only when there is room, so the function degrades gracefully to a
/// bare gradient for very small `width`/`height` (e.g. a 40×200 thumbnail) while
/// producing a fully labelled legend at the WMS default size.
pub fn render_legend(
    colormap: &dyn ColorMap,
    min: f64,
    max: f64,
    width: u32,
    height: u32,
    format: ImageFormat,
    title: Option<&str>,
) -> Result<Vec<u8>, DataServerError> {
    let mut rgba = legend_canvas(colormap, min, max, width, height, title, 0);
    encode_rgba(&mut rgba, width, height, format, None)
}

/// [`render_legend`]'s pixels before encoding, the colour bar ending
/// `reserve_bottom` pixels further up: a contour legend draws its line
/// swatch below it (#1378). `0` is [`render_legend`]'s own layout.
pub(crate) fn legend_canvas(
    colormap: &dyn ColorMap,
    min: f64,
    max: f64,
    width: u32,
    height: u32,
    title: Option<&str>,
    reserve_bottom: u32,
) -> Vec<u8> {
    // Normalise so the gradient always runs large-at-top → small-at-bottom even
    // if a caller passes the bounds reversed.
    let (min, max) = if min <= max { (min, max) } else { (max, min) };
    let span = max - min;

    const PAD: u32 = 4;
    const TEXT: [u8; 4] = [0, 0, 0, 255]; // opaque black labels
    const BORDER: [u8; 4] = [80, 80, 80, 255]; // grey swatch border
    const SCALE: u32 = 1;
    const TICK_LEN: u32 = 4; // tick mark length past the swatch
    const LABEL_GAP: u32 = 3; // gap between tick mark and its label
    const LINE_GAP: u32 = 2; // vertical gap between stacked title lines

    let mut rgba = vec![255u8; (width as usize * height as usize) * 4]; // white background

    // Reserve a title block at the top. The title may carry several lines
    // (newline-separated) — e.g. "<parameter> (<unit>)" plus the selected WMS
    // style's name — each drawn top-aligned. Drawn only when there's vertical
    // room for the whole block plus a usable gradient below; a single line
    // reduces to the original one-row reservation.
    let title_lines: Vec<&str> = title
        .map(|t| t.split('\n').filter(|l| !l.is_empty()).collect())
        .unwrap_or_default();
    let title_h = if title_lines.is_empty() {
        0
    } else {
        let n = title_lines.len() as u32;
        let block = n * font::GLYPH_H * SCALE + (n - 1) * LINE_GAP;
        if height >= PAD * 2 + block + 20 {
            for (i, line) in title_lines.iter().enumerate() {
                let ly = PAD + i as u32 * (font::GLYPH_H * SCALE + LINE_GAP);
                font::draw_text(
                    &mut rgba, width, height, PAD as i32, ly as i32, line, TEXT, SCALE,
                );
            }
            block + PAD // block + a small gap below it before the gradient
        } else {
            0
        }
    };

    // Will we have horizontal room for tick labels? Size the decision from the
    // *actual widest* label (e.g. "-32", "0.0008"), not a fixed 2-digit guess —
    // otherwise a narrow legend whose labels are wider than "00" would pass the
    // check and then clip the labels' right edge. Empty ticks (degenerate range)
    // → no labels, full-width swatch.
    let ticks = legend_ticks(min, max);
    let max_label_w = ticks
        .iter()
        .map(|v| font::text_width(&format_tick(*v), SCALE))
        .max()
        .unwrap_or(0);
    let want_labels =
        !ticks.is_empty() && width >= PAD * 2 + 12 + TICK_LEN + LABEL_GAP + max_label_w;

    let grad_x0 = PAD;

    // Swatch width: a slim bar when we're labelling (the labels carry the
    // information), or the historical ~40% when there's no room for labels.
    // Both branches must keep `grad_x0 + swatch_w <= width` — the swatch starts
    // at `grad_x0`, so capping at `width` alone would let the gradient loop spill
    // `grad_x0` columns past the row end into the next row (corruption, and an
    // out-of-bounds write at the smallest requestable sizes).
    let swatch_w = if want_labels {
        ((width / 6).clamp(14, 30)).min(width.saturating_sub(2 * PAD).max(1))
    } else {
        (width * 2 / 5).max(10).min(width.saturating_sub(grad_x0))
    };

    let grad_y0 = PAD + title_h;
    // Bottom of the swatch; `grad_h` is 0 when the image is too short to hold a
    // PAD-margined swatch below the title. All pixel writes below are bounds-
    // checked (via `set_px`), so a 0-height swatch simply draws nothing rather
    // than spilling past the buffer at pathologically small heights.
    let grad_h = height
        .saturating_sub(PAD)
        .saturating_sub(reserve_bottom)
        .saturating_sub(grad_y0);

    // Map a value to its pixel row in the gradient (top = max, bottom = min).
    let value_to_y = |value: f64| -> u32 {
        let frac = if span > 0.0 {
            ((max - value) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        grad_y0 + (frac * (grad_h.saturating_sub(1)) as f64).round() as u32
    };

    // Paint the gradient swatch. Colours are composited over white so a colormap
    // with transparent low values (e.g. radar dBZ below the floor) reads as a
    // solid faded swatch instead of a see-through strip.
    for gy in 0..grad_h {
        let frac = gy as f64 / (grad_h.saturating_sub(1).max(1)) as f64;
        let value = max - frac * span;
        let c = colormap.color(Some(value));
        let a = c[3] as u32;
        let over_white = |ch: u8| -> u8 { ((ch as u32 * a + 255 * (255 - a)) / 255) as u8 };
        let px = [over_white(c[0]), over_white(c[1]), over_white(c[2]), 255];
        let py = grad_y0 + gy;
        for gx in 0..swatch_w {
            set_px(&mut rgba, width, height, grad_x0 + gx, py, px);
        }
    }

    // 1px border around the swatch so it stands out against the white canvas.
    draw_rect_border(
        &mut rgba, width, height, grad_x0, grad_y0, swatch_w, grad_h, BORDER,
    );

    // Tick marks + numeric labels in the reserved right-hand area.
    if want_labels {
        let tick_x0 = grad_x0 + swatch_w;
        let label_x = tick_x0 + TICK_LEN + LABEL_GAP;
        let half_text = (font::GLYPH_H * SCALE) as i32 / 2;
        for v in &ticks {
            let v = *v;
            let py = value_to_y(v);
            // Short tick mark butting up against the swatch edge.
            for tx in 0..TICK_LEN {
                set_px(&mut rgba, width, height, tick_x0 + tx, py, TEXT);
            }
            // Label, vertically centred on the tick row.
            font::draw_text(
                &mut rgba,
                width,
                height,
                label_x as i32,
                py as i32 - half_text,
                &format_tick(v),
                TEXT,
                SCALE,
            );
        }
    }

    rgba
}

/// Write one RGBA pixel, clipped to the buffer bounds. The legend's geometry can
/// place a swatch row or tick mark off-canvas at pathologically small sizes; this
/// keeps every write safe so the renderer degrades to "draws nothing" instead of
/// panicking.
#[inline]
fn set_px(rgba: &mut [u8], width: u32, height: u32, x: u32, y: u32, color: [u8; 4]) {
    if x < width && y < height {
        let idx = ((y * width + x) * 4) as usize;
        rgba[idx..idx + 4].copy_from_slice(&color);
    }
}

/// Draw a 1px rectangle outline into an RGBA buffer. `(x, y)` is the top-left
/// corner, `w`×`h` the size. Clipped to the buffer bounds.
#[allow(clippy::too_many_arguments)]
fn draw_rect_border(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: [u8; 4],
) {
    if w == 0 || h == 0 {
        return;
    }
    let mut put = |px: u32, py: u32| {
        if px < width && py < height {
            let idx = ((py * width + px) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    };
    let x1 = x + w - 1;
    let y1 = y + h - 1;
    for px in x..=x1 {
        put(px, y);
        put(px, y1);
    }
    for py in y..=y1 {
        put(x, py);
        put(x1, py);
    }
}

/// Colorize a raster tile into an RGBA buffer using a colormap.
///
/// The `U8` variant takes the #206 fast path: bake the colormap into a
/// 256-entry LUT (256 colormap evaluations instead of one per pixel) and
/// index it by the raw byte — no per-pixel float decode, boxing, or dyn
/// dispatch. The LUT entry is *defined* as `colormap.color(value_at(i))`,
/// so the output is byte-identical to boxing the same samples to `F64`.
/// `F32` (#475) evaluates the colormap per pixel on
/// [`RasterValues::decode_f32`](ds_core::map_engine::RasterValues::decode_f32)
/// — the boxed view by definition — reading 4 bytes per pixel instead of 16.
pub(crate) fn colorize(tile: &RasterTile, colormap: &dyn ColorMap) -> Vec<u8> {
    use ds_core::map_engine::RasterValues;
    let mut rgba = Vec::with_capacity((tile.width * tile.height * 4) as usize);
    match &tile.values {
        RasterValues::F64(values) => {
            for value in values {
                let color = colormap.color(*value);
                rgba.extend_from_slice(&color);
            }
        }
        RasterValues::U8 {
            data,
            nodata,
            gain,
            offset,
        } => {
            let mut lut = [[0u8; 4]; 256];
            for (raw, entry) in lut.iter_mut().enumerate() {
                let value = if Some(raw as u8) == *nodata {
                    None
                } else {
                    Some(raw as f64 * gain + offset)
                };
                *entry = colormap.color(value);
            }
            for &raw in data {
                rgba.extend_from_slice(&lut[raw as usize]);
            }
        }
        // The common no-sentinel case gets its own loop so the per-pixel
        // sentinel compare folds away (measured ~8% of this loop).
        RasterValues::F32 { data, nodata: None } => {
            for &raw in data {
                let color = colormap.color(RasterValues::decode_f32(raw, None));
                rgba.extend_from_slice(&color);
            }
        }
        RasterValues::F32 { data, nodata } => {
            for &raw in data {
                let color = colormap.color(RasterValues::decode_f32(raw, *nodata));
                rgba.extend_from_slice(&color);
            }
        }
    }
    rgba
}

/// [`colorize`] of the `width × height` window of `tile` whose top-left
/// pixel is `(x0, y0)`, without copying the tile: a contour render's fill
/// is its grown read's interior (#1378). Each pixel takes exactly the
/// colour [`colorize`] gives it, `U8` through the same 256-entry LUT. The
/// window must lie inside the tile.
pub(crate) fn colorize_window(
    tile: &RasterTile,
    colormap: &dyn ColorMap,
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    use ds_core::map_engine::RasterValues;
    debug_assert!(x0 + width <= tile.width && y0 + height <= tile.height);
    let stride = tile.width as usize;
    let rows = (y0 as usize..(y0 + height) as usize)
        .map(|y| y * stride + x0 as usize..y * stride + (x0 + width) as usize);
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    match &tile.values {
        RasterValues::F64(values) => {
            for row in rows {
                for value in &values[row] {
                    rgba.extend_from_slice(&colormap.color(*value));
                }
            }
        }
        RasterValues::U8 {
            data,
            nodata,
            gain,
            offset,
        } => {
            let mut lut = [[0u8; 4]; 256];
            for (raw, entry) in lut.iter_mut().enumerate() {
                let value = if Some(raw as u8) == *nodata {
                    None
                } else {
                    Some(raw as f64 * gain + offset)
                };
                *entry = colormap.color(value);
            }
            for row in rows {
                for &raw in &data[row] {
                    rgba.extend_from_slice(&lut[raw as usize]);
                }
            }
        }
        RasterValues::F32 { data, nodata } => {
            for row in rows {
                for &raw in &data[row] {
                    let color = colormap.color(RasterValues::decode_f32(raw, *nodata));
                    rgba.extend_from_slice(&color);
                }
            }
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_core::map_engine::RasterTile;

    /// The advertised list, the parser and the served `Content-Type` agree
    /// (#161, #167). The match has no wildcard, so a new variant fails to
    /// compile until it is listed here.
    #[test]
    fn every_media_type_parses_to_the_format_served_as_it() {
        let listed = |format: ImageFormat| match format {
            ImageFormat::Png | ImageFormat::Jpeg { .. } | ImageFormat::Webp { .. } => {
                ImageFormat::MIME_TYPES.contains(&format.content_type())
            }
        };
        for format in [ImageFormat::Png, ImageFormat::JPEG, ImageFormat::WEBP] {
            assert!(listed(format), "{format:?}");
            assert_eq!(ImageFormat::from_mime(format.content_type()), Some(format));
        }
        for mime in ImageFormat::MIME_TYPES {
            let format = ImageFormat::from_mime(mime).unwrap_or_else(|| panic!("{mime}"));
            assert_eq!(format.content_type(), *mime);
        }
        for other in [
            "",
            "png",
            "IMAGE/PNG",
            "image/png ",
            "image/gif",
            "image/png; mode=8bit",
        ] {
            assert_eq!(ImageFormat::from_mime(other), None, "{other:?}");
        }
    }

    /// Build a `StyleInfo` over a builtin palette for the legend tests.
    fn style_over(palette: &str, name: &str, title: &str, min: f64, max: f64) -> StyleInfo {
        let palette = builtin_palette_arc(palette).expect("builtin palette");
        StyleInfo {
            name: name.to_string(),
            title: title.to_string(),
            colormap: Arc::new(LinearColorMap::new(palette.stops.clone())),
            palette,
            min,
            max,
            parameter: None,
            contour: None,
        }
    }

    #[test]
    fn layer_collection_match_covers_exact_parameter_and_derived_ids() {
        // Exact id, `{id}/{parameter}` WMS layers, `{id}-{nod}` per-site ids.
        assert!(layer_belongs_to_collection("radar", "radar"));
        assert!(layer_belongs_to_collection("radar/DBZH", "radar"));
        assert!(layer_belongs_to_collection("radar-fivih", "radar"));
        // Unrelated ids and substring-but-not-boundary names stay.
        assert!(!layer_belongs_to_collection("radar2", "radar"));
        assert!(!layer_belongs_to_collection("lightning", "radar"));
        assert!(!layer_belongs_to_collection("radar", "radar-fivih"));
    }

    #[test]
    fn rendered_cache_evicts_one_collection_only() {
        let key_for = |layer: &str| CacheKey {
            layer: layer.to_string(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:4326".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: None,
            parameter: None,
            z: None,
            reference_time: None,
            content_version: 0,
            background: Background::default(),
        };
        let cache = RenderedCache::new(1);
        cache.insert(
            key_for("radar"),
            CachedRendered::new(Bytes::from_static(b"a")),
        );
        cache.insert(
            key_for("radar/DBZH"),
            CachedRendered::new(Bytes::from_static(b"b")),
        );
        cache.insert(
            key_for("lightning"),
            CachedRendered::new(Bytes::from_static(b"c")),
        );
        cache.evict_collection("radar");
        assert!(cache.get(&key_for("radar")).is_none());
        assert!(cache.get(&key_for("radar/DBZH")).is_none());
        assert!(cache.get(&key_for("lightning")).is_some());
    }

    /// A .pal-guarded palette emits a self-consistent legend: stops start
    /// at the reported min (the guard is filtered), no ULP artifact.
    #[test]
    fn legend_json_filters_pal_guard_stop() {
        // Build the StyleInfo the way the resolver does, from a registry
        // holding a guarded .pal palette.
        let mut reg = crate::PaletteRegistry::with_builtins();
        reg.insert(crate::parse_pal("x", "Color: 10 1 2 3\nColor: 50 4 5 6\n").unwrap())
            .unwrap();
        let r = crate::StyleContext::new(reg)
            .build_colormap(&crate::StyleSpec {
                colormap: Some("x"),
                color_stops: &[],
                min: None,
                max: None,
            })
            .unwrap();
        let style = StyleInfo {
            name: "default".into(),
            title: "Default".into(),
            colormap: r.colormap,
            palette: r.palette,
            min: r.min,
            max: r.max,
            parameter: None,
            contour: None,
        };
        let json = legend_json(&style, None, None);
        assert_eq!(json["min"], 10.0);
        let stops = json["stops"].as_array().unwrap();
        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0]["value"], 10.0); // == min, guard filtered
        assert_eq!(stops[0]["color"], "#010203");
    }

    /// The style a resolved colormap gives, as the server builds it.
    fn resolved_style(r: crate::ResolvedColormap) -> StyleInfo {
        StyleInfo {
            name: "default".into(),
            title: "Default".into(),
            colormap: r.colormap,
            palette: r.palette,
            min: r.min,
            max: r.max,
            parameter: None,
            contour: None,
        }
    }

    /// A range given high to low (#872): the JSON legend reports the range
    /// low to high with the palette's stops reversed, a `.pal` guard left
    /// out at the end it moved to, and the legend image is the upright
    /// one's colour bar upside down.
    #[test]
    fn legends_of_an_inverted_range_show_the_palette_reversed() {
        let mut reg = crate::PaletteRegistry::with_builtins();
        reg.insert(crate::parse_pal("x", "Color: 10 1 2 3\nColor: 50 4 5 6\n").unwrap())
            .unwrap();
        let ctx = crate::StyleContext::new(reg);
        let style = |name, min, max| {
            resolved_style(
                ctx.build_colormap(&crate::StyleSpec {
                    colormap: Some(name),
                    min: Some(min),
                    max: Some(max),
                    ..crate::StyleSpec::default()
                })
                .unwrap(),
            )
        };
        let viridis = builtin_palette("viridis").unwrap();
        let hex = |c| serde_json::json!(Palette::color_hex(c));
        let json = legend_json(&style("viridis", 100.0, 0.0), None, None);
        assert_eq!(
            (json["min"].as_f64(), json["max"].as_f64()),
            (Some(0.0), Some(100.0))
        );
        let stops = json["stops"].as_array().unwrap();
        assert_eq!(stops.len(), viridis.stops.len());
        assert_eq!(stops[0]["value"], 0.0);
        assert_eq!(stops[0]["color"], hex(viridis.stops.last().unwrap().color));
        assert_eq!(stops[stops.len() - 1]["value"], 100.0);
        assert_eq!(stops[stops.len() - 1]["color"], hex(viridis.stops[0].color));

        let json = legend_json(&style("x", 50.0, 10.0), None, None);
        assert_eq!(
            (json["min"].as_f64(), json["max"].as_f64()),
            (Some(10.0), Some(50.0))
        );
        assert_eq!(
            json["stops"],
            serde_json::json!([
                {"value": 10.0, "color": "#040506"},
                {"value": 50.0, "color": "#010203"},
            ])
        );

        // The image: each swatch row is the upright legend's mirrored row.
        // Over 0..10 the float LUT draws both, so only its steps differ.
        let (w, h) = (LEGEND_DEFAULT_WIDTH, LEGEND_DEFAULT_HEIGHT);
        let canvas =
            |s: &StyleInfo| legend_canvas(s.colormap.as_ref(), s.min, s.max, w, h, None, 0);
        let (upright, inverted) = (style("viridis", 0.0, 10.0), style("viridis", 10.0, 0.0));
        let (up, down) = (canvas(&upright), canvas(&inverted));
        let px = |rgba: &[u8], y: u32| {
            let i = ((y * w + 10) * 4) as usize;
            [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
        };
        // No title: the swatch spans rows 4..h-4, its border on the outer
        // two.
        let (top, bottom) = (5, h - 6);
        assert_ne!(px(&down, top), px(&down, bottom));
        for y in top..=bottom {
            let (got, want) = (px(&down, y), px(&up, top + bottom - y));
            assert!(
                got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 2),
                "row {y}: {got:?} vs {want:?}"
            );
        }
        // Viridis's top colour now heads the bar at the bottom of the range.
        let last = viridis.stops.last().unwrap().color;
        assert!(px(&down, bottom)
            .iter()
            .zip(last)
            .all(|(g, w)| g.abs_diff(w) <= 2));
        assert!(render_style_legend(&inverted, None, w, h, ImageFormat::Png, None).is_ok());
    }

    #[test]
    fn legend_json_carries_every_palette_stop_and_range() {
        let style = style_over("radar_dbz", "default", "Default", -32.0, 94.5);
        let legend = legend_json(&style, Some("DBZH"), Some("dBZ"));

        assert_eq!(legend["style"], "default");
        assert_eq!(legend["title"], "Default");
        assert_eq!(legend["parameter"], "DBZH");
        assert_eq!(legend["unit"], "dBZ");
        assert_eq!(legend["min"], -32.0);
        assert_eq!(legend["max"], 94.5);
        assert_eq!(legend["interpolation"], "linear");
        // No explicit nodata colour on a builtin → the key is omitted, not null.
        assert!(legend.get("nodataColor").is_none());

        let stops = legend["stops"].as_array().expect("stops array");
        assert_eq!(stops.len(), style.palette.stops.len());
        // First radar_dbz stop is fully transparent → 8-digit hex; a solid
        // stop is 6-digit.
        assert_eq!(stops[0]["value"], 0.0);
        assert_eq!(stops[0]["color"], "#00000000");
        assert_eq!(stops[2]["value"], 5.1);
        assert_eq!(stops[2]["color"], "#0080FF");
    }

    #[test]
    fn legend_json_omits_unknown_parameter_and_unit() {
        let style = style_over("viridis", "default", "Default", 0.0, 1.0);
        let legend = legend_json(&style, None, Some("   "));
        assert!(legend.get("parameter").is_none());
        assert!(legend.get("unit").is_none(), "blank unit must be omitted");
    }

    #[test]
    fn legend_json_emits_step_interpolation_and_nodata_colour() {
        let mut palette = Palette::new(
            "classes",
            vec![
                ColorStop {
                    value: 0.0,
                    color: [0, 0, 0, 255],
                },
                ColorStop {
                    value: 1.0,
                    color: [255, 255, 255, 255],
                },
            ],
            Interpolation::Step,
        );
        palette.nodata_color = Some([0, 0, 0, 0]);
        let palette = Arc::new(palette);
        let style = StyleInfo {
            name: "classes".to_string(),
            title: "Classes".to_string(),
            colormap: Arc::new(LinearColorMap::new(palette.stops.clone())),
            palette,
            min: 0.0,
            max: 1.0,
            parameter: Some("class".to_string()),
            contour: None,
        };
        let legend = legend_json(&style, style.parameter.as_deref(), None);
        assert_eq!(legend["interpolation"], "step");
        assert_eq!(legend["nodataColor"], "#00000000");
        assert_eq!(legend["parameter"], "class");
    }

    #[test]
    fn legends_resolve_units_after_parameter_selection() {
        use ds_core::map_engine::{ParameterInfo, RasterInfo};
        let mut info = RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: None,
            times: vec![],
            parameter: "t2m".into(),
            unit: "°C".into(),
            parameters: [
                ("t2m", "°C"),
                ("msl", "hPa"),
                ("ws", "m/s"),
                ("unknown", ""),
            ]
            .map(|(name, unit)| ParameterInfo {
                name: name.into(),
                title: name.into(),
                unit: unit.into(),
            })
            .into(),
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: vec![],
            native_grid: None,
        };
        let mut style = style_over("viridis", "default", "Default", 0.0, 1.0);
        for (requested, styled, expected, expected_unit) in [
            (None, None, "t2m", Some("°C")),
            (None, Some("msl"), "msl", Some("hPa")),
            (Some("ws"), Some("msl"), "ws", Some("m/s")),
            (Some("unknown"), None, "unknown", None),
            (Some("absent"), None, "absent", None),
        ] {
            style.parameter = styled.map(str::to_string);
            let (parameter, unit) = legend_parameter_unit(&style, &info, requested);
            assert_eq!(parameter.as_deref(), Some(expected));
            assert_eq!(unit.as_deref(), expected_unit);
            let json = legend_json(&style, parameter.as_deref(), unit.as_deref());
            assert_eq!(json.get("unit").and_then(|v| v.as_str()), expected_unit);
            let title = legend_title(&style, parameter.as_deref(), unit.as_deref()).unwrap();
            assert_eq!(
                title,
                expected_unit
                    .map(|u| format!("{expected} ({u})"))
                    .unwrap_or(expected.into())
            );
        }
        // Single-band engines keep their legacy default unit. An explicitly
        // unknown descriptor takes precedence over that legacy field.
        info.parameters.clear();
        assert_eq!(info.parameter_unit(None), Some("°C"));
        assert_eq!(info.parameter_unit(Some("msl")), None);
        info.parameters.push(ParameterInfo {
            name: "t2m".into(),
            title: "Temperature".into(),
            unit: String::new(),
        });
        assert_eq!(info.parameter_unit(None), None);
    }

    #[test]
    fn legend_title_combines_parameter_unit_and_named_style() {
        let default = style_over("radar_dbz", "default", "Default", 0.0, 70.0);
        assert_eq!(
            legend_title(&default, Some("DBZH"), Some("dBZ")).as_deref(),
            Some("DBZH (dBZ)")
        );
        assert_eq!(
            legend_title(&default, Some("DBZH"), None).as_deref(),
            Some("DBZH")
        );
        assert_eq!(legend_title(&default, None, None), None);

        let named = style_over("radar_fmi", "radar_fmi", "FMI Radar", 0.0, 70.0);
        assert_eq!(
            legend_title(&named, Some("DBZH"), Some("dBZ")).as_deref(),
            Some("DBZH (dBZ)\nFMI Radar"),
            "a named style adds its own title on a second line"
        );
        // A named style whose title is still "Default" adds nothing.
        let noise = style_over("viridis", "viridis", "Default", 0.0, 1.0);
        assert_eq!(legend_title(&noise, Some("t"), None).as_deref(), Some("t"));
    }

    #[test]
    fn empty_tile_is_deterministic_and_memoized() {
        let a = empty_tile(64, 48, ImageFormat::Png).expect("encode empty tile");
        let b = empty_tile(64, 48, ImageFormat::Png).expect("encode empty tile");
        // Same dimensions → identical bytes + ETag (the second call is a cache
        // hit), so browsers can revalidate empty responses across requests.
        assert_eq!(a.etag(), b.etag(), "same (w,h) must yield a stable ETag");
        assert_eq!(
            a.bytes(),
            b.bytes(),
            "same (w,h) must yield identical bytes"
        );
        assert_eq!(a.bytes().as_ptr(), b.bytes().as_ptr(), "one encode");
        // Different dimensions → different content (and a different ETag).
        let c = empty_tile(100, 100, ImageFormat::Png).expect("encode empty tile");
        assert_ne!(a.etag(), c.etag(), "different (w,h) must differ");
        assert!(!a.bytes().is_empty(), "an empty tile is still a real PNG");
    }

    /// #1093: the WMS error tile is memoized like the empty image. Two
    /// failures of one size and format share one encode (the same
    /// allocation), each entry is the shared encoder's image of the red pixel
    /// in its format, over its background, and the error tile never aliases
    /// the empty image of the same key.
    #[test]
    fn error_tile_is_memoized_per_size_background_and_format() {
        let (w, h) = (37, 23);
        let red = ERROR_TILE_RGBA.repeat((w * h) as usize);
        let first = error_tile(w, h, None, ImageFormat::Png).unwrap();
        let second = error_tile(w, h, None, ImageFormat::Png).unwrap();
        assert_eq!(
            first.bytes().as_ptr(),
            second.bytes().as_ptr(),
            "the second error tile is the first one's bytes, not a second encode"
        );
        assert_eq!(first.etag(), second.etag());
        assert_eq!(first.bytes().as_ref(), encode_png(&red, w, h).unwrap());

        let white = [255, 255, 255];
        let jpeg = error_tile(w, h, Some(white), ImageFormat::Jpeg { quality: 40 }).unwrap();
        let mut on_white = red.clone();
        flatten_onto(&mut on_white, white);
        assert_eq!(
            jpeg.bytes().as_ref(),
            encode_jpeg(&on_white, w, h, 40).unwrap()
        );
        let webp = error_tile(w, h, None, ImageFormat::WEBP).unwrap();
        assert_eq!(webp.bytes().as_ref(), encode_webp(&red, w, h, 100).unwrap());

        for (other, what) in [
            (
                error_tile(w, h, Some(white), ImageFormat::Png),
                "a background",
            ),
            (error_tile(w + 1, h, None, ImageFormat::Png), "another size"),
            (
                background_tile(w, h, None, ImageFormat::Png),
                "the empty image",
            ),
        ] {
            assert_ne!(
                other.unwrap().etag(),
                first.etag(),
                "{what} is another entry"
            );
        }
        assert_eq!(
            error_tile(w, h, None, ImageFormat::Png)
                .unwrap()
                .bytes()
                .as_ptr(),
            first.bytes().as_ptr(),
            "the other entries did not replace the first"
        );
    }

    /// Concurrent failures of one size wait for one encode instead of each
    /// encoding the same image: every caller gets the same allocation.
    #[test]
    fn concurrent_error_tiles_share_one_encode() {
        let (w, h, format) = (311, 197, ImageFormat::Jpeg { quality: 61 });
        let barrier = std::sync::Barrier::new(8);
        let pointers: Vec<usize> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let tile = error_tile(w, h, Some([0, 0, 0]), format).unwrap();
                        tile.bytes().as_ptr() as usize
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        assert!(
            pointers.iter().all(|&p| p == pointers[0]),
            "one encode shared by every caller: {pointers:?}"
        );
    }

    #[test]
    fn background_tile_is_opaque_and_keyed_by_colour() {
        let png = ImageFormat::Png;
        let transparent = background_tile(8, 4, None, png).expect("encode");
        assert_eq!(
            transparent.etag(),
            empty_tile(8, 4, png).expect("encode").etag(),
            "None is the transparent empty tile"
        );
        let bg = [0x33, 0x66, 0x99];
        let opaque = background_tile(8, 4, Some(bg), png).expect("encode");
        assert_ne!(opaque.etag(), transparent.etag());
        assert_eq!(
            opaque.etag(),
            background_tile(8, 4, Some(bg), png).expect("encode").etag(),
            "memoized per (w, h, background)"
        );
        assert_ne!(
            opaque.etag(),
            background_tile(8, 4, Some([255, 255, 255]), png)
                .expect("encode")
                .etag()
        );
        // Every pixel decodes to the opaque background.
        let mut reader = png::Decoder::new(std::io::Cursor::new(opaque.bytes().to_vec()))
            .read_info()
            .unwrap();
        let (plte, trns) = (
            reader.info().palette.as_deref().map(<[u8]>::to_vec),
            reader.info().trns.is_some(),
        );
        assert_eq!(plte.as_deref(), Some(&bg[..]), "one opaque palette entry");
        assert!(!trns, "no transparency chunk");
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        assert!(buf[..frame.buffer_size()].iter().all(|&i| i == 0));
    }

    /// #1091: the all-nodata image is the format and quality asked for, with
    /// one memo entry per `(width, height, background, format)`: a PNG and a
    /// JPEG of one size, or two qualities of one format, never share bytes.
    #[test]
    fn empty_tile_cache_keys_format_and_quality() {
        let (w, h) = (24, 16);
        let png = empty_tile(w, h, ImageFormat::Png).expect("png");
        let jpeg = empty_tile(w, h, ImageFormat::JPEG).expect("jpeg");
        let lossless = empty_tile(w, h, ImageFormat::WEBP).expect("webp");
        let lossy = empty_tile(w, h, ImageFormat::Webp { quality: 60 }).expect("webp");
        assert!(png.bytes().starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(jpeg.bytes().starts_with(&[0xFF, 0xD8, 0xFF]), "a JPEG");
        for webp in [&lossless, &lossy] {
            assert_eq!(&webp.bytes()[..4], b"RIFF");
            assert_eq!(&webp.bytes()[8..12], b"WEBP");
        }
        // Lossless is one VP8L chunk; lossy with alpha is the extended
        // container (VP8X + ALPH + VP8).
        assert_eq!(&lossless.bytes()[12..16], b"VP8L");
        assert_eq!(&lossy.bytes()[12..16], b"VP8X");

        // Two JPEG qualities: different quantisation tables, different bytes.
        let q85 = jpeg.bytes().clone();
        let q20 = empty_tile(w, h, ImageFormat::Jpeg { quality: 20 }).expect("jpeg");
        assert_ne!(q20.bytes(), &q85);
        assert_ne!(q20.etag(), jpeg.etag());

        // Each entry is what the shared encoder makes of the empty image, so a
        // later call of another format cannot have overwritten it.
        let transparent = vec![0u8; (w * h * 4) as usize];
        assert_eq!(
            jpeg.bytes().as_ref(),
            encode_jpeg(&transparent, w, h, DEFAULT_JPEG_QUALITY).unwrap(),
        );
        assert_eq!(
            lossy.bytes().as_ref(),
            encode_webp(&transparent, w, h, 60).unwrap(),
        );
        assert_eq!(
            empty_tile(w, h, ImageFormat::Png).unwrap().bytes(),
            png.bytes()
        );
        assert_eq!(
            empty_tile(w, h, ImageFormat::JPEG).unwrap().bytes(),
            &q85,
            "memoized per format: the q20 JPEG did not replace the q85 one"
        );

        // WebP keeps the alpha: every pixel decodes transparent.
        let decoded = webp::Decoder::new(lossless.bytes()).decode().unwrap();
        assert!(decoded.is_alpha());
        assert!(decoded.as_chunks::<4>().0.iter().all(|p| p[3] == 0));
    }

    /// A background in a non-PNG format: JPEG and WebP of a solid BGCOLOR,
    /// keyed apart from the transparent image of that format.
    #[test]
    fn background_tile_in_jpeg_and_webp() {
        let (w, h) = (16, 8);
        let bg = [0x33, 0x66, 0x99];
        let mut solid = vec![0u8; (w * h * 4) as usize];
        flatten_onto(&mut solid, bg);

        let jpeg = background_tile(w, h, Some(bg), ImageFormat::Jpeg { quality: 70 }).unwrap();
        assert_eq!(
            jpeg.bytes().as_ref(),
            encode_jpeg(&solid, w, h, 70).unwrap(),
            "JPEG of the solid background at the requested quality"
        );
        assert_ne!(
            jpeg.etag(),
            empty_tile(w, h, ImageFormat::Jpeg { quality: 70 })
                .unwrap()
                .etag(),
            "the white no-background JPEG is another entry"
        );

        let webp = background_tile(w, h, Some(bg), ImageFormat::WEBP).unwrap();
        let decoded = webp::Decoder::new(webp.bytes()).decode().unwrap();
        // An opaque lossless WebP may decode without an alpha channel.
        let channels = if decoded.is_alpha() { 4 } else { 3 };
        assert!(decoded
            .chunks_exact(channels)
            .all(|p| p[..3] == bg && (channels == 3 || p[3] == 255)));
    }

    /// #894: the all-nodata image of an OGC API - Maps background. Uniform,
    /// or with every pixel on the Earth or none, it is the memoized solid
    /// image of the one fill that shows; with void pixels painted apart, it
    /// is painted row by row, those rows' columns off the Earth in the void
    /// fill.
    #[test]
    fn empty_map_paints_the_fill_and_the_void() {
        let png = ImageFormat::Png;
        let (w, h) = (4, 2);
        let red = [255, 0, 0];
        let blue = [0, 0, 255];
        let split = Background {
            fill: Fill::Opaque(red),
            void: Fill::Clear(blue),
        };
        let solid = |fill| filled_tile(w, h, fill, png).unwrap().etag().to_owned();
        for (background, earth, shown) in [
            (
                Background::uniform(Fill::Clear(red)),
                None,
                Fill::Clear(red),
            ),
            (split, None, Fill::Opaque(red)),
            (split, Some(vec![0..0, 0..0]), Fill::Clear(blue)),
            (
                Background::uniform(Fill::Opaque(blue)),
                Some(vec![0..2, 0..0]),
                Fill::Opaque(blue),
            ),
        ] {
            let image = empty_map(w, h, background, earth.as_deref(), png).unwrap();
            assert_eq!(image.etag(), solid(shown), "{background:?} {earth:?}");
        }
        // Row 0 on the Earth in columns 1..3, row 1 off it.
        let image = empty_map(w, h, split, Some(&[1..3, 0..0]), png).unwrap();
        let mut expected = vec![0u8; (w * h * 4) as usize];
        split.paint(&mut expected, w, Some(&[1..3, 0..0]));
        assert_eq!(image.bytes().as_ref(), encode_png(&expected, w, h).unwrap());
        let pixels: Vec<&[u8]> = expected.chunks(4).collect();
        assert_eq!(pixels[0], [0, 0, 255, 0]);
        assert_eq!(pixels[1], [255, 0, 0, 255]);
        assert_eq!(pixels[4], [0, 0, 255, 0]);
        // A uniform keep is the transparent empty tile itself.
        assert_eq!(
            filled_tile(w, h, Fill::Keep, png).unwrap().etag(),
            empty_tile(w, h, png).unwrap().etag()
        );
    }

    /// The #206 correctness property: colorizing a `U8` tile through the
    /// 256-entry LUT must produce RGBA byte-identical to boxing the same
    /// samples to `F64` — nodata sentinel, gain/offset decode, and every
    /// colormap edge included. If this ever breaks, the fast path is
    /// changing WHAT is rendered, not just how.
    #[test]
    fn u8_lut_colorize_matches_boxed_f64_exactly() {
        use ds_core::map_engine::RasterValues;
        // Every possible raw byte, plus the sentinel scattered through.
        let data: Vec<u8> = (0..=255u8).chain([255, 0, 128, 255]).collect();
        let (gain, offset, nodata) = (0.5, -32.0, Some(255u8));
        let boxed: Vec<Option<f64>> = data
            .iter()
            .map(|&raw| {
                if Some(raw) == nodata {
                    None
                } else {
                    Some(raw as f64 * gain + offset)
                }
            })
            .collect();
        let w = data.len() as u32;
        let u8_tile = RasterTile {
            width: w,
            height: 1,
            values: RasterValues::U8 {
                data,
                nodata,
                gain,
                offset,
            },
        };
        let f64_tile = RasterTile {
            width: w,
            height: 1,
            values: boxed.into(),
        };
        // A colormap whose stops sit at fractional dBZ values, so rounding
        // behaviour is exercised, over the packed byte range; also given
        // high to low, which draws it reversed (#872), and as the
        // integer-LUT-wrapped colormap a reversed style resolves to.
        let reversed_style = crate::StyleContext::with_builtins()
            .build_colormap(&crate::StyleSpec {
                colormap: Some("wind_speed"),
                min: Some(60.0),
                max: Some(-20.0),
                ..crate::StyleSpec::default()
            })
            .unwrap();
        let cmaps: [&dyn ColorMap; 3] = [
            &LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 95.5),
            &LutColorMap::from_builtin(BuiltinColormap::RadarDbz, 95.5, -32.0),
            reversed_style.colormap.as_ref(),
        ];
        for cmap in cmaps {
            assert_eq!(
                colorize(&u8_tile, cmap),
                colorize(&f64_tile, cmap),
                "U8 LUT colorize must be byte-identical to the boxed F64 path"
            );
        }
    }

    /// The #475 counterpart for `F32`: colorizing the compact float form
    /// must be byte-identical to boxing the same samples to `F64` — the
    /// sentinel and NaN/±∞ transparent, every other sample widened exactly,
    /// including values straddling LUT bin edges and outside the range.
    #[test]
    fn f32_colorize_matches_boxed_f64_exactly() {
        use ds_core::map_engine::RasterValues;
        let (min, max) = (-40.0f64, 40.0f64);
        let bin = (max - min) / 4095.0;
        let mut data: Vec<f32> = vec![
            -9999.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.0,
            f32::MIN_POSITIVE / 2.0,
            -1000.0,
            1000.0,
            min as f32,
            max as f32,
        ];
        // Dense sweep across the range, plus both neighbours of every
        // LUT rounding edge in a stretch of it.
        data.extend((0..4000).map(|i| (min + i as f64 * 0.0213) as f32));
        for k in 1800..1900 {
            let edge = (min + (k as f64 + 0.5) * bin) as f32;
            data.extend([edge.next_down(), edge, edge.next_up()]);
        }
        let lut = LutColorMap::from_builtin(BuiltinColormap::Temperature, min, max);
        let stops = builtin_palette("temperature")
            .expect("builtin palette")
            .stops
            .clone();
        let linear = LinearColorMap::new(stops.clone());
        // The same over the range given high to low (#872).
        let reversed_lut = LutColorMap::from_builtin(BuiltinColormap::Temperature, max, min);
        let reversed_linear = LinearColorMap::reversed_over(stops, min, max);
        // Tells a boxed `None` from a non-finite `Some`, which the builtin
        // colormaps render alike: pins that NaN/±∞ decode to `None`.
        struct NonFiniteProbe;
        impl ColorMap for NonFiniteProbe {
            fn color(&self, value: Option<f64>) -> [u8; 4] {
                match value {
                    None => [0, 0, 0, 0],
                    Some(v) if !v.is_finite() => [255, 0, 0, 255],
                    Some(v) => [0, 0, v.clamp(0.0, 255.0) as u8, 255],
                }
            }
        }
        // Both colorize arms: with a sentinel, and without one (where
        // -9999 is a real, below-range value).
        for nodata in [Some(-9999.0f32), None] {
            let boxed: Vec<Option<f64>> = data
                .iter()
                .map(|&raw| (raw.is_finite() && Some(raw) != nodata).then_some(raw as f64))
                .collect();
            let w = data.len() as u32;
            let f32_tile = RasterTile {
                width: w,
                height: 1,
                values: RasterValues::F32 {
                    data: data.clone(),
                    nodata,
                },
            };
            let f64_tile = RasterTile {
                width: w,
                height: 1,
                values: boxed.into(),
            };
            for cmap in [
                &lut as &dyn ColorMap,
                &linear,
                &reversed_lut,
                &reversed_linear,
                &NonFiniteProbe,
            ] {
                assert_eq!(
                    colorize(&f32_tile, cmap),
                    colorize(&f64_tile, cmap),
                    "F32 colorize must be byte-identical to the boxed F64 path \
                     (nodata {nodata:?})"
                );
            }
        }
    }

    #[test]
    fn test_render_tile_png_produces_valid_png() {
        let tile = RasterTile {
            width: 4,
            height: 4,
            values: (0..16)
                .map(|i| Some(i as f64 / 15.0))
                .collect::<Vec<_>>()
                .into(),
        };
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Grayscale, 0.0, 1.0);
        let png_bytes = render_tile_png(&tile, &cmap).unwrap();
        assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn test_render_tile_jpeg() {
        let tile = RasterTile {
            width: 4,
            height: 4,
            values: (0..16)
                .map(|i| Some(i as f64 / 15.0))
                .collect::<Vec<_>>()
                .into(),
        };
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Grayscale, 0.0, 1.0);
        let jpeg_bytes = render_tile(&tile, &cmap, ImageFormat::JPEG).unwrap();
        assert!(jpeg_bytes[0] == 0xFF && jpeg_bytes[1] == 0xD8);
    }

    #[test]
    fn test_nodata_produces_transparent_pixel() {
        let tile = RasterTile {
            width: 1,
            height: 1,
            values: vec![None].into(),
        };
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Grayscale, 0.0, 1.0);
        let rgba = colorize(&tile, &cmap);
        assert_eq!(rgba, vec![0, 0, 0, 0]); // fully transparent
    }

    #[test]
    fn test_empty_tile_skips_colorize() {
        let tile = RasterTile {
            width: 4,
            height: 4,
            values: vec![None; 16].into(),
        };
        assert!(tile.is_empty());
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Grayscale, 0.0, 1.0);
        let png_bytes = render_tile(&tile, &cmap, ImageFormat::Png).unwrap();
        // Should produce a valid PNG (the short-circuit path still encodes)
        assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn test_non_empty_tile_is_not_empty() {
        let tile = RasterTile {
            width: 2,
            height: 2,
            values: vec![None, Some(1.0), None, None].into(),
        };
        assert!(!tile.is_empty());
    }

    #[test]
    fn test_render_legend_png() {
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Viridis, 0.0, 1.0);
        let legend = render_legend(&cmap, 0.0, 1.0, 40, 200, ImageFormat::Png, None).unwrap();
        assert!(legend.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn legend_ticks_land_on_round_values_within_range() {
        // Intent-level checks (robust to retuning the tick-density heuristic):
        // a 0..70 range yields ≥4 evenly-spaced ascending ticks that include
        // both extremes. Including the extremes is the property this PR fixed —
        // taking the step from the raw range, not a nice-rounded range, keeps
        // step 10 (0,10,…,70) instead of step 20 (0,20,40,60, dropping 70).
        let ticks = legend_ticks(0.0, 70.0);
        assert!(
            ticks.len() >= 4,
            "want a usable number of ticks, got {ticks:?}"
        );
        assert!(
            (ticks[0] - 0.0).abs() < 1e-9,
            "first tick should be the min"
        );
        assert!(
            (ticks[ticks.len() - 1] - 70.0).abs() < 1e-9,
            "last tick should be the max (extreme must not be dropped)"
        );
        let step = ticks[1] - ticks[0];
        assert!(step > 0.0);
        assert!(
            ticks.windows(2).all(|w| (w[1] - w[0] - step).abs() < 1e-9),
            "ticks should be uniformly spaced, got {ticks:?}"
        );

        // Every tick stays inside the gradient's value range (the legend clips
        // the chart axis generator, which may overshoot the extent).
        let ticks = legend_ticks(-32.0, 95.0);
        assert!(!ticks.is_empty());
        for t in &ticks {
            assert!((-32.0..=95.0).contains(t), "tick {t} escaped the range");
        }
        // A sub-unit range still produces sane ascending round ticks.
        let small = legend_ticks(0.0, 1.0);
        assert!(small.contains(&0.0) && small.contains(&1.0));
        assert!(small.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn legend_ticks_handle_degenerate_ranges() {
        // Zero-width / inverted / non-finite ranges yield no ticks (the legend
        // then draws a bare gradient) rather than panicking.
        assert!(legend_ticks(5.0, 5.0).is_empty());
        assert!(legend_ticks(70.0, 0.0).is_empty());
        assert!(legend_ticks(f64::NAN, 1.0).is_empty());
    }

    #[test]
    fn format_tick_strips_trailing_zeros() {
        assert_eq!(format_tick(10.0), "10");
        assert_eq!(format_tick(0.0), "0");
        assert_eq!(format_tick(-0.0), "0");
        assert_eq!(format_tick(-32.0), "-32");
        assert_eq!(format_tick(0.2), "0.2");
        assert_eq!(format_tick(0.25), "0.25");
        assert_eq!(format_tick(1.5), "1.5");
        // Float noise from `(t/step).round()*step` snaps to the clean value.
        assert_eq!(format_tick(0.1 + 0.2), "0.3");
    }

    #[test]
    fn format_tick_keeps_small_magnitude_digits() {
        // A `[0, 0.001]`-style range: ticks must not all collapse to "0" (the
        // bug a fixed `.3` format had).
        assert_eq!(format_tick(0.0002), "0.0002");
        assert_eq!(format_tick(0.0005), "0.0005");
        assert_eq!(format_tick(-0.0008), "-0.0008");
        // Distinct small ticks stay distinct.
        assert_ne!(format_tick(0.0002), format_tick(0.0004));
    }

    #[test]
    fn format_tick_uses_scientific_for_sub_micro() {
        // Below 6 dp, fixed notation would print "0" for every tick; scientific
        // notation keeps a sub-µ range's labels distinct. Exact zero is still "0".
        assert_eq!(format_tick(0.0), "0");
        assert_eq!(format_tick(2e-8), "2e-8");
        assert_ne!(format_tick(2e-8), format_tick(4e-8));
        // A tiny negative is rendered, not flattened to "0".
        assert_eq!(format_tick(-1e-10), "-1e-10");
    }

    #[test]
    fn render_legend_tiny_sizes_do_not_panic() {
        // The swatch starts at PAD, so a too-small width must not let the
        // gradient loop write past a row (corruption / OOB panic). Sweep the
        // pathological small sizes the API clamp permits (min 1×1).
        let cmap = LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 95.0);
        for w in [1u32, 2, 4, 5, 8, 10, 13, 38, 40] {
            for h in [1u32, 2, 8, 200] {
                let png = render_legend(
                    &cmap,
                    -32.0,
                    95.0,
                    w,
                    h,
                    ImageFormat::Png,
                    Some("DBZH (dBZ)"),
                )
                .expect("tiny legend must still encode");
                assert!(png.starts_with(&[0x89, b'P', b'N', b'G']), "w={w} h={h}");
            }
        }
    }

    #[test]
    fn render_legend_with_title_is_larger_and_deterministic() {
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Viridis, 0.0, 1.0);
        // A labelled legend at the WMS default size encodes to a valid PNG…
        let a = render_legend(
            &cmap,
            0.0,
            70.0,
            180,
            300,
            ImageFormat::Png,
            Some("reflectivity (dBZ)"),
        )
        .unwrap();
        assert!(a.starts_with(&[0x89, b'P', b'N', b'G']));
        // …and is byte-for-byte deterministic across calls.
        let b = render_legend(
            &cmap,
            0.0,
            70.0,
            180,
            300,
            ImageFormat::Png,
            Some("reflectivity (dBZ)"),
        )
        .unwrap();
        assert_eq!(a, b, "legend rendering must be deterministic");
        // Different title → different bytes (the title is actually drawn).
        let c = render_legend(&cmap, 0.0, 70.0, 180, 300, ImageFormat::Png, Some("other")).unwrap();
        assert_ne!(a, c, "the title must affect the rendered output");
        // Tick labels are drawn: a titled legend differs from one rendered into
        // a swatch-only size where labels don't fit.
        let bare = render_legend(&cmap, 0.0, 70.0, 16, 200, ImageFormat::Png, None).unwrap();
        assert_ne!(a, bare);
    }

    #[test]
    fn render_legend_draws_multi_line_title() {
        // A second title line (the selected WMS style's name) is drawn and shifts
        // the gradient down, so the output differs from the single-line legend.
        let cmap = LutColorMap::from_builtin(BuiltinColormap::RadarDbz, -32.0, 95.0);
        let one = render_legend(
            &cmap,
            -32.0,
            95.0,
            180,
            300,
            ImageFormat::Png,
            Some("DBZH (dBZ)"),
        )
        .unwrap();
        let two = render_legend(
            &cmap,
            -32.0,
            95.0,
            180,
            300,
            ImageFormat::Png,
            Some("DBZH (dBZ)\nFMI Radar"),
        )
        .unwrap();
        assert!(two.starts_with(&[0x89, b'P', b'N', b'G']));
        assert_ne!(one, two, "the style-name line must affect the output");
        // Deterministic across calls.
        let two_again = render_legend(
            &cmap,
            -32.0,
            95.0,
            180,
            300,
            ImageFormat::Png,
            Some("DBZH (dBZ)\nFMI Radar"),
        )
        .unwrap();
        assert_eq!(two, two_again);
    }

    #[test]
    fn cache_key_etag_changes_when_time_bumps() {
        let base = CacheKey {
            layer: "radar".into(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: Some(
                chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
            parameter: None,
            z: None,
            reference_time: None,
            content_version: 0,
            background: Background::default(),
        };
        let mut later = base.clone();
        later.time = Some(
            chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:01Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        );
        assert_ne!(base.etag(), later.etag());
    }

    #[test]
    fn cache_key_etag_changes_when_parameter_changes() {
        let base = CacheKey {
            layer: "ecmwf-fc".into(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: None,
            parameter: Some("2t".into()),
            z: None,
            reference_time: None,
            content_version: 0,
            background: Background::default(),
        };
        let mut other = base.clone();
        other.parameter = Some("10u".into());
        assert_ne!(base.etag(), other.etag());

        let mut absent = base.clone();
        absent.parameter = None;
        assert_ne!(base.etag(), absent.etag());
    }

    #[test]
    fn cache_key_etag_changes_when_reference_time_changes() {
        // Two requests identical except for the forecast run (WMS
        // `reference_time` dimension) must not collide in the rendered cache —
        // different runs produce different pixels under the same valid TIME.
        let base = CacheKey {
            layer: "ecmwf-fc".into(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: None,
            parameter: None,
            z: None,
            reference_time: Some(
                chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
            content_version: 0,
            background: Background::default(),
        };
        let mut other = base.clone();
        other.reference_time = Some(
            chrono::DateTime::parse_from_rfc3339("2026-01-01T12:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        );
        assert_ne!(base.etag(), other.etag());

        let mut absent = base.clone();
        absent.reference_time = None;
        assert_ne!(base.etag(), absent.etag());
    }

    #[test]
    fn cache_key_distinguishes_content_versions() {
        // A push-fed alert set revises the pixels under the same TIME; the
        // engine's content_version is what keeps a revised render from
        // hitting the stale entry.
        let base = CacheKey {
            layer: "cap".into(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: Some(
                chrono::DateTime::parse_from_rfc3339("2026-09-13T07:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            ),
            parameter: None,
            z: None,
            reference_time: None,
            content_version: 1,
            background: Background::default(),
        };
        let mut revised = base.clone();
        revised.content_version = 2;
        assert_ne!(base, revised);
        assert_ne!(
            base.etag(),
            revised.etag(),
            "the key ETag must follow the version"
        );
        let mut immutable = base.clone();
        immutable.content_version = 0;
        assert_ne!(base.etag(), immutable.etag());
        let cache = RenderedCache::new(1);
        cache.insert(
            base.clone(),
            CachedRendered::new(Bytes::from_static(b"stale")),
        );
        assert!(cache.get(&base).is_some());
        assert!(cache.get(&revised).is_none());
    }

    #[test]
    fn cache_key_distinguishes_background() {
        // WMS TRANSPARENT=FALSE / BGCOLOR change the encoded bytes, so an
        // opaque view must never be served a cached transparent one (or a
        // different background's).
        let base = CacheKey {
            layer: "radar".into(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: None,
            parameter: None,
            z: None,
            reference_time: None,
            content_version: 0,
            background: Background::default(),
        };
        let mut opaque = base.clone();
        opaque.background = Some([0x33, 0x66, 0x99]).into();
        let mut white = base.clone();
        white.background = Some([255, 255, 255]).into();
        // The OGC API - Maps fills (#894): a transparent map with a
        // `bgcolor`, and void fills apart from the rest.
        let with = |background| CacheKey {
            background,
            ..base.clone()
        };
        let red = [255, 0, 0];
        let clear = with(Background::uniform(Fill::Clear(red)));
        let void_clear = with(Background {
            fill: Fill::Opaque(red),
            void: Fill::Clear(red),
        });
        let void_opaque = with(Background {
            fill: Fill::Keep,
            void: Fill::Opaque(red),
        });
        let keys = [&base, &opaque, &white, &clear, &void_clear, &void_opaque];
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
                assert_ne!(a.etag(), b.etag(), "{a:?} {b:?}");
            }
        }
        // WMS's `Some(rgb)` is the uniform opaque fill: one key for both.
        assert_eq!(
            white,
            with(Background::uniform(Fill::Opaque(red.map(|_| 255))))
        );
        let cache = RenderedCache::new(1);
        cache.insert(
            base.clone(),
            CachedRendered::new(Bytes::from_static(b"transparent")),
        );
        assert!(cache.get(&base).is_some());
        assert!(cache.get(&opaque).is_none());
    }

    #[test]
    fn cache_key_etag_uses_stable_fnv1a_not_default_hasher() {
        // Pinned golden value — see the matching `VectorTileKey` test for
        // the rationale. If this changes you've either intentionally rotated
        // the ETag algorithm (cache-bust event) or accidentally regressed to
        // `DefaultHasher`, which mutates across rustc versions.
        let key = CacheKey {
            layer: "radar".into(),
            style: "default".into(),
            format: ImageFormat::Png,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 0, 0],
            width: 256,
            height: 256,
            time: None,
            parameter: None,
            z: None,
            reference_time: None,
            content_version: 0,
            background: Background::default(),
        };
        // Pinned after introducing the `reference_time` field (cache-bust event).
        assert_eq!(key.etag(), "\"92a1d2349689898e\"");
        // JPEG and WebP at their default quality keep the ETags they had
        // when `format` was a bare 1 / 2 code; only another quality mixes in.
        let jpeg = CacheKey {
            format: ImageFormat::JPEG,
            ..key.clone()
        };
        assert_eq!(jpeg.etag(), "\"fed5ae3148cdd289\"");
        let webp = CacheKey {
            format: ImageFormat::WEBP,
            ..key.clone()
        };
        assert_eq!(webp.etag(), "\"4d28f2fa26aa942c\"");
        let lossy = CacheKey {
            format: ImageFormat::Webp { quality: 80 },
            ..key
        };
        assert_eq!(lossy.etag(), "\"b05b73b226084439\"");
    }

    #[test]
    fn cache_key_distinguishes_encoder_quality() {
        // A lossy and a lossless WebP of one view differ in bytes; neither
        // may be served for the other, nor one lossy quality for another.
        let lossless = CacheKey {
            layer: "sat/c13".into(),
            style: "default".into(),
            format: ImageFormat::WEBP,
            crs: "EPSG:3857".into(),
            bbox: [0, 0, 1, 1],
            width: 256,
            height: 256,
            time: None,
            parameter: None,
            z: None,
            reference_time: None,
            content_version: 0,
            background: Background::default(),
        };
        let q80 = CacheKey {
            format: ImageFormat::Webp { quality: 80 },
            ..lossless.clone()
        };
        let q75 = CacheKey {
            format: ImageFormat::Webp { quality: 75 },
            ..lossless.clone()
        };
        let jpeg75 = CacheKey {
            format: ImageFormat::Jpeg { quality: 75 },
            ..lossless.clone()
        };
        for (a, b) in [(&lossless, &q80), (&q80, &q75), (&q75, &jpeg75)] {
            assert_ne!(a, b);
            assert_ne!(a.etag(), b.etag());
        }
        let cache = RenderedCache::new(1);
        cache.insert(
            lossless.clone(),
            CachedRendered::new(Bytes::from_static(b"lossless")),
        );
        assert!(cache.get(&lossless).is_some());
        assert!(cache.get(&q80).is_none());
        cache.insert(q80.clone(), CachedRendered::new(Bytes::from_static(b"q80")));
        assert_eq!(cache.get(&q80).unwrap().bytes().as_ref(), b"q80");
        assert_eq!(cache.get(&lossless).unwrap().bytes().as_ref(), b"lossless");
    }

    #[test]
    fn parse_quality_accepts_1_to_100_for_jpeg_and_webp() {
        for format in [ImageFormat::JPEG, ImageFormat::WEBP] {
            assert_eq!(parse_quality("quality", Some("1"), format), Ok(Some(1)));
            assert_eq!(parse_quality("quality", Some(" 80 "), format), Ok(Some(80)));
            assert_eq!(parse_quality("quality", Some("100"), format), Ok(Some(100)));
            // Omitted or blank: no explicit quality.
            assert_eq!(parse_quality("quality", None, format), Ok(None));
            assert_eq!(parse_quality("quality", Some(""), format), Ok(None));
        }
        // PNG without a quality is fine.
        assert_eq!(parse_quality("QUALITY", None, ImageFormat::Png), Ok(None));
    }

    #[test]
    fn parse_quality_rejects_out_of_range_and_non_integers() {
        for bogus in ["0", "101", "255", "256", "-1", "80.5", "1e2", "abc", "0x50"] {
            let err = parse_quality("QUALITY", Some(bogus), ImageFormat::WEBP).expect_err(bogus);
            assert_eq!(
                err,
                format!("QUALITY '{bogus}' must be an integer from 1 to 100"),
                "{bogus}"
            );
        }
    }

    #[test]
    fn parse_quality_rejects_a_value_for_png() {
        let err = parse_quality("quality", Some("80"), ImageFormat::Png).unwrap_err();
        assert_eq!(
            err,
            "quality applies only to image/jpeg and image/webp, not image/png"
        );
    }

    #[test]
    fn with_quality_resolves_request_then_collection_then_format_default() {
        let webp = ImageFormat::WEBP;
        // Neither: lossless, as before the parameter existed.
        assert_eq!(webp.with_quality(None, None), ImageFormat::WEBP);
        // The collection default applies when the request names none.
        assert_eq!(
            webp.with_quality(None, Some(70)),
            ImageFormat::Webp { quality: 70 }
        );
        // An explicit quality wins, including 100 = lossless over a lossy
        // collection default.
        assert_eq!(
            webp.with_quality(Some(90), Some(70)),
            ImageFormat::Webp { quality: 90 }
        );
        assert_eq!(webp.with_quality(Some(100), Some(70)), ImageFormat::WEBP);
        // The WebP default is not a JPEG default: JPEG keeps 85.
        let jpeg = ImageFormat::JPEG;
        assert_eq!(jpeg.with_quality(None, Some(70)), ImageFormat::JPEG);
        assert_eq!(
            jpeg.with_quality(Some(60), Some(70)),
            ImageFormat::Jpeg { quality: 60 }
        );
        assert_eq!(
            ImageFormat::Png.with_quality(None, Some(70)),
            ImageFormat::Png
        );
        assert_eq!(ImageFormat::JPEG.quality(), Some(DEFAULT_JPEG_QUALITY));
        assert_eq!(ImageFormat::WEBP.quality(), Some(MAX_QUALITY));
        assert_eq!(ImageFormat::Png.quality(), None);
        assert_eq!(
            ImageFormat::Webp { quality: 40 }.with_default_quality(),
            ImageFormat::WEBP
        );
    }

    #[test]
    fn render_tile_encodes_at_the_format_quality() {
        // The quality carried by the format reaches the encoder: lossy WebP
        // for 1–99, the lossless bitstream for 100.
        let tile = RasterTile {
            width: 64,
            height: 64,
            values: (0..64 * 64)
                .map(|i| Some((i % 64) as f64 / 64.0 + (i / 64) as f64 / 128.0))
                .collect::<Vec<_>>()
                .into(),
        };
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Viridis, 0.0, 1.5);
        let lossless = render_tile(&tile, &cmap, ImageFormat::WEBP).unwrap();
        let lossy = render_tile(&tile, &cmap, ImageFormat::Webp { quality: 60 }).unwrap();
        assert_eq!(&lossless[12..16], b"VP8L");
        assert_ne!(&lossy[12..16], b"VP8L");
        assert_ne!(lossless, lossy);
    }

    #[test]
    fn rendered_cache_weight_covers_the_encoded_allocation() {
        // #1052: the handlers cache `Bytes::from(render_tile(..))`, which keeps
        // the whole Vec allocation, and `weigh_cached` counts the length. A
        // sparse tile encodes to a small fraction of the encoders' worst-case
        // reservations, so only an exact-length buffer keeps the weight honest.
        let tile = RasterTile {
            width: 256,
            height: 256,
            values: (0..256 * 256)
                .map(|i| (i % 256 < 16 && i / 256 < 16).then_some(0.5))
                .collect::<Vec<_>>()
                .into(),
        };
        let cmap = LutColorMap::from_builtin(BuiltinColormap::Viridis, 0.0, 1.0);
        for format in [ImageFormat::Png, ImageFormat::JPEG, ImageFormat::WEBP] {
            let encoded = render_tile(&tile, &cmap, format).unwrap();
            let allocation = encoded.capacity() as u64;
            let key = CacheKey {
                layer: "radar".into(),
                style: "default".into(),
                format,
                crs: "EPSG:3857".into(),
                bbox: [0, 0, 1, 1],
                width: 256,
                height: 256,
                time: None,
                parameter: None,
                z: None,
                reference_time: None,
                content_version: 0,
                background: Background::default(),
            };
            let cached = CachedRendered::new(Bytes::from(encoded));
            let weight = weigh_cached(&key, &cached);
            assert!(
                weight >= allocation,
                "{format:?}: weight {weight} B under-counts a {allocation} B allocation"
            );
        }
    }

    #[test]
    fn cached_rendered_etag_is_stable_for_same_bytes() {
        // Same bytes -> same ETag. The ETag is content-derived so a binary
        // rebuild against unchanged content keeps the same ETag and browser
        // caches survive the redeploy.
        let a = CachedRendered::new(Bytes::from_static(b"\x89PNG\r\n\x1a\n... pixels ..."));
        let b = CachedRendered::new(Bytes::from_static(b"\x89PNG\r\n\x1a\n... pixels ..."));
        assert_eq!(a.etag(), b.etag());
    }

    #[test]
    fn cached_rendered_etag_differs_for_distinct_bytes() {
        // This is the #145 regression check: two encodings under the same
        // CacheKey (e.g. a server-side colormap fix that produces different
        // PNG pixels) must produce different ETags so a browser holding the
        // pre-fix entry refetches instead of getting an infinite 304.
        let pre_fix = CachedRendered::new(Bytes::from_static(b"old-broken-png-bytes"));
        let post_fix = CachedRendered::new(Bytes::from_static(b"new-correct-png-bytes"));
        assert_ne!(pre_fix.etag(), post_fix.etag());
    }

    #[test]
    fn cached_rendered_etag_uses_stable_fnv1a_not_default_hasher() {
        // Pinned golden value — mirrors `cache_key_etag_uses_stable_fnv1a_not_default_hasher`
        // and `ds_mvt::CachedTile`'s analogue. If this changes you've either
        // intentionally rotated the algorithm (cache-bust event for browser
        // ETag caches) or accidentally regressed to a non-stable hasher.
        let cached = CachedRendered::new(Bytes::from_static(b"hello"));
        assert_eq!(cached.etag(), "\"a430d84680aabd0b\"");
    }
}
