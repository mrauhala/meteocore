//! Internal meta-tiling for arbitrary-bbox projected WMS GetMap renders (#202).
//!
//! A fullscreen WMS client (e.g. OpenLayers `ImageWMS`) requests an arbitrary
//! bbox + width + height per pan/zoom event, so the rendered-image cache — keyed
//! on the exact bbox — almost never hits (≈3% in production). Meta-tiling fixes
//! the *strategy*: decompose each supported GetMap into a grid of fixed
//! 256×256 tiles aligned to a fixed CRS-specific grid, render and cache *those*
//! (fixed bbox + fixed size → repeating key → high hit rate), then resample the
//! covered tiles into the client's exact viewport. The expensive per-source work
//! (TIFF decode, reprojection, colorize) is cached at tile granularity
//! and reused across overlapping viewports; the final crop/resample is cheap.
//! An RGB composite layer ([`render_metatiled_composite`]) caches its
//! composed RGBA tiles the same way, keyed on the composite's name.
//!
//! ## Resolution ladder
//!
//! Tiles use a **half-octave** resolution ladder. For EPSG:3857 its
//! even steps coincide with the standard integer WebMercator zoom levels
//! (`Z0_RES / 2^(level/2)`). For each request we snap to the *coarsest* ladder
//! step whose resolution is still ≤ the request's ground resolution, so the
//! mosaic is always **downsampled** to the viewport (crisp, never upscaled).
//! A discrete-zoom OpenLayers view lands exactly on an even step → pure crop, no
//! resample. A smooth-zoom view snaps at most one half-octave finer (≤ 1.41×
//! linear over-render, paid only on a tile cache miss; ≤ 1.19× perceived
//! softening relative to a nearest-neighbour snap).
//!
//! ## World copies
//!
//! A turn of longitude is `2^(level/2)` EPSG:3857 tiles: a whole number on
//! an even step, not on an odd one. An odd step's grid is anchored to the
//! world copy holding the view's centre and continues across ±180° within
//! the view, so a view a whole turn away is cut from the same grid a turn
//! away: the same texels, the same pixels wherever the engine draws the
//! same data there (#1189). Its tiles are its own cache entries, since an
//! engine may draw a copy otherwise. Views centred in the world in place,
//! and every view on an even step, use the grid of the world in place.
//!
//! ## Scope
//!
//! EPSG:3857 retains its WebMercatorQuad-aligned ladder. EPSG:3067 and
//! EPSG:3035 use separate internal metre grids, origin (0,0), half-octaves
//! from 128000 m/px (including 1000/500/250 m/px). They are not advertised
//! OGC tile matrix sets. Assembly is affine in the output CRS; geographic,
//! unknown, degenerate, over-zoomed or over-budget requests render directly.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ds_cache::CacheEntry;

use ds_core::error::DataServerError;
use ds_core::geo::{outside_projection_domain, projected_output_crs, wgs84_envelope};
use ds_core::map_engine::{OutputCrs, RasterTile};

use crate::background::Background;
use crate::colorize;
use crate::encode::{encode_png_rgba, EncodedFormat, EncodedImage, IndexedImage};
use crate::{ColorMap, CompositeSpec, ContourPlan, ContourStyle, ImageFormat};

/// Tile edge length in pixels (WebMercatorQuad standard).
const TILE_PX: u32 = 256;
/// EPSG:3857 sphere radius (metres) — from the shared source of truth.
const R: f64 = ds_core::web_mercator::EARTH_RADIUS;
/// Half the Web Mercator world span in metres (`π·R`). The grid origin is the
/// top-left corner `(-ORIGIN, +ORIGIN)`.
const ORIGIN: f64 = std::f64::consts::PI * R;
/// One turn of longitude in Web Mercator metres (`2π·R`): the distance
/// between world copies.
const TURN: f64 = 2.0 * ORIGIN;
/// Ground resolution at zoom 0 (metres/pixel): `2·ORIGIN / 256 ≈ 156543.034`.
const Z0_RES: f64 = TURN / TILE_PX as f64;
/// Farthest world copy a view's grid is anchored to (#1189); a view
/// centred farther out keeps the grid of the world in place.
const MAX_WORLD_COPY: f64 = 1e6;
/// Maximum half-octave ladder level (`level/2 ≈ zoom`, so ~zoom 24).
const MAX_LEVEL: i32 = 48;
/// Tile-budget floor so small requests always qualify regardless of rounding.
const MIN_TILE_BUDGET: usize = 64;
/// Tile-budget multiplier over the request's own pixel-implied tile count
/// (`width·height / 256²`). Half-octave snapping inflates each axis by at most
/// √2 (≈2× tiles) and grid straddle adds one row and column, so a square-pixel
/// request never needs more than ~3× its pixel-implied count; 4× leaves margin.
const TILE_BUDGET_FACTOR: usize = 4;

/// Maximum covering tiles allowed for a `width × height` request before
/// meta-tiling declines to a direct render (#491). Pixel-proportional: a fixed
/// 256-tile cap put retina-class viewports (≥4K) right on the cliff, randomly
/// flipping the same window between cached meta-tiling and uncached direct
/// rendering depending on how the bbox landed on the ladder. Scaling with the
/// request keeps every square-pixel viewport cacheable (WMS bounds requests at
/// 8000 px/dim, 64 Mpx) while still declining the pathology the guard exists
/// for: a bbox whose aspect wildly mismatches the pixel aspect snaps to a fine
/// level along one axis and demands orders of magnitude more tiles than the
/// pixels justify.
fn tile_budget(width: u32, height: u32) -> usize {
    let px_tiles =
        (width as usize).saturating_mul(height as usize) / (TILE_PX as usize * TILE_PX as usize);
    TILE_BUDGET_FACTOR.saturating_mul(px_tiles) + MIN_TILE_BUDGET
}

/// Requests declined because their covering tile count exceeded
/// [`tile_budget`] (cumulative since process start). Surfaced on `/metrics` as
/// `metatile_declines_total`; a sustained rate means clients are sending
/// viewports outside the cacheable envelope (extreme bbox/pixel aspect
/// mismatch) and paying an uncached direct render every frame.
static BUDGET_DECLINES: AtomicU64 = AtomicU64::new(0);

/// Cumulative count of tile-budget declines, for the `/metrics` scrape.
pub fn budget_declines_total() -> u64 {
    BUDGET_DECLINES.load(Ordering::Relaxed)
}

// Web Mercator metre <-> WGS84 degree conversions come from the shared
// `ds_core::web_mercator` module (the single source of truth, #452): `lat_to_y`
// is UNCLAMPED — correct for the viewport bounds, which must match the client's
// request bbox even past ±85°. The ±85° tile-grid clamp ([`LAT_LIMIT_DEG`]) is
// applied explicitly, only where tile *indices* are selected (`row0`/`row1`).
use ds_core::web_mercator::{lat_to_y, lon_to_x, x_to_lon, y_to_lat, LAT_LIMIT_DEG};

/// Fixed internal grids. Projected grids deliberately use an unbounded signed
/// index space (origin 0,0); these are not advertised OGC tile matrix sets.
/// The CRS identity is part of every cache key, even when indices coincide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Grid {
    WebMercator,
    Epsg3067,
    Epsg3035,
}

impl Grid {
    fn for_output(output: &OutputCrs) -> Option<Self> {
        match output {
            OutputCrs::WebMercator => Some(Self::WebMercator),
            OutputCrs::Projected { crs, .. }
                if Some(crs) == projected_output_crs("EPSG:3067").as_ref() =>
            {
                Some(Self::Epsg3067)
            }
            OutputCrs::Projected { crs, .. }
                if Some(crs) == projected_output_crs("EPSG:3035").as_ref() =>
            {
                Some(Self::Epsg3035)
            }
            _ => None,
        }
    }

    fn origin(self) -> (f64, f64) {
        match self {
            Self::WebMercator => (-ORIGIN, ORIGIN),
            Self::Epsg3067 | Self::Epsg3035 => (0.0, 0.0),
        }
    }

    fn base_resolution(self) -> f64 {
        match self {
            Self::WebMercator => Z0_RES,
            // Half-octaves include common 1000/500/250 metre radar pixels
            // exactly, avoiding unnecessary resampling at those resolutions.
            Self::Epsg3067 | Self::Epsg3035 => 128_000.0,
        }
    }

    fn level_res(self, level: i32) -> f64 {
        self.base_resolution() / 2f64.powf(level as f64 / 2.0)
    }

    /// The world copy whose grid a view from `west_m` to `east_m` is cut
    /// from at `level` (#1189). A turn of the Web Mercator world is
    /// `2^(level/2)` tiles: a whole number on an even level, where every
    /// copy shares the grid of the world in place (copy 0), and not on an
    /// odd one, where a grid continued past ±180° is offset from itself a
    /// turn away by a fraction of a texel (0.619 of one at level 9), so a
    /// view and its copy would sample texels at different places. There
    /// the grid is anchored at the west edge of the copy holding the
    /// view's centre, and continues across ±180° within the view: a view
    /// a turn away is cut from the same grid a turn away and draws the
    /// same texels. Views centred in the world in place keep its grid.
    /// The seam this needs lies at ±180° + k·360°: on an odd level a view
    /// whose centre crosses it moves to the next copy's grid and shifts by
    /// up to a texel. Projected grids have no copies.
    fn world_copy(self, level: i32, west_m: f64, east_m: f64) -> i64 {
        if self != Self::WebMercator || level % 2 == 0 {
            return 0;
        }
        let copy = ((0.5 * (west_m + east_m) + ORIGIN) / TURN).floor();
        if copy.abs() <= MAX_WORLD_COPY {
            copy as i64
        } else {
            0
        }
    }

    /// Choose the coarsest step no coarser than the requested resolution.
    /// The epsilon keeps exact ladder resolutions on their own level despite
    /// roundoff. Over-zoom is declined, never clamped to a coarser tile.
    fn snap_level(self, res: f64) -> i32 {
        if !res.is_finite() || res <= 0.0 {
            return MAX_LEVEL + 1;
        }
        (2.0 * (self.base_resolution() / res).log2() - 1e-6)
            .ceil()
            .max(0.0) as i32
    }
}

/// The fixed part of a tile's cache key (everything but the tile's grid
/// position). Built once per request and cloned into each tile's [`TileKey`].
#[derive(Clone, Debug)]
pub struct TileKeyPrefix {
    pub layer: String,
    pub parameter: Option<String>,
    pub style: String,
    pub time: Option<DateTime<Utc>>,
    /// Vertical level, pre-quantized via [`crate::quantize_z`].
    pub z: Option<i64>,
    /// Forecast model run (reference time); `None` = the engine's latest run.
    /// Keeps tiles for distinct runs from colliding in the meta-tile cache.
    pub reference_time: Option<DateTime<Utc>>,
    /// `MapEngine::content_version()` at request time — see
    /// [`crate::CacheKey::content_version`].
    pub content_version: u64,
}

/// Cache key for one rendered+colorized meta-tile.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    layer: String,
    parameter: Option<String>,
    style: String,
    time: Option<DateTime<Utc>>,
    z: Option<i64>,
    reference_time: Option<DateTime<Utc>>,
    content_version: u64,
    grid: Grid,
    level: i32,
    /// The world copy the tile's grid is anchored to (`Grid::world_copy`):
    /// 0 except on an odd Web Mercator level, whose copies' grids differ.
    copy: i64,
    /// Column from the west edge of `copy`.
    col: i64,
    row: i64,
}

/// A cached tile's decoded, colorized pixels. `Some` holds the
/// `TILE_PX × TILE_PX × 4` RGBA buffer; `None` marks an all-nodata tile, cached
/// as a lightweight marker so a sparse extent (e.g. radar outside coverage) is
/// neither re-decoded on every request nor allowed to crowd the cache with
/// 256 KB zero buffers. A `None` marker is still a cache *hit*.
#[derive(Clone)]
pub struct CachedTilePixels {
    rgba: Option<Arc<[u8]>>,
}

/// Weight function: pixel bytes (zero for a nodata marker) + a flat
/// allowance for the owned key strings + node overhead.
fn weigh_tile_pixels(key: &TileKey, val: &CachedTilePixels) -> u64 {
    val.rgba.as_ref().map_or(0, |r| r.len()) as u64
        + key.layer.len() as u64
        + key.parameter.as_ref().map_or(0, String::len) as u64
        + key.style.len() as u64
        + 96
}

/// LRU cache of decoded, colorized meta-tiles (RGBA), weighted by byte size.
///
/// Distinct from the per-collection GeoTIFF *compressed-byte* tile cache and
/// from the request-keyed [`crate::RenderedCache`]. This one is keyed on the
/// fixed tile grid so overlapping fullscreen viewports reuse the same entries.
pub struct TilePixelCache {
    cache: ds_cache::ByteBoundedCache<TileKey, CachedTilePixels>,
}

impl TilePixelCache {
    pub fn new(capacity_mb: u64) -> Self {
        // ~256 KB per RGBA tile for initial map sizing. A ghost ring tells
        // whether a larger cache would hit more (#1308).
        Self {
            cache: ds_cache::ByteBoundedCache::new(
                capacity_mb.saturating_mul(ds_cache::MIB),
                256 * 1024,
                weigh_tile_pixels,
            )
            .with_ghosts(),
        }
    }

    /// Resize to `capacity_mb` in place, keeping the tiles that fit
    /// ([`ds_cache::ByteBoundedCache::set_capacity`]); `0` disables
    /// meta-tiling, as at construction. A shrink stops where its shards'
    /// slices still hold 32 tiles each: check [`Self::resizes_in_place_to`]
    /// first.
    pub fn resize(&self, capacity_mb: u64) {
        self.cache
            .set_capacity(capacity_mb.saturating_mul(ds_cache::MIB));
    }

    /// Insert `tiles` full tiles of `layer` that share one pixel buffer, so
    /// a test can fill gigabytes of budget with a few megabytes (#1311).
    /// Only in tests and with the `test-util` feature.
    #[cfg(any(test, feature = "test-util"))]
    pub fn fill_for_test(&self, layer: &str, tiles: i64) {
        let rgba: Arc<[u8]> = vec![0u8; TILE_PX as usize * TILE_PX as usize * 4].into();
        for col in 0..tiles {
            let key = TileKey {
                layer: layer.to_string(),
                parameter: None,
                style: "default".into(),
                time: None,
                z: None,
                reference_time: None,
                content_version: 0,
                grid: Grid::WebMercator,
                level: 20,
                copy: 0,
                col,
                row: 0,
            };
            let pixels = CachedTilePixels {
                rgba: Some(rgba.clone()),
            };
            self.cache.insert(key, pixels);
        }
    }

    /// Whether to keep this cache and [`Self::resize`] it to `capacity_mb`
    /// rather than build one at that size
    /// ([`ds_cache::ByteBoundedCache::resizes_in_place_to`]).
    pub fn resizes_in_place_to(&self, capacity_mb: u64) -> bool {
        self.cache
            .resizes_in_place_to(capacity_mb.saturating_mul(ds_cache::MIB))
    }

    /// (hits, misses) counters.
    pub fn stats(&self) -> (u64, u64) {
        self.cache.stats()
    }
    pub fn weight(&self) -> u64 {
        self.cache.weight()
    }
    pub fn capacity(&self) -> u64 {
        self.cache.capacity_bytes()
    }
    pub fn len(&self) -> usize {
        self.cache.len()
    }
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
            "metatile_cache",
            ds_cache::plan::Scope::Process,
            source,
            configured_mb.saturating_mul(ds_cache::MIB),
        );
    }

    /// Drop every cached tile belonging to `collection` — same match rule as
    /// [`crate::RenderedCache::evict_collection`].
    pub fn evict_collection(&self, collection: &str) {
        self.evict_collections(std::slice::from_ref(&collection));
    }

    /// Batch form: one `retain` pass over the cache for N collections.
    pub fn evict_collections(&self, collections: &[&str]) {
        if collections.is_empty() {
            return;
        }
        self.cache.retain(|k, _| {
            !collections
                .iter()
                .any(|c| crate::layer_belongs_to_collection(&k.layer, c))
        });
    }
}

/// Per-render phase timing, returned with [`MetaTile::Image`] so the caller can
/// log where a slow render spent its time and report its render phases (the
/// framework-free render layer can't log or export metrics itself). Times are
/// wall-clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetaTileStats {
    /// Covering tiles for this request.
    pub tiles: u32,
    /// Of those, how many were cache misses (rendered via the engine closure).
    pub misses: u32,
    /// Of those, how many another request was rendering when this one came
    /// to them, and which it waited for rather than render again (#512). In
    /// `misses` instead if that render failed and this one took it over.
    pub shared: u32,
    /// Of the misses, how many had pixels to draw; the others are all nodata.
    pub colorized: u32,
    /// Wall time of the whole tile loop: engine `get_raster_tile` (file read +
    /// decode + reproject) plus colorize for the `misses`, plus cache lookups
    /// for hits (normally negligible) and the wait for the `shared` tiles. For
    /// a cold render (all misses) this is the miss-render time — the metric
    /// the cold-tail diagnosis cares about.
    pub tile_loop: Duration,
    /// Of `tile_loop`, the time inside the engine closure for the `misses`.
    pub engine: Duration,
    /// Of `tile_loop`, the time colorizing the misses that had data:
    /// through the colormap, composing bands, or tracing contour lines.
    pub colorize: Duration,
    /// Time assembling the mosaic into the output (nearest-neighbour
    /// resample). For a view not assembled yet ([`MetaTilePixels::Image`]),
    /// the time mapping its axes.
    pub assemble: Duration,
    /// PNG only: painting the background and scanning for a palette
    /// ([`EncodedImage::palette`]). 0 until the image is encoded.
    pub palette: Duration,
    /// Time in the image encoder ([`EncodedImage::encode`]). 0 for an
    /// all-nodata render.
    pub encode: Duration,
}

/// Outcome of a meta-tiled render.
pub enum MetaTile {
    /// Assembled, encoded image bytes in the requested format, plus phase timing.
    Image {
        bytes: Vec<u8>,
        stats: MetaTileStats,
    },
    /// Every covered pixel is nodata — the caller should emit its own
    /// all-nodata tile, transparent or its opaque background (matching the
    /// existing all-nodata fast path). `stats` still carries the tile-loop
    /// timing (assemble/encode are skipped, so 0).
    Empty { stats: MetaTileStats },
    /// Meta-tiling declined (degenerate bbox, over-zoom past the ladder, a
    /// covering tile count above [`tile_budget`], or a projected tile whose
    /// edges miss the valid area reaching into it); the caller should fall
    /// back to a direct single-shot render.
    Fallback,
}

/// Outcome of a meta-tiled view before encoding, from [`assemble_metatiled`]
/// and [`assemble_metatiled_composite`]: what [`MetaTile`] is made of. A WMS
/// GetMap of one layer encodes the view ([`MetaTileView::encode`]); one of
/// several draws each layer's pixels ([`MetaTileView::into_rgba`]) over the
/// last and encodes the result once (#1181).
pub enum MetaTilePixels {
    /// The view, with no background, and the phase timing so far (`encode`
    /// is 0: nothing is encoded yet).
    Image {
        view: MetaTileView,
        stats: MetaTileStats,
    },
    /// Every covered pixel is nodata, as [`MetaTile::Empty`].
    Empty { stats: MetaTileStats },
    /// Meta-tiling declined, as [`MetaTile::Fallback`].
    Fallback,
}

/// A meta-tiled view: its covering tiles, and which texel each output pixel
/// takes from them. Its pixels are copied out when it is encoded or drawn.
///
/// A PNG is assembled a line at a time into the encoder's palette scan, so
/// the RGBA view, 4 bytes a pixel, is never held. Built whole, a view past
/// the allocator's reuse limit is fresh zero pages on every request, and a
/// mostly transparent one leaves most of them untouched until the encoder
/// reads them: a page fault per 4 KiB, which cost more than the palette scan.
pub struct MetaTileView {
    width: u32,
    height: u32,
    tiles: Mosaic,
    runs: Vec<ColumnRun>,
    /// The global texel row of each output line.
    rows: Vec<i64>,
}

/// An encoded [`MetaTileView`], and what copying its pixels out of the tiles
/// took: `assemble`, never part of the image's own times, though a PNG
/// alternates the copy and the palette scan line by line.
pub struct EncodedView {
    pub image: EncodedImage,
    pub assemble: Duration,
}

impl MetaTileView {
    /// The `width × height` RGBA pixels, with no background.
    pub fn into_rgba(self) -> Vec<u8> {
        self.rgba()
    }

    fn rgba(&self) -> Vec<u8> {
        // usize arithmetic throughout: `width * height * 4` overflows `u32`
        // past ~46 340 px/side. Callers must keep `width * height` within a
        // sane bound (the WMS handler enforces MAX_MAP_PIXELS = 64M,
        // MAX_MAP_DIMENSION = 8000).
        let line_len = self.width as usize * 4;
        let mut out = vec![0u8; line_len * self.height as usize];
        for (line, &row) in out.chunks_exact_mut(line_len).zip(&self.rows) {
            self.tiles.copy_line(&self.runs, row, line);
        }
        out
    }

    /// The view encoded in `format`, first composited over `background` when
    /// one is given: the bytes [`crate::encode_rgba`] gives for
    /// [`Self::into_rgba`].
    pub fn encode(
        self,
        format: ImageFormat,
        background: Option<[u8; 3]>,
    ) -> Result<EncodedView, DataServerError> {
        let (width, height) = (self.width, self.height);
        let mut assemble = Duration::ZERO;
        let mut palette = Duration::ZERO;
        let background = Background::from(background);
        if format == ImageFormat::Png {
            if let Some(image) = self.indexed(background, &mut assemble, &mut palette) {
                let start = Instant::now();
                let bytes = image.encode()?;
                let image = EncodedImage {
                    bytes,
                    format: EncodedFormat::Png8,
                    palette: Some(palette),
                    encode: start.elapsed(),
                };
                return Ok(EncodedView { image, assemble });
            }
        }
        let start = Instant::now();
        let mut rgba = self.rgba();
        assemble += start.elapsed();
        let image = if format == ImageFormat::Png {
            // Over 256 colours, as the lines showed: no second palette scan.
            let start = Instant::now();
            background.paint(&mut rgba, width, None);
            let painted = Instant::now();
            EncodedImage {
                bytes: encode_png_rgba(&rgba, width, height)?,
                format: EncodedFormat::PngRgba,
                palette: Some(palette + (painted - start)),
                encode: painted.elapsed(),
            }
        } else {
            crate::encode_image(&mut rgba, width, height, format, background, None)?
        };
        Ok(EncodedView { image, assemble })
    }

    /// The view as a palette image over `background`, or `None` when it has
    /// more than 256 colours.
    fn indexed(
        &self,
        background: Background,
        assemble: &mut Duration,
        palette: &mut Duration,
    ) -> Option<IndexedImage> {
        let mut image = IndexedImage::new(self.width, self.height);
        let mut line = vec![0u8; self.width as usize * 4];
        let mut start = Instant::now();
        for &row in &self.rows {
            line.fill(0);
            self.tiles.copy_line(&self.runs, row, &mut line);
            let copied = Instant::now();
            *assemble += copied - start;
            background.paint(&mut line, self.width, None);
            let fits = image.push(&line);
            start = Instant::now();
            *palette += start - copied;
            if !fits {
                return None;
            }
        }
        Some(image)
    }
}

impl MetaTilePixels {
    /// The view encoded in `format`, first composited over `background`
    /// when one is given, its assembly and encode time in the stats.
    fn encode(
        self,
        format: ImageFormat,
        background: Option<[u8; 3]>,
    ) -> Result<MetaTile, DataServerError> {
        Ok(match self {
            MetaTilePixels::Image { view, mut stats } => {
                let encoded = view.encode(format, background)?;
                stats.assemble += encoded.assemble;
                stats.palette = encoded.image.palette.unwrap_or_default();
                stats.encode = encoded.image.encode;
                MetaTile::Image {
                    bytes: encoded.image.bytes,
                    stats,
                }
            }
            MetaTilePixels::Empty { stats } => MetaTile::Empty { stats },
            MetaTilePixels::Fallback => MetaTile::Fallback,
        })
    }
}

/// Render a supported projected GetMap as cached 256×256 tiles, assembled
/// affinely in the requested CRS. Geographic/unknown projections decline.
///
/// `bbox_deg` is the WGS84 source-read envelope; projected viewport metres
/// come from `output_crs`. Each closure call receives its OWN projected tile
/// bounds plus their WGS84 envelope, never the original viewport's bounds. A
/// covering tile wholly outside the projection's valid area is all nodata,
/// with no closure call (`ds_core::geo::outside_projection_domain`).
///
/// `background` (`Some` = opaque output, WMS `TRANSPARENT=FALSE`) is applied
/// only when encoding the assembled view: the cached tiles stay RGBA, so
/// transparent and opaque views of one area share them.
#[allow(clippy::too_many_arguments)]
pub fn render_metatiled<F>(
    bbox_deg: [f64; 4],
    output_crs: &OutputCrs,
    width: u32,
    height: u32,
    prefix: &TileKeyPrefix,
    colormap: &dyn ColorMap,
    format: ImageFormat,
    background: Option<[u8; 3]>,
    cache: &TilePixelCache,
    render_tile: F,
) -> Result<MetaTile, DataServerError>
where
    F: Fn([f64; 4], u32, u32, &OutputCrs) -> Result<RasterTile, DataServerError>,
{
    assemble_metatiled(
        bbox_deg,
        output_crs,
        width,
        height,
        prefix,
        colormap,
        cache,
        render_tile,
    )?
    .encode(format, background)
}

/// [`render_metatiled`]'s view before encoding, with no background, from the
/// same cached tiles.
#[allow(clippy::too_many_arguments)]
pub fn assemble_metatiled<F>(
    bbox_deg: [f64; 4],
    output_crs: &OutputCrs,
    width: u32,
    height: u32,
    prefix: &TileKeyPrefix,
    colormap: &dyn ColorMap,
    cache: &TilePixelCache,
    render_tile: F,
) -> Result<MetaTilePixels, DataServerError>
where
    F: Fn([f64; 4], u32, u32, &OutputCrs) -> Result<RasterTile, DataServerError>,
{
    render_metatiled_with(
        bbox_deg,
        output_crs,
        width,
        height,
        prefix,
        cache,
        false,
        |tbbox, tw, th, tile_output, times| {
            let t_engine = Instant::now();
            let tile = render_tile(tbbox, tw, th, tile_output)?;
            times.engine += t_engine.elapsed();
            if tile.is_empty() {
                return Ok(None);
            }
            let t_colorize = Instant::now();
            let rgba = colorize(&tile, colormap);
            times.colorize += t_colorize.elapsed();
            Ok(Some(rgba))
        },
    )
}

/// [`render_metatiled`] for an RGB composite layer: each uncached tile's
/// band tiles, from `render_bands` in [`CompositeSpec::parameters`] order,
/// are composed by [`crate::compose_tiles`] instead of colorized. The cached
/// tiles are the composed RGBA, so the tile cache, the assembly and the
/// `background` handling are the colormap path's. `prefix` must name the
/// composite layer and the timestep every band is read from (#507).
#[allow(clippy::too_many_arguments)]
pub fn render_metatiled_composite<F>(
    bbox_deg: [f64; 4],
    output_crs: &OutputCrs,
    width: u32,
    height: u32,
    prefix: &TileKeyPrefix,
    spec: &CompositeSpec,
    format: ImageFormat,
    background: Option<[u8; 3]>,
    cache: &TilePixelCache,
    render_bands: F,
) -> Result<MetaTile, DataServerError>
where
    F: Fn([f64; 4], u32, u32, &OutputCrs) -> Result<Vec<RasterTile>, DataServerError>,
{
    assemble_metatiled_composite(
        bbox_deg,
        output_crs,
        width,
        height,
        prefix,
        spec,
        cache,
        render_bands,
    )?
    .encode(format, background)
}

/// [`render_metatiled_composite`]'s view before encoding: the assembled
/// RGBA pixels, with no background, from the same cached tiles.
#[allow(clippy::too_many_arguments)]
pub fn assemble_metatiled_composite<F>(
    bbox_deg: [f64; 4],
    output_crs: &OutputCrs,
    width: u32,
    height: u32,
    prefix: &TileKeyPrefix,
    spec: &CompositeSpec,
    cache: &TilePixelCache,
    render_bands: F,
) -> Result<MetaTilePixels, DataServerError>
where
    F: Fn([f64; 4], u32, u32, &OutputCrs) -> Result<Vec<RasterTile>, DataServerError>,
{
    render_metatiled_with(
        bbox_deg,
        output_crs,
        width,
        height,
        prefix,
        cache,
        false,
        |tbbox, tw, th, tile_output, times| {
            let t_engine = Instant::now();
            let tiles = render_bands(tbbox, tw, th, tile_output)?;
            times.engine += t_engine.elapsed();
            let t_colorize = Instant::now();
            let rgba = crate::compose_tiles(&tiles, spec)?;
            times.colorize += t_colorize.elapsed();
            Ok(rgba)
        },
    )
}

/// [`assemble_metatiled`] for a contour style (#1378): each uncached tile is
/// read grown by its [`ContourPlan`] margin (`render_tile` gets the grown
/// box, size and output CRS) and drawn by [`ContourPlan::draw`], the lines
/// over `fill` when given. The cached tiles are the drawn RGBA, keyed on the
/// contour style's name in `prefix`. Every tile of a ladder level traces its
/// neighbours' edge cells too, and smooths alike (`source_deg`, as for
/// [`ContourPlan::new`]), so lines meet across tile edges.
///
/// Only a view on a ladder step is meta-tiled: anywhere else this declines
/// ([`MetaTilePixels::Fallback`]) and the caller renders directly. Between
/// steps the assembly downsamples the tiles by up to √2, nearest, and a
/// 1-px line loses up to a fifth of its core pixels and looks up to 29 %
/// thinner. A colour fill survives that; a line does not. Off-ladder
/// contour views therefore read the engine per view, as Maps and Tiles do,
/// and only the rendered-image cache serves their repeats.
#[allow(clippy::too_many_arguments)]
pub fn assemble_metatiled_contours<F>(
    bbox_deg: [f64; 4],
    output_crs: &OutputCrs,
    width: u32,
    height: u32,
    prefix: &TileKeyPrefix,
    contour: &ContourStyle,
    fill: Option<&dyn ColorMap>,
    source_deg: Option<f64>,
    cache: &TilePixelCache,
    render_tile: F,
) -> Result<MetaTilePixels, DataServerError>
where
    F: Fn([f64; 4], u32, u32, &OutputCrs) -> Result<RasterTile, DataServerError>,
{
    render_metatiled_with(
        bbox_deg,
        output_crs,
        width,
        height,
        prefix,
        cache,
        true,
        |tbbox, tw, th, tile_output, times| {
            let plan = ContourPlan::new(contour, tbbox, tw, th, tile_output, source_deg);
            let t_engine = Instant::now();
            let tile = render_tile(
                plan.fetch_bbox(),
                plan.fetch_width(),
                plan.fetch_height(),
                plan.fetch_crs(),
            )?;
            times.engine += t_engine.elapsed();
            let t_colorize = Instant::now();
            let rgba = plan.draw(&tile, contour, fill)?;
            times.colorize += t_colorize.elapsed();
            Ok(rgba)
        },
    )
}

/// Engine and colorize time of one meta-tiled view's uncached tiles, summed
/// by the pixel closure of [`render_metatiled_with`].
#[derive(Default)]
struct TileTimes {
    engine: Duration,
    colorize: Duration,
}

/// Why a covering tile was not rendered.
enum TileError {
    /// The view must be rendered directly ([`MetaTilePixels::Fallback`]).
    Fallback,
    Failed(DataServerError),
}

impl From<DataServerError> for TileError {
    fn from(error: DataServerError) -> Self {
        Self::Failed(error)
    }
}

/// The meta-tiling behind [`assemble_metatiled`],
/// [`assemble_metatiled_composite`] and [`assemble_metatiled_contours`].
/// `tile_pixels` renders one uncached tile to its `TILE_PX × TILE_PX` RGBA
/// pixels, or `None` when all of them are nodata, adding its engine and
/// colorize time to the [`TileTimes`]. `on_steps_only` declines a view off
/// the ladder's steps.
#[allow(clippy::too_many_arguments)]
fn render_metatiled_with<F>(
    bbox_deg: [f64; 4],
    output_crs: &OutputCrs,
    width: u32,
    height: u32,
    prefix: &TileKeyPrefix,
    cache: &TilePixelCache,
    on_steps_only: bool,
    tile_pixels: F,
) -> Result<MetaTilePixels, DataServerError>
where
    F: Fn(
        [f64; 4],
        u32,
        u32,
        &OutputCrs,
        &mut TileTimes,
    ) -> Result<Option<Vec<u8>>, DataServerError>,
{
    let [w, s, e, n] = bbox_deg;
    if width == 0
        || height == 0
        || !(w.is_finite() && s.is_finite() && e.is_finite() && n.is_finite())
    {
        return Ok(MetaTilePixels::Fallback);
    }

    let Some(grid) = Grid::for_output(output_crs) else {
        return Ok(MetaTilePixels::Fallback);
    };
    let (origin_x, origin_y) = grid.origin();
    // Keep the viewport exact. Only Web Mercator tile selection is clamped
    // to its world; neither projected grid clips the requested rectangle.
    let [west_m, south_m, east_m, north_m] = match output_crs {
        OutputCrs::Projected { bbox, .. } => *bbox,
        _ => [lon_to_x(w), lat_to_y(s), lon_to_x(e), lat_to_y(n)],
    };
    if ![west_m, south_m, east_m, north_m]
        .iter()
        .all(|v| v.is_finite())
    {
        return Ok(MetaTilePixels::Fallback);
    }
    if !(east_m > west_m && north_m > south_m) {
        // Antimeridian crossing or degenerate extent — let the caller render directly.
        return Ok(MetaTilePixels::Fallback);
    }

    // Snap to the ladder using the finer of the two axis resolutions (so neither
    // axis is upscaled), then derive the tile grid at that level.
    let res = ((east_m - west_m) / width as f64).min((north_m - south_m) / height as f64);
    let level = grid.snap_level(res);
    if level > MAX_LEVEL {
        // Requested resolution is finer than the deepest ladder step (~9 mm/px —
        // an absurd over-zoom). Meta-tiling would have to upscale; render
        // directly at the exact requested resolution instead.
        return Ok(MetaTilePixels::Fallback);
    }
    // Tile edge length in metres.
    let span = TILE_PX as f64 * grid.level_res(level);
    // `on_steps_only` (contour lines): both axes exactly at the step, so
    // the assembly is a crop, never a downsample.
    if on_steps_only {
        let step = grid.level_res(level);
        let on_step = |res: f64| ((res - step) / step).abs() < 1e-6;
        if !(on_step((east_m - west_m) / width as f64)
            && on_step((north_m - south_m) / height as f64))
        {
            return Ok(MetaTilePixels::Fallback);
        }
    }

    // Columns count from the west edge of the world copy the view's grid is
    // anchored to (#1189); the world in place's for every view centred in
    // it, and on every even level.
    let copy = grid.world_copy(level, west_m, east_m);
    let anchor_x = origin_x + copy as f64 * TURN;

    // A tiny epsilon trims a spurious tile when an edge is on a grid line.
    let eps = span * 1e-9;
    let (tile_south, tile_north) = if grid == Grid::WebMercator {
        (
            lat_to_y(s.clamp(-LAT_LIMIT_DEG, LAT_LIMIT_DEG)),
            lat_to_y(n.clamp(-LAT_LIMIT_DEG, LAT_LIMIT_DEG)),
        )
    } else {
        (south_m, north_m)
    };
    let indices = [
        ((west_m - anchor_x) / span).floor(),
        ((east_m - anchor_x - eps) / span).floor(),
        ((origin_y - tile_north) / span).floor(),
        ((origin_y - tile_south - eps) / span).floor(),
    ];
    // Keep signed index subtraction and global pixel coordinates in range.
    if indices
        .iter()
        .any(|v| !v.is_finite() || v.abs() > (i64::MAX / (2 * TILE_PX as i64)) as f64)
    {
        return Ok(MetaTilePixels::Fallback);
    }
    let [col0, col1, row0, row1] = indices.map(|v| v as i64);
    let ncols = (col1 - col0 + 1).max(1) as usize;
    let nrows = (row1 - row0 + 1).max(1) as usize;
    if ncols.saturating_mul(nrows) > tile_budget(width, height) {
        BUDGET_DECLINES.fetch_add(1, Ordering::Relaxed);
        return Ok(MetaTilePixels::Fallback);
    }

    let mut misses: u32 = 0;
    let mut colorized: u32 = 0;
    let mut times = TileTimes::default();
    let tiles_count = (ncols * nrows) as u32;
    let key_of = |col: i64, row: i64| TileKey {
        layer: prefix.layer.clone(),
        parameter: prefix.parameter.clone(),
        style: prefix.style.clone(),
        time: prefix.time,
        z: prefix.z,
        reference_time: prefix.reference_time,
        content_version: prefix.content_version,
        grid,
        level,
        copy,
        col,
        row,
    };
    // Render the uncached tile at `col`, `row`.
    let mut render_tile = |col: i64, row: i64| -> Result<CachedTilePixels, TileError> {
        misses += 1;
        let tx0 = anchor_x + col as f64 * span;
        let tx1 = tx0 + span;
        let ty_top = origin_y - row as f64 * span;
        let ty_bot = ty_top - span;
        let pixels = match output_crs {
            OutputCrs::Projected { crs, .. } => {
                let bbox = [tx0, ty_bot, tx1, ty_top];
                if outside_projection_domain(crs, bbox) {
                    // Wholly past the projection's valid area, as a cover's
                    // tiles past a pole, past the LAEA disk or past TM's
                    // east and west edges are: no pixel has a place to
                    // read, all nodata (#1113).
                    None
                } else {
                    // Without an envelope the tile's edges miss the valid
                    // area reaching into it. Preserve the direct path's
                    // handling.
                    let envelope = wgs84_envelope(crs, bbox).ok_or(TileError::Fallback)?;
                    let tile_output = OutputCrs::Projected {
                        crs: crs.clone(),
                        bbox,
                    };
                    tile_pixels(envelope, TILE_PX, TILE_PX, &tile_output, &mut times)?
                }
            }
            _ => tile_pixels(
                [
                    x_to_lon(tx0),
                    y_to_lat(ty_bot),
                    x_to_lon(tx1),
                    y_to_lat(ty_top),
                ],
                TILE_PX,
                TILE_PX,
                &OutputCrs::WebMercator,
                &mut times,
            )?,
        };
        // All-nodata tiles are cached as a `None` marker: cheap to store
        // (no 256 KB buffer) yet still a cache hit, so a sparse extent is
        // not re-decoded every request nor crowds out real-data tiles.
        let Some(rgba) = pixels else {
            return Ok(CachedTilePixels { rgba: None });
        };
        // The assembly indexes a full tile; a short buffer would panic there
        // instead of failing this render.
        let expected = TILE_PX as usize * TILE_PX as usize * 4;
        if rgba.len() != expected {
            return Err(TileError::Failed(DataServerError::Render(format!(
                "meta-tile render returned {} RGBA bytes, expected {expected}",
                rgba.len()
            ))));
        }
        colorized += 1;
        Ok(CachedTilePixels {
            rgba: Some(rgba.into()),
        })
    };

    // Render or fetch each covering tile's RGBA pixels. `None` = an all-nodata
    // tile (cached as a marker, drawn transparent at assembly time). The cover
    // is a dense rectangle, so the tiles live in a row-major `Vec` indexed by
    // grid position for the assembly below.
    //
    // Each tile renders once however many requests want it (#512). A tile
    // another request is rendering is left for last, so requests for one new
    // frame split its tiles instead of queueing behind the first: only then
    // is it waited for, until the request deadline. A request holds one claim
    // at a time and waits holding none, so two never wait on each other. A
    // failed render inserts nothing and hands its claim to a waiter, which
    // renders the tile itself.
    let mut tiles = Mosaic {
        col0,
        row0,
        ncols,
        nrows,
        tiles: Vec::with_capacity(ncols * nrows),
    };
    let mut in_flight = Vec::new();
    let mut shared: u32 = 0;
    let t_loop = Instant::now();
    let fetched = (|| {
        for row in row0..=row1 {
            for col in col0..=col1 {
                ds_core::deadline::check()?;
                let key = key_of(col, row);
                let entry = cache
                    .cache
                    .get_value_or_guard_untracked(&key, Duration::ZERO);
                let rgba = match entry {
                    CacheEntry::Value(pixels) => {
                        cache.cache.record_hit();
                        pixels.rgba
                    }
                    CacheEntry::Vacant(claim) => {
                        cache.cache.record_claimed_miss(&claim);
                        // Dropping the claim on an error lets a waiter retry.
                        let pixels = render_tile(col, row)?;
                        // `Err` when a reload evicted the claim meanwhile:
                        // this view draws the pixels all the same.
                        let _ = claim.insert(pixels.clone());
                        pixels.rgba
                    }
                    CacheEntry::Timeout => {
                        in_flight.push((tiles.tiles.len(), col, row));
                        None
                    }
                };
                tiles.tiles.push(rgba);
            }
        }
        for &(index, col, row) in &in_flight {
            let mut taken_over = false;
            let pixels = cache.cache.get_or_insert_with_until(
                &key_of(col, row),
                ds_core::deadline::current(),
                || {
                    taken_over = true;
                    render_tile(col, row)
                },
                || TileError::Failed(DataServerError::DeadlineExceeded),
            )?;
            tiles.tiles[index] = pixels.rgba;
            shared += u32::from(!taken_over);
        }
        Ok(())
    })();
    match fetched {
        Ok(()) => {}
        Err(TileError::Fallback) => return Ok(MetaTilePixels::Fallback),
        Err(TileError::Failed(error)) => return Err(error),
    }
    let any_data = tiles.tiles.iter().any(Option::is_some);
    let tile_loop = t_loop.elapsed();

    if !any_data {
        return Ok(MetaTilePixels::Empty {
            stats: MetaTileStats {
                tiles: tiles_count,
                misses,
                shared,
                colorized,
                tile_loop,
                engine: times.engine,
                colorize: times.colorize,
                ..MetaTileStats::default()
            },
        });
    }

    // Resample the tile mosaic into the exact viewport. Output pixels are
    // uniform in the output CRS metres, so this is a pure affine map into
    // global tile-pixel space. Nearest-neighbour sampling preserves palettes.
    let res_x = (east_m - west_m) / width as f64;
    let res_y = (north_m - south_m) / height as f64;
    let to_global_x = |x_m: f64| (x_m - anchor_x) / span * TILE_PX as f64;
    let to_global_y = |y_m: f64| (origin_y - y_m) / span * TILE_PX as f64;

    let t_assemble = Instant::now();
    // A pixel's column depends on its x alone and its row on its y alone, so
    // each axis is mapped once, not once per pixel.
    let cols: Vec<i64> = (0..width)
        .map(|px| to_global_x(west_m + (px as f64 + 0.5) * res_x).floor() as i64)
        .collect();
    let rows = (0..height)
        .map(|py| to_global_y(north_m - (py as f64 + 0.5) * res_y).floor() as i64)
        .collect();
    let view = MetaTileView {
        width,
        height,
        runs: tiles.column_runs(&cols),
        tiles,
        rows,
    };
    let assemble = t_assemble.elapsed();

    Ok(MetaTilePixels::Image {
        view,
        stats: MetaTileStats {
            tiles: tiles_count,
            misses,
            shared,
            colorized,
            tile_loop,
            engine: times.engine,
            colorize: times.colorize,
            assemble,
            ..MetaTileStats::default()
        },
    })
}

/// The rendered covering tiles, stored row-major over the dense rectangular
/// grid `[col0..col0+ncols) × [row0..row0+nrows)`. `None` = an all-nodata
/// tile. Indexed (not hashed): the assembly looks a tile up for every run of
/// every output line.
struct Mosaic {
    col0: i64,
    row0: i64,
    ncols: usize,
    nrows: usize,
    tiles: Vec<Option<Arc<[u8]>>>,
}

/// Consecutive output pixels whose texels lie in one column of the mosaic's
/// tiles.
struct ColumnRun {
    /// The run's first output pixel.
    start: usize,
    /// The tile column, from the mosaic's first.
    tile: usize,
    /// Each pixel's texel column within the tile, below [`TILE_PX`].
    texels: Vec<u8>,
}

// `ColumnRun::texels` holds a texel column in a byte.
const _: () = assert!(TILE_PX == 256);

/// The nearest-neighbour assembly: the texel whose cell `[n, n+1)` contains
/// the sample point, i.e. `floor(gx)` — the same source→pixel convention the
/// engine and the direct (non-meta) render path use (`world_to_pixel_f64` +
/// `floor`).
///
/// **Assembly is deliberately nearest, not bilinear (#202 follow-up).** The
/// source layers are categorical/discrete — a radar dBZ composite colorizes to
/// a small fixed palette (≤256 colours) — and bilinearly blending adjacent
/// texels *fabricates intermediate colours*: a 46-colour palette became ~22 000
/// shades plus a full 256-level alpha ramp, which defeats the encoder's PNG8
/// indexing and bloated the output ~9× per pixel (0.68 vs 0.077 B/px), worst on
/// high-DPI screens whose request resolution falls between zoom-ladder levels
/// (maximal fractional sampling ⇒ blending on nearly every pixel). Nearest
/// preserves the discrete palette so PNG8 is kept, makes the Web Mercator path
/// match the direct / EPSG:3067 path in character, and is cheaper (one lookup
/// vs four texels + premultiplied blend). The cost is crisper (un-smoothed)
/// edges when up/down-scaling between ladder levels — but genuinely continuous
/// fields colorize to >256 colours and stay RGBA32 regardless, so they forgo
/// only cosmetic smoothing, not size.
impl Mosaic {
    /// The runs of `cols`, the global texel column of each output pixel.
    /// A pixel outside the cover (only reachable ≤1px past an edge) is in
    /// none, and stays transparent.
    fn column_runs(&self, cols: &[i64]) -> Vec<ColumnRun> {
        let mut runs: Vec<ColumnRun> = Vec::with_capacity(self.ncols + 1);
        for (px, &xi) in cols.iter().enumerate() {
            let tile = xi.div_euclid(TILE_PX as i64).wrapping_sub(self.col0) as usize;
            if tile >= self.ncols {
                continue;
            }
            let texel = xi.rem_euclid(TILE_PX as i64) as u8;
            match runs.last_mut() {
                Some(run) if run.tile == tile && run.start + run.texels.len() == px => {
                    run.texels.push(texel);
                }
                _ => runs.push(ColumnRun {
                    start: px,
                    tile,
                    texels: vec![texel],
                }),
            }
        }
        runs
    }

    /// Copy global texel row `yi` into `line`, one output line of zeroed
    /// RGBA. Nodata markers and rows outside the cover (≤1px past an edge)
    /// leave it transparent.
    fn copy_line(&self, runs: &[ColumnRun], yi: i64, line: &mut [u8]) {
        let row = yi.div_euclid(TILE_PX as i64).wrapping_sub(self.row0) as usize;
        if row >= self.nrows {
            return;
        }
        const TEXELS: usize = TILE_PX as usize;
        let first = yi.rem_euclid(TILE_PX as i64) as usize * TEXELS;
        let (line, _) = line.as_chunks_mut::<4>();
        for run in runs {
            let Some(rgba) = &self.tiles[row * self.ncols + run.tile] else {
                continue;
            };
            // A fixed-size row: a byte's index into it needs no bounds check.
            let Some(texels) = rgba.as_chunks::<4>().0[first..].first_chunk::<TEXELS>() else {
                continue;
            };
            let out = &mut line[run.start..run.start + run.texels.len()];
            for (pixel, &texel) in out.iter_mut().zip(&run.texels) {
                *pixel = texels[texel as usize];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_pixel_cache_evicts_one_collection_only() {
        let key_for = |layer: &str| TileKey {
            layer: layer.to_string(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
            grid: Grid::WebMercator,
            level: 3,
            copy: 0,
            col: 1,
            row: 2,
        };
        let cache = TilePixelCache::new(16);
        let marker = CachedTilePixels { rgba: None };
        cache.cache.insert(key_for("radar"), marker.clone());
        cache.cache.insert(key_for("radar-fivih"), marker.clone());
        cache.cache.insert(key_for("lightning"), marker);
        cache.evict_collection("radar");
        // The per-site derived id is covered by the dash rule; unrelated ids stay.
        assert!(!cache.cache.contains_key(&key_for("radar")));
        assert!(!cache.cache.contains_key(&key_for("radar-fivih")));
        assert!(cache.cache.contains_key(&key_for("lightning")));
    }

    /// #1311: a resize keeps the tiles that fit; a growth keeps them all,
    /// and the cache reports its new capacity at once. A shrink stops where
    /// its shards' slices still hold 32 tiles.
    #[test]
    fn a_resized_tile_cache_keeps_what_fits() {
        let cache = TilePixelCache::new(64);
        cache.fill_for_test("radar", 16);
        let before = cache.len();
        assert!(before > 0);
        cache.resize(128);
        assert_eq!(cache.capacity(), 128 * ds_cache::MIB);
        assert_eq!(cache.metrics().capacity_bytes, 128 * ds_cache::MIB);
        assert_eq!(cache.len(), before, "a growth keeps every tile");
        assert!(cache.resizes_in_place_to(64));
        cache.resize(64);
        assert_eq!(
            (cache.capacity(), cache.len()),
            (64 * ds_cache::MIB, before)
        );
        // At 1 MiB a new cache is one shard; this one keeps its slices.
        assert!(!cache.resizes_in_place_to(1));
        cache.resize(1);
        assert!(cache.capacity() >= ds_cache::MIB);
        assert!(cache.weight() <= cache.capacity());
        cache.resize(0);
        assert_eq!((cache.capacity(), cache.len()), (0, 0));
        assert!(!cache.resizes_in_place_to(64));
    }

    /// A 2×1-texel mosaic in one tile: texel (0,0)=`a`, texel (1,0)=`b`, rest
    /// `fill`. Lets us probe sampling exactly across a colour boundary.
    fn two_color_tile(a: [u8; 4], b: [u8; 4], fill: [u8; 4]) -> Mosaic {
        let mut tile = vec![0u8; TILE_PX as usize * TILE_PX as usize * 4];
        for px in tile.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&fill);
        }
        tile[0..4].copy_from_slice(&a); // texel (0,0)
        tile[4..8].copy_from_slice(&b); // texel (1,0)
        Mosaic {
            col0: 0,
            row0: 0,
            ncols: 1,
            nrows: 1,
            tiles: vec![Some(Arc::from(tile.into_boxed_slice()))],
        }
    }

    /// The texel at global coordinates `(gx, gy)`, looked up on its own: what
    /// the line-wise assembly must give that pixel.
    fn sample_nearest(tiles: &Mosaic, gx: f64, gy: f64) -> [u8; 4] {
        let (xi, yi) = (gx.floor() as i64, gy.floor() as i64);
        let c = xi.div_euclid(TILE_PX as i64) - tiles.col0;
        let r = yi.div_euclid(TILE_PX as i64) - tiles.row0;
        if c < 0 || c >= tiles.ncols as i64 || r < 0 || r >= tiles.nrows as i64 {
            return [0; 4];
        }
        let Some(rgba) = &tiles.tiles[r as usize * tiles.ncols + c as usize] else {
            return [0; 4];
        };
        let (lx, ly) = (
            xi.rem_euclid(TILE_PX as i64) as usize,
            yi.rem_euclid(TILE_PX as i64) as usize,
        );
        rgba.as_chunks::<4>().0[ly * TILE_PX as usize + lx]
    }

    /// One output line of the assembly, the pixels at `gxs` on row `gy`.
    fn assembled(tiles: &Mosaic, gxs: &[f64], gy: f64) -> Vec<[u8; 4]> {
        let cols: Vec<i64> = gxs.iter().map(|gx| gx.floor() as i64).collect();
        let mut line = vec![0u8; cols.len() * 4];
        tiles.copy_line(&tiles.column_runs(&cols), gy.floor() as i64, &mut line);
        line.as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn a_line_holds_every_pixels_own_texel() {
        // 3×2 tiles at negative indices, one a nodata marker, every texel
        // of the others distinct.
        let tile = |seed: u32| -> Option<Arc<[u8]>> {
            let texels: Vec<u8> = (0..TILE_PX * TILE_PX)
                .flat_map(|i| (i + seed * TILE_PX * TILE_PX + 1).to_le_bytes())
                .collect();
            Some(Arc::from(texels))
        };
        let mosaic = Mosaic {
            col0: -2,
            row0: -1,
            ncols: 3,
            nrows: 2,
            tiles: vec![tile(0), tile(1), tile(2), tile(3), None, tile(4)],
        };
        // From before the cover to past it on both axes: a texel per pixel,
        // the widest step of a ladder level (√2), and an upscale.
        for step in [1.0, std::f64::consts::SQRT_2, 0.37] {
            let count = (800.0 / step) as usize;
            let gxs: Vec<f64> = (0..count).map(|i| -515.3 + i as f64 * step).collect();
            for gy in (0..530).map(|i| -258.6 + i as f64) {
                let want: Vec<[u8; 4]> = gxs
                    .iter()
                    .map(|&gx| sample_nearest(&mosaic, gx, gy))
                    .collect();
                assert_eq!(assembled(&mosaic, &gxs, gy), want, "step {step}, gy {gy}");
            }
        }
    }

    #[test]
    fn assembly_picks_containing_texel() {
        let a = [37u8, 211, 99, 255];
        let b = [10u8, 20, 30, 128];
        let m = two_color_tile(a, b, [0, 0, 0, 0]);
        // gx in [0,1) → texel 0; gx in [1,2) → texel 1. y stays in row 0.
        assert_eq!(assembled(&m, &[0.5, 0.99, 1.0, 1.5], 0.5), [a, a, b, b]);
    }

    #[test]
    fn assembly_never_blends_across_a_boundary() {
        // Regression for the PNG8 bloat: assembling across a colour boundary
        // must return one of the two source colours, NEVER a fabricated blend.
        // (Bilinear assembly produced ~22k shades from a ≤256-colour palette,
        // forcing RGBA32 and ~9× larger images.)
        let a = [200u8, 0, 0, 255];
        let b = [0u8, 0, 200, 255];
        let m = two_color_tile(a, b, [0, 0, 0, 0]);
        for i in 0..=100 {
            let gx = i as f64 / 100.0 * 2.0; // sweep 0..2 across the boundary
            let s = assembled(&m, &[gx], 0.5)[0];
            assert!(
                s == a || s == b || s == [0, 0, 0, 0],
                "nearest must not blend: got {s:?} at gx={gx}"
            );
        }
    }

    #[test]
    fn assembly_is_transparent_outside_tiles() {
        // Fully-transparent region (the common radar case) → [0, 0, 0, 0].
        let empty = Mosaic {
            col0: 0,
            row0: 0,
            ncols: 1,
            nrows: 1,
            tiles: vec![None],
        };
        assert_eq!(assembled(&empty, &[100.3, 300.0], 50.7), [[0; 4]; 2]);
    }

    #[test]
    fn standard_zoom_resolutions_snap_exactly() {
        // Resolution at integer WebMercator zoom z is Z0_RES / 2^z, which must
        // snap to even ladder level 2z with no over-render (level_res == res).
        for z in 0..=20 {
            let res = Z0_RES / 2f64.powi(z);
            let level = Grid::WebMercator.snap_level(res);
            assert_eq!(level, 2 * z, "zoom {z} should snap to even level {}", 2 * z);
            assert!(
                (Grid::WebMercator.level_res(level) - res).abs() / res < 1e-9,
                "level_res must equal the standard-zoom resolution"
            );
        }
    }

    #[test]
    fn snap_never_upscales_and_is_bounded() {
        // For a resolution well between zoom 8 and 9 (outside the snap_level
        // epsilon band — see its doc for the bounded ~2^(5e-7) exception), the
        // chosen level must be finer (≤ res) and at most one half-octave finer.
        let res8 = Z0_RES / 2f64.powi(8);
        let res9 = Z0_RES / 2f64.powi(9);
        let res = (res8 + res9) / 2.0; // between two standard zooms
        let level = Grid::WebMercator.snap_level(res);
        assert!(
            Grid::WebMercator.level_res(level) <= res,
            "must never upscale (≤ requested res)"
        );
        assert!(
            Grid::WebMercator.level_res(level) >= res / std::f64::consts::SQRT_2 - 1e-6,
            "≤ one half-octave finer"
        );
        assert!((16..=18).contains(&level));
    }

    #[test]
    fn mercator_roundtrip() {
        for &(lon, lat) in &[(0.0, 0.0), (24.94, 60.17), (-122.4, 37.8), (180.0, 85.0)] {
            let x = lon_to_x(lon);
            let y = lat_to_y(lat);
            assert!((x_to_lon(x) - lon).abs() < 1e-6, "lon roundtrip");
            assert!((y_to_lat(y) - lat).abs() < 1e-4, "lat roundtrip");
        }
        // Grid corners.
        assert!((lon_to_x(-180.0) + ORIGIN).abs() < 1e-3);
        assert!((lat_to_y(ds_core::web_mercator::LAT_LIMIT_DEG) - ORIGIN).abs() < 1.0);
    }

    /// A solid colormap so every in-extent pixel is opaque red; lets us assert
    /// the assembled output without depending on a real engine.
    struct SolidRed;
    impl ColorMap for SolidRed {
        fn color(&self, value: Option<f64>) -> [u8; 4] {
            match value {
                Some(_) => [255, 0, 0, 255],
                None => [0, 0, 0, 0],
            }
        }
    }

    fn solid_tile(
        _b: [f64; 4],
        w: u32,
        h: u32,
        _: &OutputCrs,
    ) -> Result<RasterTile, DataServerError> {
        Ok(RasterTile {
            width: w,
            height: h,
            values: vec![Some(1.0); (w * h) as usize].into(),
        })
    }

    #[test]
    fn assembles_solid_region_and_caches_tiles() {
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        // A modest viewport around Helsinki at ~zoom 6.
        let bbox = [20.0, 58.0, 30.0, 64.0];
        let out = render_metatiled(
            bbox,
            &OutputCrs::WebMercator,
            512,
            512,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            solid_tile,
        )
        .unwrap();
        let bytes = match out {
            MetaTile::Image { bytes, .. } => bytes,
            _ => panic!("expected an image"),
        };
        assert!(
            bytes.starts_with(&[0x89, b'P', b'N', b'G']),
            "valid PNG header"
        );
        // The SolidRed mosaic is ≤256 colours (solid red + transparent edge),
        // so the encode path must take the indexed-palette branch. Pinning
        // the colour type here ensures a regression that bypasses
        // `encode_png_indexed` (always falling back to RGBA) is caught in the
        // metatile assembly path too, not only in the encoder unit tests.
        {
            let decoder = png::Decoder::new(std::io::Cursor::new(&bytes[..]));
            let reader = decoder.read_info().unwrap();
            assert_eq!(
                reader.info().color_type,
                png::ColorType::Indexed,
                "a ≤256-colour mosaic must encode via the indexed-palette path"
            );
        }
        let (misses_first, _) = (cache.stats().1, ());
        assert!(misses_first > 0, "first render populates the tile cache");

        // A second, overlapping viewport must reuse cached tiles (hits > 0).
        let bbox2 = [21.0, 59.0, 31.0, 65.0];
        let _ = render_metatiled(
            bbox2,
            &OutputCrs::WebMercator,
            512,
            512,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            solid_tile,
        )
        .unwrap();
        let (hits, _) = cache.stats();
        assert!(hits > 0, "overlapping viewport should hit cached tiles");
    }

    /// `render_metatiled` is `assemble_metatiled` encoded: the assembled
    /// pixels, from the same cached tiles, encode to the same bytes, with
    /// and without a background (#1181).
    #[test]
    fn assembled_pixels_encode_to_the_rendered_view() {
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let bbox = [20.0, 58.0, 30.0, 64.0];
        for background in [None, Some([0x33, 0x66, 0x99])] {
            let MetaTile::Image { bytes, .. } = render_metatiled(
                bbox,
                &OutputCrs::WebMercator,
                300,
                200,
                &prefix,
                &SolidRed,
                ImageFormat::Png,
                background,
                &cache,
                solid_tile,
            )
            .unwrap() else {
                panic!("expected an image");
            };
            let MetaTilePixels::Image { view, stats } = assemble_metatiled(
                bbox,
                &OutputCrs::WebMercator,
                300,
                200,
                &prefix,
                &SolidRed,
                &cache,
                |_, _, _, _| panic!("every tile is cached"),
            )
            .unwrap() else {
                panic!("expected pixels");
            };
            let mut rgba = view.into_rgba();
            assert_eq!(rgba.len(), 300 * 200 * 4);
            assert_eq!(stats.encode, Duration::ZERO, "nothing encoded yet");
            assert_eq!(
                crate::encode_rgba(&mut rgba, 300, 200, ImageFormat::Png, background).unwrap(),
                bytes
            );
        }
    }

    /// A view encoded from its tiles gives the bytes of its whole RGBA
    /// buffer encoded at once: with a nodata tile, lines above the cover,
    /// colours that first appear on a later line, 257 colours or more (the
    /// RGBA fallback), every format, and a background.
    #[test]
    fn a_view_encodes_from_its_tiles_as_its_whole_buffer_does() {
        let view = |colours: u32| {
            let tile = |seed: u32| -> Option<Arc<[u8]>> {
                let texels: Vec<u8> = (0..TILE_PX * TILE_PX)
                    .flat_map(|i| {
                        let (x, y) = (i % TILE_PX, i / TILE_PX);
                        match (x / 9 + y / 40 * 29 + seed) % colours {
                            0 => [0; 4],
                            c => [
                                c as u8,
                                (c >> 8) as u8,
                                77,
                                if c % 5 == 0 { 128 } else { 255 },
                            ],
                        }
                    })
                    .collect();
                Some(Arc::from(texels))
            };
            let tiles = Mosaic {
                col0: 0,
                row0: 0,
                ncols: 3,
                nrows: 2,
                tiles: vec![tile(0), None, tile(5), None, tile(90), tile(200)],
            };
            let cols: Vec<i64> = (0..601).map(|px| (px as f64 * 1.27) as i64).collect();
            let rows: Vec<i64> = (-2..399)
                .map(|py| (py as f64 * 1.27).floor() as i64)
                .collect();
            MetaTileView {
                width: 601,
                height: rows.len() as u32,
                runs: tiles.column_runs(&cols),
                tiles,
                rows,
            }
        };
        for (colours, colour_type) in [(40, 3u8), (1000, 6)] {
            for background in [None, Some([0x33, 0x66, 0x99])] {
                for format in [
                    ImageFormat::Png,
                    ImageFormat::Jpeg { quality: 80 },
                    ImageFormat::Webp { quality: 100 },
                ] {
                    let whole = view(colours);
                    let (width, height) = (whole.width, whole.height);
                    let mut rgba = whole.into_rgba();
                    let want =
                        crate::encode_rgba(&mut rgba, width, height, format, background).unwrap();
                    let image = view(colours).encode(format, background).unwrap().image;
                    let encoded_as = match format {
                        ImageFormat::Png if colours == 40 => EncodedFormat::Png8,
                        ImageFormat::Png => EncodedFormat::PngRgba,
                        ImageFormat::Jpeg { .. } => EncodedFormat::Jpeg,
                        ImageFormat::Webp { .. } => EncodedFormat::Webp,
                    };
                    assert_eq!(image.format, encoded_as);
                    // The whole buffer reports the same steps as the view.
                    let mut rgba = view(colours).into_rgba();
                    let whole = crate::encode_image(
                        &mut rgba,
                        width,
                        height,
                        format,
                        background.into(),
                        None,
                    )
                    .unwrap();
                    assert_eq!(whole.format, encoded_as);
                    assert_eq!(whole.palette.is_some(), format == ImageFormat::Png);
                    assert_eq!(image.palette.is_some(), whole.palette.is_some());
                    let got = image.bytes;
                    assert!(got == want, "{colours} colours, {format:?}, {background:?}");
                    if format == ImageFormat::Png {
                        assert_eq!(got[25], colour_type, "the PNG's colour type");
                    }
                }
            }
        }
    }

    fn shared_prefix() -> TileKeyPrefix {
        TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        }
    }

    /// The view several requests share in the single-flight tests, drawn
    /// through `tile`.
    fn shared_view<F>(cache: &TilePixelCache, tile: F) -> Result<MetaTileStats, DataServerError>
    where
        F: Fn([f64; 4], u32, u32, &OutputCrs) -> Result<RasterTile, DataServerError>,
    {
        let out = assemble_metatiled(
            [20.0, 58.0, 30.0, 64.0],
            &OutputCrs::WebMercator,
            512,
            512,
            &shared_prefix(),
            &SolidRed,
            cache,
            tile,
        )?;
        let MetaTilePixels::Image { view, stats } = out else {
            panic!("expected an image");
        };
        assert_eq!(&view.into_rgba()[..4], [255, 0, 0, 255]);
        Ok(stats)
    }

    /// #512: requests for one uncached view render each of its tiles once
    /// between them, where each used to render them all.
    #[test]
    fn concurrent_views_render_each_missing_tile_once() {
        const REQUESTS: usize = 8;
        let cache = TilePixelCache::new(64);
        let calls = std::sync::Mutex::new(Vec::new());
        let start = std::sync::Barrier::new(REQUESTS);
        let stats: Vec<MetaTileStats> = std::thread::scope(|scope| {
            let requests: Vec<_> = (0..REQUESTS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        shared_view(&cache, |bbox, w, h, output| {
                            calls.lock().unwrap().push(bbox.map(f64::to_bits));
                            std::thread::sleep(Duration::from_millis(20));
                            solid_tile(bbox, w, h, output)
                        })
                        .unwrap()
                    })
                })
                .collect();
            requests.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let calls = calls.into_inner().unwrap();
        let distinct: std::collections::HashSet<_> = calls.iter().collect();
        let tiles = stats[0].tiles;
        assert!(tiles > 1);
        assert_eq!(calls.len(), distinct.len(), "a tile rendered twice");
        assert_eq!(calls.len(), tiles as usize);
        assert_eq!(stats.iter().map(|s| s.misses).sum::<u32>(), tiles);
        assert_eq!(cache.stats().1, u64::from(tiles));
        // The rest is waited for or found cached.
        assert!(stats.iter().all(|s| s.misses + s.shared <= s.tiles));
    }

    /// A tile another request is rendering is left for last (#512): the
    /// other tiles render meanwhile. A wait for it ends at the request
    /// deadline. The waiter then draws the tile rendered, or renders it when
    /// the other request failed.
    #[test]
    fn a_tile_in_flight_is_waited_for_last_until_the_deadline() {
        for owner_fails in [false, true] {
            assert_waits_for_the_owner(owner_fails);
        }
    }

    fn assert_waits_for_the_owner(owner_fails: bool) {
        let tiles = shared_view(&TilePixelCache::new(64), solid_tile)
            .unwrap()
            .tiles;
        let cache = TilePixelCache::new(64);
        let calls = AtomicU64::new(0);
        let count = |bbox, w, h, output: &OutputCrs| {
            calls.fetch_add(1, Ordering::Relaxed);
            solid_tile(bbox, w, h, output)
        };
        let (claimed, is_claimed) = std::sync::mpsc::channel::<()>();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            // Holds the first tile until told to finish.
            let owner = scope.spawn(|| {
                let (claimed, finished) = (claimed, finished);
                shared_view(&cache, |bbox, w, h, output| {
                    claimed.send(()).unwrap();
                    finished.recv().unwrap();
                    if owner_fails {
                        return Err(DataServerError::ResourceExhausted);
                    }
                    solid_tile(bbox, w, h, output)
                })
            });
            // Dropped on a panic below, which ends the owner's wait too.
            let finish = finish;
            is_claimed.recv().unwrap();

            let waiter = scope.spawn(|| shared_view(&cache, count));
            let limit = Instant::now() + Duration::from_secs(60);
            while cache.len() + 1 < tiles as usize {
                assert!(Instant::now() < limit, "the other tiles never rendered");
                std::thread::sleep(Duration::from_millis(1));
            }

            // Every other tile is cached: only the wait is left.
            let expired = {
                let deadline = Instant::now() + Duration::from_millis(200);
                let _deadline = ds_core::deadline::enter(Some(deadline));
                shared_view(&cache, |_, _, _, _| panic!("nothing left to render"))
            };
            assert!(matches!(expired, Err(DataServerError::DeadlineExceeded)));
            assert!(!waiter.is_finished());

            finish.send(()).unwrap();
            let owner = owner.join().unwrap();
            let stats = waiter.join().unwrap().unwrap();
            let own = if owner_fails {
                assert!(matches!(owner, Err(DataServerError::ResourceExhausted)));
                tiles
            } else {
                assert_eq!(owner.unwrap().misses, 1);
                tiles - 1
            };
            assert_eq!((stats.misses, stats.shared), (own, tiles - own));
            assert_eq!(calls.load(Ordering::Relaxed), u64::from(own));
        });
    }

    /// #993: an engine error (a deadline, a transient read) fails the
    /// render and caches nothing, so the retry renders the tiles. Only a tile
    /// the engine returned as all-nodata becomes the no-TTL empty marker.
    #[test]
    fn engine_error_caches_no_tile_and_retry_renders() {
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let bbox = [20.0, 58.0, 30.0, 64.0];
        type TileFn<'a> =
            &'a dyn Fn([f64; 4], u32, u32, &OutputCrs) -> Result<RasterTile, DataServerError>;
        let render = |tile: TileFn| {
            render_metatiled(
                bbox,
                &OutputCrs::WebMercator,
                512,
                512,
                &prefix,
                &SolidRed,
                ImageFormat::Png,
                None,
                &cache,
                tile,
            )
        };
        let failed = render(&|_, _, _, _| Err(DataServerError::DeadlineExceeded));
        assert!(matches!(failed, Err(DataServerError::DeadlineExceeded)));
        assert!(cache.is_empty(), "a failed tile must not be cached");
        let retry = render(&solid_tile).unwrap();
        assert!(
            matches!(retry, MetaTile::Image { .. }),
            "the retry renders data, not a cached empty frame"
        );
    }

    #[test]
    fn all_nodata_returns_empty() {
        let cache = TilePixelCache::new(16);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let empty_tile = |_b: [f64; 4], w: u32, h: u32, _output: &OutputCrs| {
            Ok(RasterTile {
                width: w,
                height: h,
                values: vec![None; (w * h) as usize].into(),
            })
        };
        let out = render_metatiled(
            [20.0, 58.0, 30.0, 64.0],
            &OutputCrs::WebMercator,
            256,
            256,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            empty_tile,
        )
        .unwrap();
        assert!(matches!(out, MetaTile::Empty { .. }));
    }

    /// The render-phase split (#147): engine time is the closure's own, the
    /// colorize of fresh tiles is apart from it, and a view served entirely
    /// from cached tiles reports neither.
    #[test]
    fn stats_split_engine_and_colorize_out_of_the_tile_loop() {
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let slow_tile = |b: [f64; 4], w: u32, h: u32, output: &OutputCrs| {
            std::thread::sleep(Duration::from_millis(2));
            solid_tile(b, w, h, output)
        };
        let render = || {
            let out = render_metatiled(
                [20.0, 58.0, 30.0, 64.0],
                &OutputCrs::WebMercator,
                512,
                512,
                &prefix,
                &SolidRed,
                ImageFormat::Png,
                None,
                &cache,
                slow_tile,
            );
            match out.unwrap() {
                MetaTile::Image { stats, .. } => stats,
                _ => panic!("expected an image"),
            }
        };
        let cold = render();
        assert!(cold.misses > 0);
        assert!(cold.engine >= Duration::from_millis(2) * cold.misses);
        assert!(cold.colorize > Duration::ZERO);
        assert!(cold.engine + cold.colorize <= cold.tile_loop);
        let cached = render();
        assert_eq!(cached.misses, 0);
        assert_eq!(
            (cached.engine, cached.colorize),
            (Duration::ZERO, Duration::ZERO)
        );
        assert!(cached.encode > Duration::ZERO);
    }

    #[test]
    fn tile_budget_scales_with_request_pixels() {
        // `4 · (W·H / 256²) + 64`, integer math pinned exactly.
        assert_eq!(tile_budget(10, 10), 64); // floor dominates tiny requests
        assert_eq!(tile_budget(1920, 1080), 188);
        assert_eq!(tile_budget(4503, 2255), 680); // observed prod retina client
        assert_eq!(tile_budget(8192, 8192), 4160);
    }

    #[test]
    fn aspect_mismatch_tile_count_falls_back() {
        let cache = TilePixelCache::new(16);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        // The pathology the budget guards (#491): a whole-world-wide bbox on a
        // tall, narrow image. The fine y-resolution snaps the ladder deep, so
        // the world-spanning x-axis needs ~46 columns → ~2100 tiles, while the
        // request's own pixels justify a budget of only 192. Must decline (and
        // count the decline) rather than render a tile grid orders of
        // magnitude larger than the viewport.
        let declined_before = budget_declines_total();
        let out = render_metatiled(
            [-179.0, -85.0, 179.0, 85.0],
            &OutputCrs::WebMercator,
            256,
            8192,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            solid_tile,
        )
        .unwrap();
        assert!(matches!(out, MetaTile::Fallback));
        assert!(budget_declines_total() > declined_before);
    }

    #[test]
    fn retina_viewport_above_old_cap_still_metatiles() {
        let cache = TilePixelCache::new(256);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        // Regression pin for #491: a square-pixel 4K-retina viewport whose
        // requested resolution sits just above a ladder step, so the half-
        // octave snap inflates the cover past the old fixed cap of 256 tiles.
        // It must meta-tile (cacheable) instead of falling back to an uncached
        // direct render. Build the bbox in Mercator metres around southern
        // Finland at 1.38× a ladder resolution, square pixels on both axes.
        let (width, height) = (3840u32, 2160u32);
        let res = Grid::WebMercator.level_res(12) * 1.38; // snaps to level 12, ~1.38×/axis inflation
        let (cx, cy) = (2_700_000.0, 8_500_000.0);
        let half_w = width as f64 * res / 2.0;
        let half_h = height as f64 * res / 2.0;
        let bbox = [
            x_to_lon(cx - half_w),
            y_to_lat(cy - half_h),
            x_to_lon(cx + half_w),
            y_to_lat(cy + half_h),
        ];
        let out = render_metatiled(
            bbox,
            &OutputCrs::WebMercator,
            width,
            height,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            solid_tile,
        )
        .unwrap();
        match out {
            MetaTile::Image { stats, .. } => {
                assert!(
                    stats.tiles as usize > 256,
                    "cover ({} tiles) should exceed the old fixed cap for this pin to bite",
                    stats.tiles
                );
                assert!(
                    (stats.tiles as usize) <= tile_budget(width, height),
                    "cover ({} tiles) must fit the pixel-proportional budget ({})",
                    stats.tiles,
                    tile_budget(width, height)
                );
            }
            _ => panic!("expected MetaTile::Image, got Fallback/Empty"),
        }
    }

    #[test]
    fn extreme_resolution_declines_to_fallback() {
        // A resolution finer than the deepest ladder step (~9 mm/px) would force
        // upscaling; snap_level must signal it and render_metatiled must decline
        // to Fallback rather than clamp + upscale.
        assert!(
            Grid::WebMercator.snap_level(0.001) > MAX_LEVEL,
            "1 mm/px is finer than the ladder"
        );
        assert_eq!(
            Grid::WebMercator.snap_level(Z0_RES / 2f64.powi(20)),
            40,
            "in-range still snaps"
        );
        let cache = TilePixelCache::new(16);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        // ~1 µm/px viewport (tiny bbox, large image).
        let out = render_metatiled(
            [24.9400, 60.1700, 24.9401, 60.1701],
            &OutputCrs::WebMercator,
            2048,
            2048,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            solid_tile,
        )
        .unwrap();
        assert!(matches!(out, MetaTile::Fallback));
    }

    /// Linearly encode one Web Mercator metre coordinate into the red channel,
    /// over `[lo, hi]`, so a decoded pixel's red reveals which ground coordinate
    /// it was assembled from. Always opaque.
    struct AxisEncode {
        lo: f64,
        hi: f64,
    }
    impl ColorMap for AxisEncode {
        fn color(&self, value: Option<f64>) -> [u8; 4] {
            match value {
                Some(v) => {
                    let r = ((v - self.lo) / (self.hi - self.lo) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    [r, 0, 0, 255]
                }
                None => [0, 0, 0, 0],
            }
        }
    }

    /// Decode the RGBA pixels of a PNG produced by [`render_metatiled`].
    ///
    /// `encode_png` auto-selects an 8-bit indexed-palette encoding for
    /// buffers with ≤256 distinct colours (the common colormap case) and
    /// falls back to 32-bit RGBA otherwise. Either branch must round-trip
    /// to the same per-pixel RGBA — handle both colour types here so the
    /// fidelity tests below don't constrain which branch ran.
    fn decode_rgba(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().unwrap();
        let info_meta = reader.info().clone();
        let mut buf = vec![
            0u8;
            reader
                .output_buffer_size()
                .expect("png buffer size overflow")
        ];
        let frame = reader.next_frame(&mut buf).unwrap();
        let w = frame.width;
        let h = frame.height;
        let used = &buf[..frame.buffer_size()];
        match frame.color_type {
            png::ColorType::Rgba => (w, h, used.to_vec()),
            png::ColorType::Indexed => {
                // `.expect` keeps a malformed indexed PNG (PLTE missing)
                // legible rather than panicking with an opaque OOB index on
                // the next line. Our encoder always writes a PLTE.
                let plte = info_meta
                    .palette
                    .as_deref()
                    .expect("indexed PNG must carry a PLTE chunk");
                let trns = info_meta.trns.as_deref().unwrap_or(&[]);
                let mut out = Vec::with_capacity((w * h * 4) as usize);
                for &idx in used {
                    let p = idx as usize;
                    let r = plte[p * 3];
                    let g = plte[p * 3 + 1];
                    let b = plte[p * 3 + 2];
                    let a = if p < trns.len() { trns[p] } else { 255 };
                    out.extend_from_slice(&[r, g, b, a]);
                }
                (w, h, out)
            }
            other => panic!("unexpected decoded PNG colour type: {other:?}"),
        }
    }

    /// `background` is an encode-time composite: an opaque view paints nodata
    /// with the background, and the transparent view of the same area is then
    /// served from the very same cached RGBA tiles (no second engine call).
    #[test]
    fn background_composites_at_encode_and_shares_cached_tiles() {
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        // Data in the left half of every tile, nodata in the right half.
        let calls = AtomicU64::new(0);
        let half_tile = |_b: [f64; 4], w: u32, h: u32, _: &OutputCrs| {
            calls.fetch_add(1, Ordering::Relaxed);
            let values = (0..w * h)
                .map(|i| (i % w < w / 2).then_some(1.0))
                .collect::<Vec<_>>();
            Ok(RasterTile {
                width: w,
                height: h,
                values: values.into(),
            })
        };
        let bg = [0x33, 0x66, 0x99];
        let bbox = [20.0, 58.0, 30.0, 64.0];
        let render = |background| match render_metatiled(
            bbox,
            &OutputCrs::WebMercator,
            256,
            256,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            background,
            &cache,
            half_tile,
        )
        .unwrap()
        {
            MetaTile::Image { bytes, .. } => decode_rgba(&bytes).2,
            _ => panic!("expected an image"),
        };

        let opaque = render(Some(bg));
        let first_calls = calls.load(Ordering::Relaxed);
        assert!(first_calls > 0);
        let pixels = opaque.as_chunks::<4>().0;
        assert!(pixels.iter().all(|p| p[3] == 255), "opaque output");
        assert!(
            pixels.contains(&[0x33, 0x66, 0x99, 255]),
            "nodata → background"
        );
        assert!(pixels.contains(&[255, 0, 0, 255]), "data keeps its colour");

        let transparent = render(None);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            first_calls,
            "the transparent view reuses the cached RGBA tiles"
        );
        assert!(
            transparent.as_chunks::<4>().0.contains(&[0, 0, 0, 0]),
            "without a background nodata stays transparent"
        );
    }

    /// The strongest fidelity guard: assemble a field whose value at every pixel
    /// is that pixel's own Web Mercator X (longitude axis), encoded into red.
    /// The decoded output's red at pixel `px` must match the colormap of that
    /// output pixel's *own* mercator-X — i.e. the assembly places data at the
    /// geographically correct location. A column shift, transpose, or wrong-tile
    /// bug moves the gradient and fails the check. A separate run does the same
    /// for the Y (latitude) axis to catch row shifts / vertical flips.
    #[test]
    fn assembled_pixels_track_geography() {
        let bbox = [10.0, 55.0, 30.0, 65.0];
        let (w, h) = (400u32, 300u32);
        let west_m = lon_to_x(bbox[0]);
        let east_m = lon_to_x(bbox[2]);
        let north_m = lat_to_y(bbox[3]);
        let south_m = lat_to_y(bbox[1]);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };

        // --- X axis: value = mercator-X, constant down each column. ---
        let x_render = |b: [f64; 4], tw: u32, th: u32, _output: &OutputCrs| {
            let tw_west = lon_to_x(b[0]);
            let tw_east = lon_to_x(b[2]);
            let mut values = Vec::with_capacity((tw * th) as usize);
            for _row in 0..th {
                for i in 0..tw {
                    values.push(Some(
                        tw_west + (i as f64 + 0.5) / tw as f64 * (tw_east - tw_west),
                    ));
                }
            }
            Ok(RasterTile {
                width: tw,
                height: th,
                values: values.into(),
            })
        };
        let cmap = AxisEncode {
            lo: west_m,
            hi: east_m,
        };
        let cache = TilePixelCache::new(64);
        let out = render_metatiled(
            bbox,
            &OutputCrs::WebMercator,
            w,
            h,
            &prefix,
            &cmap,
            ImageFormat::Png,
            None,
            &cache,
            x_render,
        )
        .unwrap();
        let bytes = match out {
            MetaTile::Image { bytes, .. } => bytes,
            _ => panic!("expected image"),
        };
        let (dw, dh, rgba) = decode_rgba(&bytes);
        assert_eq!((dw, dh), (w, h));
        let mut max_diff = 0i32;
        // Skip a 2px border: bilinear neighbours there can fall in uncovered tiles.
        for py in 2..h - 2 {
            for px in 2..w - 2 {
                let x_m = west_m + (px as f64 + 0.5) / w as f64 * (east_m - west_m);
                let expected = cmap.color(Some(x_m))[0] as i32;
                let got = rgba[((py * w + px) * 4) as usize] as i32;
                max_diff = max_diff.max((expected - got).abs());
            }
        }
        assert!(
            max_diff <= 3,
            "X gradient mismatch: max diff {max_diff} (geometry/shift bug?)"
        );

        // --- Y axis: value = mercator-Y, constant across each row. ---
        let y_render = |b: [f64; 4], tw: u32, th: u32, _output: &OutputCrs| {
            let tn = lat_to_y(b[3]);
            let ts = lat_to_y(b[1]);
            let mut values = Vec::with_capacity((tw * th) as usize);
            for row in 0..th {
                let y_m = tn - (row as f64 + 0.5) / th as f64 * (tn - ts);
                for _i in 0..tw {
                    values.push(Some(y_m));
                }
            }
            Ok(RasterTile {
                width: tw,
                height: th,
                values: values.into(),
            })
        };
        let cmap_y = AxisEncode {
            lo: south_m,
            hi: north_m,
        };
        let cache_y = TilePixelCache::new(64);
        let out_y = render_metatiled(
            bbox,
            &OutputCrs::WebMercator,
            w,
            h,
            &prefix,
            &cmap_y,
            ImageFormat::Png,
            None,
            &cache_y,
            y_render,
        )
        .unwrap();
        let bytes_y = match out_y {
            MetaTile::Image { bytes, .. } => bytes,
            _ => panic!("expected image"),
        };
        let (_, _, rgba_y) = decode_rgba(&bytes_y);
        let mut max_diff_y = 0i32;
        for py in 2..h - 2 {
            let y_m = north_m - (py as f64 + 0.5) / h as f64 * (north_m - south_m);
            let expected = cmap_y.color(Some(y_m))[0] as i32;
            for px in 2..w - 2 {
                let got = rgba_y[((py * w + px) * 4) as usize] as i32;
                max_diff_y = max_diff_y.max((expected - got).abs());
            }
        }
        assert!(
            max_diff_y <= 3,
            "Y gradient mismatch: max diff {max_diff_y} (row shift / vertical flip?)"
        );
    }

    #[test]
    fn meta_and_direct_paths_agree_at_extreme_latitude() {
        // The cross-path regression guard for #452: a zoomed-out EPSG:3857 GetMap
        // whose bbox runs past the ±85° web-mercator limit must place data at the
        // same latitude via the meta-tile path as via the direct single-shot
        // render. The closure paints a horizontal data stripe at lat 55..70
        // (Mercator-spaced like a real tile); the meta-tile band must read at
        // ~55..70 AND match the direct band. The pre-fix clamp of the viewport
        // bounds to ±85° shrank the assembled vertical span, displacing the
        // meta-tile stripe ~10° north of where the direct render puts it.
        fn stripe_tile(
            b: [f64; 4],
            w: u32,
            h: u32,
            _: &OutputCrs,
        ) -> Result<RasterTile, DataServerError> {
            let (my_n, my_s) = (lat_to_y(b[3]), lat_to_y(b[1]));
            let mut values = vec![None; (w * h) as usize];
            for row in 0..h {
                let fy = (row as f64 + 0.5) / h as f64;
                let lat = y_to_lat(my_n - fy * (my_n - my_s));
                if (55.0..=70.0).contains(&lat) {
                    for col in 0..w {
                        values[(row * w + col) as usize] = Some(1.0);
                    }
                }
            }
            Ok(RasterTile {
                width: w,
                height: h,
                values: values.into(),
            })
        }
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "d".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let bbox = [-150.0, -30.0, 150.0, 87.0]; // north well past the 85° limit
        let (w, h) = (400u32, 400u32);
        let bytes = match render_metatiled(
            bbox,
            &OutputCrs::WebMercator,
            w,
            h,
            &prefix,
            &SolidRed,
            ImageFormat::Png,
            None,
            &cache,
            stripe_tile,
        )
        .unwrap()
        {
            MetaTile::Image { bytes, .. } => bytes,
            other => panic!(
                "expected an image (got Empty/Fallback): {}",
                matches!(other, MetaTile::Fallback)
            ),
        };
        // Expand indexed+tRNS → RGBA and find the opaque-pixel latitude band, read
        // back the way the client does: over the FULL request bbox in Mercator.
        let mut dec = png::Decoder::new(std::io::Cursor::new(&bytes));
        dec.set_transformations(png::Transformations::EXPAND);
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![
            0u8;
            reader
                .output_buffer_size()
                .expect("png buffer size overflow")
        ];
        let info = reader.next_frame(&mut buf).unwrap();
        let ch = info.color_type.samples();
        let (my_n, my_s) = (lat_to_y(bbox[3]), lat_to_y(bbox[1]));
        let (mut lat_lo, mut lat_hi) = (f64::MAX, f64::MIN);
        for row in 0..h {
            let lat = y_to_lat(my_n - (row as f64 + 0.5) / h as f64 * (my_n - my_s));
            for col in 0..w {
                let a = if ch >= 4 {
                    buf[((row * w + col) as usize) * ch + 3]
                } else {
                    255
                };
                if a > 20 {
                    lat_lo = lat_lo.min(lat);
                    lat_hi = lat_hi.max(lat);
                }
            }
        }
        // Band must read at ~55..70, not displaced north. Outer bounds allow a
        // little tile-granularity spread; inner bounds prove the stripe is there.
        assert!(
            lat_hi <= 72.0 && lat_lo >= 53.0,
            "data band lat[{lat_lo:.1},{lat_hi:.1}] displaced from ~55..70"
        );
        assert!(
            lat_hi >= 68.0 && lat_lo <= 57.0,
            "data band lat[{lat_lo:.1},{lat_hi:.1}] missing or too narrow"
        );

        // Cross-path check: render the SAME bbox single-shot (the direct path a
        // raster engine / WMS-direct fallback takes) and confirm the meta-tile
        // path placed the stripe at the same latitudes. Before #452 the meta band
        // sat ~10° north of this direct band; they now share `web_mercator` and
        // must agree to within a tile-granularity slop.
        let direct = stripe_tile(bbox, w, h, &OutputCrs::WebMercator).unwrap();
        let (mut d_lo, mut d_hi) = (f64::MAX, f64::MIN);
        for row in 0..h {
            let lat = y_to_lat(my_n - (row as f64 + 0.5) / h as f64 * (my_n - my_s));
            // The stripe is full-width, so column 0 represents the whole row.
            if direct.values.value_at((row * w) as usize).is_some() {
                d_lo = d_lo.min(lat);
                d_hi = d_hi.max(lat);
            }
        }
        assert!(
            (lat_lo - d_lo).abs() < 1.5 && (lat_hi - d_hi).abs() < 1.5,
            "meta band lat[{lat_lo:.1},{lat_hi:.1}] disagrees with direct band \
             lat[{d_lo:.1},{d_hi:.1}]"
        );
    }

    /// A value to 24 bits of colour, so two pixels differ wherever the
    /// values they were assembled from do.
    struct Exact;
    impl ColorMap for Exact {
        fn color(&self, value: Option<f64>) -> [u8; 4] {
            match value {
                Some(v) => {
                    let [_, r, g, b] = (((v + 180.0) * 40_000.0).round() as u32).to_be_bytes();
                    [r, g, b, 255]
                }
                None => [0, 0, 0, 0],
            }
        }
    }

    /// A view a whole turn of longitude away, a world copy, assembles the
    /// pixels of the view in place (#1189): on an odd ladder level, whose
    /// turn is not a whole number of tiles, on an even one, and across
    /// ±180°, a turn and two turns east and west. Each tile pixel is the
    /// longitude of its centre in the world in place, as engines draw every
    /// copy alike, so pixels differ exactly where the texels assembled lie
    /// at different places. The copy's tiles are the view's a turn away.
    /// With the grid of the world in place continued to the copy, the odd
    /// level's copy differed in every pixel: a turn there is 5792.619
    /// texels, and the copy's texels lay 0.619 of one off the view's.
    #[test]
    fn a_world_copy_assembles_the_pixels_of_the_view_in_place() {
        let prefix = TileKeyPrefix {
            layer: "l".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let requested = std::sync::Mutex::new(Vec::new());
        let render = |b: [f64; 4], w: u32, h: u32, _: &OutputCrs| {
            requested.lock().unwrap().push(b);
            let values = (0..h)
                .flat_map(|_| {
                    (0..w).map(move |i| {
                        let lon = b[0] + (f64::from(i) + 0.5) / f64::from(w) * (b[2] - b[0]);
                        Some((lon + 180.0).rem_euclid(360.0) - 180.0)
                    })
                })
                .collect::<Vec<_>>();
            Ok(RasterTile {
                width: w,
                height: h,
                values: values.into(),
            })
        };
        let size = 512;
        let assemble = |[x0, y0, x1, y1]: [f64; 4], turns: f64| {
            requested.lock().unwrap().clear();
            let bbox = [
                x_to_lon(x0 + turns * TURN),
                y_to_lat(y0),
                x_to_lon(x1 + turns * TURN),
                y_to_lat(y1),
            ];
            let cache = TilePixelCache::new(64);
            let pixels = assemble_metatiled(
                bbox,
                &OutputCrs::WebMercator,
                size,
                size,
                &prefix,
                &Exact,
                &cache,
                render,
            )
            .unwrap();
            let MetaTilePixels::Image { view, .. } = pixels else {
                panic!("{bbox:?}: no image");
            };
            (
                view.into_rgba(),
                std::mem::take(&mut *requested.lock().unwrap()),
            )
        };
        let zoom_5 = 512.0 * Z0_RES / 32.0;
        for (case, view, level) in [
            ("odd level", [0.0, 7.0e6, 4.0e6, 11.0e6], 9),
            (
                "even level",
                [1.0e5, 7.0e6, 1.0e5 + zoom_5, 7.0e6 + zoom_5],
                10,
            ),
            ("across ±180°", [18.0e6, -3.0e6, 22.0e6, 1.0e6], 9),
        ] {
            let res = (view[2] - view[0]) / f64::from(size);
            assert_eq!(Grid::WebMercator.snap_level(res), level, "{case}");
            let (in_place, tiles) = assemble(view, 0.0);
            assert!(!tiles.is_empty(), "{case}");
            if case == "across ±180°" {
                // One grid within the view, continued past 180°.
                assert!(tiles.iter().any(|t| t[0] < 180.0 && t[2] > 180.0), "{case}");
            }
            for turns in [1.0, -1.0, 2.0, -2.0] {
                let (copy, copy_tiles) = assemble(view, turns);
                let differ = in_place
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(copy.as_chunks::<4>().0)
                    .filter(|(a, b)| a != b)
                    .count();
                assert_eq!(differ, 0, "{case}, {turns} turns: pixels differ");
                assert_eq!(copy_tiles.len(), tiles.len(), "{case}, {turns} turns");
                for (a, b) in tiles.iter().zip(&copy_tiles) {
                    let shift = 360.0 * turns;
                    assert!(
                        (b[0] - a[0] - shift).abs() < 1e-9
                            && (b[2] - a[2] - shift).abs() < 1e-9
                            && (b[1], b[3]) == (a[1], a[3]),
                        "{case}, {turns} turns: tile {b:?} is not {a:?} a turn away"
                    );
                }
            }
        }
    }

    fn projected_prefix() -> TileKeyPrefix {
        TileKeyPrefix {
            layer: "projected".into(),
            parameter: None,
            style: "default".into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        }
    }

    fn projected_field(
        b: [f64; 4],
        w: u32,
        h: u32,
        output: &OutputCrs,
    ) -> Result<RasterTile, DataServerError> {
        let OutputCrs::Projected {
            crs,
            bbox: [left, bottom, right, top],
        } = output
        else {
            panic!("projected tile must retain its CRS");
        };
        // Source-read bounds must be the tile's envelope, not the viewport's.
        assert_eq!(Some(b), wgs84_envelope(crs, [*left, *bottom, *right, *top]));
        let values = (0..h)
            .flat_map(|row| {
                (0..w).map(move |col| {
                    let x = left + (col as f64 + 0.5) * (right - left) / w as f64;
                    let y = top - (row as f64 + 0.5) * (top - bottom) / h as f64;
                    let ix = (x / 500.0).floor() as i64;
                    let iy = (y / 500.0).floor() as i64;
                    ((ix + iy).rem_euclid(11) != 0)
                        .then_some((ix.rem_euclid(7) * 32 + iy.rem_euclid(5) * 3) as f64)
                })
            })
            .collect::<Vec<_>>();
        Ok(RasterTile {
            width: w,
            height: h,
            values: values.into(),
        })
    }

    #[test]
    fn projected_pixels_match_direct_across_tile_edges_and_negative_indices() {
        // Non-square viewports cross multiple tile seams and have negative
        // row indices; the TM viewport also crosses column zero. Both axes
        // and nodata are encoded into the field so flips/seams are visible.
        for (code, left, bottom) in [
            ("EPSG:3067", -64_000.0, 6_500_000.0),
            ("EPSG:3035", 4_000_000.0, 3_000_000.0),
        ] {
            let crs = projected_output_crs(code).unwrap();
            let cache = TilePixelCache::new(32);
            let cmap = AxisEncode { lo: 0.0, hi: 255.0 };
            let (w, h) = (513, 337);
            for shift in [0.0, 125.0, 16_000.0] {
                let bbox = [
                    left + shift,
                    bottom + shift,
                    left + shift + w as f64 * 500.0,
                    bottom + shift + h as f64 * 500.0,
                ];
                let envelope = wgs84_envelope(&crs, bbox).unwrap();
                let output = OutputCrs::Projected {
                    crs: crs.clone(),
                    bbox,
                };
                let result = render_metatiled(
                    envelope,
                    &output,
                    w,
                    h,
                    &projected_prefix(),
                    &cmap,
                    ImageFormat::Png,
                    None,
                    &cache,
                    projected_field,
                )
                .unwrap();
                let MetaTile::Image { bytes, .. } = result else {
                    panic!("expected projected tiles")
                };
                let direct = projected_field(envelope, w, h, &output).unwrap();
                assert_eq!(
                    decode_rgba(&bytes).2,
                    colorize(&direct, &cmap),
                    "{code}, shift {shift}"
                );
            }
            assert!(cache.stats().0 > 0, "pans reuse tiles for {code}");
        }
    }

    #[test]
    fn projected_grids_and_every_product_selector_isolate_cached_tiles() {
        let cache = TilePixelCache::new(32);
        let bbox = [512_000.0, 6_528_000.0, 640_000.0, 6_656_000.0];
        for code in ["EPSG:3067", "EPSG:3035"] {
            let crs = projected_output_crs(code).unwrap();
            let envelope = wgs84_envelope(&crs, bbox).unwrap();
            let output = OutputCrs::Projected { crs, bbox };
            let base = projected_prefix();
            let mut prefixes = vec![base.clone(); 7];
            prefixes[1].parameter = Some("other".into());
            prefixes[2].style = "other".into();
            prefixes[3].time = Some("2026-01-01T00:00:00Z".parse().unwrap());
            prefixes[4].z = Some(10);
            prefixes[5].reference_time = Some("2026-01-01T00:00:00Z".parse().unwrap());
            prefixes[6].content_version = 1;
            for prefix in prefixes {
                for expected_misses in [1, 0] {
                    let result = render_metatiled(
                        envelope,
                        &output,
                        256,
                        256,
                        &prefix,
                        &SolidRed,
                        ImageFormat::Png,
                        None,
                        &cache,
                        solid_tile,
                    )
                    .unwrap();
                    let MetaTile::Image { stats, .. } = result else {
                        panic!("expected image")
                    };
                    assert_eq!(stats.tiles, 1);
                    assert_eq!(stats.misses, expected_misses, "{code}, {prefix:?}");
                }
            }
        }
    }

    #[test]
    fn projected_ladders_bound_sampling_and_decline_pathological_requests() {
        for grid in [Grid::Epsg3067, Grid::Epsg3035] {
            for res in [1000.0, 500.0, 250.0] {
                assert_eq!(grid.level_res(grid.snap_level(res)), res);
            }
            for res in [730.0, 310.0, 123.0] {
                let actual = grid.level_res(grid.snap_level(res));
                assert!(actual <= res && actual >= res / std::f64::consts::SQRT_2);
            }
        }
        let cache = TilePixelCache::new(16);
        for code in ["EPSG:3067", "EPSG:3035"] {
            for bbox in [
                [0.0, 0.0, 1e9, 1.0],     // extreme aspect exceeds tile budget
                [0.0, 0.0, 0.001, 0.001], // past finest ladder step
                [0.0, 0.0, f64::INFINITY, 10.0],
                [0.0, 0.0, 0.0, 10.0],
                [-1e100, -1e100, 1e100, 1e100], // index overflow
            ] {
                let output = OutputCrs::Projected {
                    crs: projected_output_crs(code).unwrap(),
                    bbox,
                };
                let result = render_metatiled(
                    [10.0, 50.0, 20.0, 60.0],
                    &output,
                    256,
                    256,
                    &projected_prefix(),
                    &SolidRed,
                    ImageFormat::Png,
                    None,
                    &cache,
                    |_, _, _, _| panic!("declined requests must not render tiles"),
                )
                .unwrap();
                assert!(matches!(result, MetaTile::Fallback), "{code}, {bbox:?}");
            }
        }
        assert_eq!(cache.stats(), (0, 0));
    }

    /// Zoomed-out EPSG:3067 views have covering tiles past the pole or the
    /// area's east edge, where no pixel has a place (#1113, #1130).
    /// They are all-nodata tiles, never read, and the view stays meta-tiled
    /// instead of falling back to an uncached direct render.
    #[test]
    fn projected_tiles_wholly_outside_the_area_are_empty_without_a_read() {
        let crs = projected_output_crs("EPSG:3067").unwrap();
        for (bbox, width, height) in [
            ([7.0e6, 5.0e6, 1.2e7, 9.5e6], 1000, 900),
            ([-1.0e6, 6.0e6, 2.0e6, 1.05e7], 1000, 1500),
        ] {
            let cache = TilePixelCache::new(64);
            let read = std::sync::Mutex::new(Vec::new());
            let output = OutputCrs::Projected {
                crs: crs.clone(),
                bbox,
            };
            let result = render_metatiled(
                wgs84_envelope(&crs, bbox).unwrap(),
                &output,
                width,
                height,
                &projected_prefix(),
                &SolidRed,
                ImageFormat::Png,
                None,
                &cache,
                |b, w, h, tile: &OutputCrs| {
                    let OutputCrs::Projected { bbox, .. } = tile else {
                        panic!("projected tile must retain its CRS");
                    };
                    read.lock().unwrap().push(*bbox);
                    solid_tile(b, w, h, tile)
                },
            )
            .unwrap();
            let MetaTile::Image { stats, .. } = result else {
                panic!("{bbox:?}: expected meta-tiles");
            };
            let read = read.into_inner().unwrap();
            assert!(
                read.iter().all(|t| !outside_projection_domain(&crs, *t)),
                "{bbox:?}: a tile wholly outside was read"
            );
            let skipped = stats.tiles as usize - read.len();
            assert!(
                skipped >= 2,
                "{bbox:?}: {skipped} of {} tiles skipped",
                stats.tiles
            );
            assert_eq!(stats.misses, stats.tiles, "{bbox:?}");
        }
    }

    /// A composite layer's meta-tiles hold the composed RGBA: the view shows
    /// the channel intensities, a second view reuses every tile, and a band
    /// with no data leaves the view empty.
    #[test]
    fn composite_meta_tiles_cache_the_composed_pixels() {
        use crate::{ChannelSource, ChannelSpec};
        let channel = |source, min, max| ChannelSpec {
            source,
            min,
            max,
            gamma: 1.0,
        };
        // Red 1 over 0..2 = 128; green 2 over 0..2 = 255; blue 2 - 1 over
        // 0..4 = 63.75, rounded to 64.
        let spec = CompositeSpec {
            name: "rgb".into(),
            title: "RGB".into(),
            parameters: vec!["a".into(), "b".into()],
            channels: [
                channel(ChannelSource::Plane(0), 0.0, 2.0),
                channel(ChannelSource::Plane(1), 0.0, 2.0),
                channel(ChannelSource::Difference(1, 0), 0.0, 4.0),
            ],
        };
        let planes = |b: Option<f64>| {
            move |_: [f64; 4], w: u32, h: u32, _: &OutputCrs| {
                let plane = |v: Option<f64>| RasterTile {
                    width: w,
                    height: h,
                    values: vec![v; (w * h) as usize].into(),
                };
                Ok(vec![plane(Some(1.0)), plane(b)])
            }
        };
        let cache = TilePixelCache::new(64);
        let prefix = TileKeyPrefix {
            layer: "sat/rgb".into(),
            parameter: Some("rgb".into()),
            style: crate::COMPOSITE_STYLE.into(),
            time: None,
            z: None,
            reference_time: None,
            content_version: 0,
        };
        let bbox = [20.0, 58.0, 30.0, 64.0];
        let render = |prefix: &TileKeyPrefix, b: Option<f64>| {
            render_metatiled_composite(
                bbox,
                &OutputCrs::WebMercator,
                128,
                128,
                prefix,
                &spec,
                ImageFormat::Png,
                None,
                &cache,
                planes(b),
            )
            .unwrap()
        };
        let MetaTile::Image { bytes, stats } = render(&prefix, Some(2.0)) else {
            panic!("expected an image");
        };
        assert!(stats.misses > 0);
        let (w, h, rgba) = decode_rgba(&bytes);
        let centre = (((h / 2) * w + w / 2) * 4) as usize;
        assert_eq!(rgba[centre..centre + 4], [128, 255, 64, 255]);

        let MetaTile::Image {
            bytes: again,
            stats,
        } = render(&prefix, Some(2.0))
        else {
            panic!("expected an image");
        };
        assert_eq!(stats.misses, 0, "every composed tile is cached");
        assert_eq!(again, bytes);

        // Another timestep keys its own tiles; a band without data there
        // blanks the composite, cached as nodata markers.
        let later = TileKeyPrefix {
            time: Some(chrono::DateTime::UNIX_EPOCH),
            ..prefix.clone()
        };
        assert!(matches!(render(&later, None), MetaTile::Empty { .. }));
        assert!(matches!(render(&later, Some(2.0)), MetaTile::Empty { .. }));
    }
}
