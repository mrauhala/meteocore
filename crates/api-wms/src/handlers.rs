use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use axum::extract::{FromRef, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;

use chrono::{DateTime, Utc};
use ds_core::config::CollectionConfig;
use ds_core::edr_engine::EdrEngine;
use ds_core::error::{DataServerError, ErrorClass};
use ds_core::map_engine::{MapEngine, OutputCrs};
use ds_executor::{
    RenderOutcome, RenderPhase, RenderPhases, RenderTiming, RenderedImage, ViewTiles,
};
use ds_render::{
    CacheKey, CachedRendered, ColorMap, CompositeSpec, ImageFormat, RenderedCache, StyleInfo,
};

use crate::error::WmsError;
use crate::params::{GetMapParams, WmsQuery, WmsRequestType};

/// Log a phase breakdown for any GetMap render at or above this wall-clock time,
/// so production tells us where a slow render's time actually goes (queue wait
/// vs tile render vs assemble vs encode). Diagnostic for the cold-render tail.
const SLOW_RENDER_LOG_MS: u64 = 400;

/// Which path a GetMap layer's render took, for the slow-render diagnostic
/// log. Keeps the four cases distinct (a meta render, an all-nodata meta
/// render, a meta render that *fell back* to direct, and a genuine non-meta
/// render) rather than conflating the last three under one "direct" label.
enum RenderPath {
    /// Web Mercator meta-tiling, with per-phase stats. Its `palette` and
    /// `encode` are 0 and its `assemble` only the mapping of its axes: its
    /// pixels are copied out and encoded with the others' ([`MapRender`]).
    Meta(ds_render::MetaTileStats),
    /// Meta-tiling path, every covered pixel nodata — carries the tile-loop
    /// timing (assemble/encode skipped).
    MetaEmpty(ds_render::MetaTileStats),
    /// Meta-tiling declined (degenerate bbox / over tile budget / extreme
    /// zoom) → direct, with its engine and colorize phases.
    Fallback(RenderPhases),
    /// Genuine non-meta path (non-3857 CRS, or meta cache disabled).
    Direct(RenderPhases),
}

impl RenderPath {
    /// The render-latency outcome (#466): a meta-tiled view whose covering
    /// tiles were all cached only assembled and encoded; every other path
    /// read the engine, or waited for a request that did (#512).
    fn outcome(&self) -> RenderOutcome {
        match self {
            RenderPath::Meta(stats) | RenderPath::MetaEmpty(stats)
                if stats.misses == 0 && stats.shared == 0 =>
            {
                RenderOutcome::Assembled
            }
            _ => RenderOutcome::Cold,
        }
    }

    /// The layer's render phases (#147), from the same measurements the
    /// slow-render log reads. A meta-tiled view's `engine` and `colorize` are
    /// its uncached tiles' engine reads and colourising. Phases a path
    /// skipped stay unset.
    fn phases(&self) -> RenderPhases {
        match self {
            RenderPath::Meta(stats) | RenderPath::MetaEmpty(stats) => {
                let mut phases = RenderPhases::default();
                if stats.misses > 0 {
                    phases.add(RenderPhase::Engine, stats.engine);
                }
                if !stats.colorize.is_zero() {
                    phases.add(RenderPhase::Colorize, stats.colorize);
                }
                // An all-nodata view skips assembly.
                if matches!(self, RenderPath::Meta(_)) {
                    phases.add(RenderPhase::Assemble, stats.assemble);
                }
                phases.add_view_tiles(ViewTiles {
                    cached: stats.tiles - stats.misses,
                    colorized: stats.colorized,
                    empty: stats.misses - stats.colorized,
                });
                phases
            }
            RenderPath::Fallback(phases) | RenderPath::Direct(phases) => *phases,
        }
    }
}

/// How a GetMap's layers rendered, bottom first, and what drawing them into
/// one image and encoding it took: the render's outcome and phases, and the
/// slow-render log's fields.
#[derive(Default)]
struct MapRender {
    /// One path per layer drawn. Empty for a view wholly outside its CRS,
    /// which no layer is asked for.
    layers: Vec<RenderPath>,
    /// Copying meta-tiled layers' pixels into the image, and drawing layers
    /// over the ones below them.
    assemble: Duration,
    /// The encoded image, its palette scan and its encode; empty for an
    /// all-nodata view, which encodes nothing.
    output: RenderPhases,
}

impl MapRender {
    /// The render-latency outcome (#466): `Assembled` when every layer was
    /// assembled from cached meta-tiles, else `Cold`.
    fn outcome(&self) -> RenderOutcome {
        let assembled = !self.layers.is_empty()
            && self
                .layers
                .iter()
                .all(|path| path.outcome() == RenderOutcome::Assembled);
        if assembled {
            RenderOutcome::Assembled
        } else {
            RenderOutcome::Cold
        }
    }

    /// The render's phases (#147): its layers' phases and meta-tiles
    /// summed, making one image of them as `assemble`, and the one image's
    /// `palette` and `encode`.
    fn phases(&self) -> RenderPhases {
        let mut phases = self.output;
        for path in &self.layers {
            let layer = path.phases();
            for (phase, elapsed) in layer.iter() {
                phases.add(phase, elapsed);
            }
            if let Some(tiles) = layer.view_tiles {
                phases.add_view_tiles(tiles);
            }
        }
        if !self.assemble.is_zero() {
            phases.add(RenderPhase::Assemble, self.assemble);
        }
        phases
    }
}

/// How a GetMap turns engine output into pixels.
#[derive(Clone)]
pub(crate) enum Paint {
    /// One parameter through its style's colormap.
    Colormap(Arc<dyn ColorMap>),
    /// One parameter's contour lines (#1378), over the style's colormap
    /// when it has a fill: read grown by the lines' margin, traced and
    /// drawn by `ds_render::ContourPlan`.
    Contour(ds_render::ContourPaint),
    /// An RGB composite layer (#819): its bands from `get_raster_tiles`,
    /// composed by its channels. It has one style, `default`.
    Composite(Arc<CompositeSpec>),
}

impl Paint {
    /// Value planes a render holds at once, for memory admission.
    fn planes(&self) -> usize {
        match self {
            Paint::Colormap(_) | Paint::Contour(_) => 1,
            Paint::Composite(spec) => spec.parameters.len(),
        }
    }
}

/// The RGB composite `layer` names, when it is `{collection}/{composite}`
/// of an engine that serves one (#819).
fn composite_layer(engine: &dyn MapEngine, layer: &str) -> Option<Arc<CompositeSpec>> {
    let (_, name) = layer.split_once('/')?;
    engine
        .composites()
        .iter()
        .find(|c| c.name == name)
        .map(|def| Arc::new(CompositeSpec::from(def)))
}

#[derive(Clone)]
pub struct WmsState {
    pub engines: HashMap<String, Arc<dyn MapEngine>>,
    /// The EDR engine of each WMS collection whose engine answers position
    /// queries ([`crate::feature_info::answers_position`]), keyed like
    /// `engines`: GetFeatureInfo reads a layer's value with it (#1064).
    /// Registered whether or not the collection lists `edr`, which only
    /// decides whether EDR routes are published.
    pub point_engines: HashMap<String, Arc<dyn EdrEngine>>,
    pub collections: HashMap<String, CollectionConfig>,
    /// Map of layer → style name → StyleInfo. Every layer has at least "default".
    pub styles: HashMap<String, HashMap<String, StyleInfo>>,
    pub render_semaphore: Arc<tokio::sync::Semaphore>,
    pub rendered_cache: Arc<RenderedCache>,
    /// Decoded-RGBA meta-tile cache for the Web Mercator GetMap path (#202).
    pub tile_cache: Arc<ds_render::TilePixelCache>,
    /// Static fallback base URL for absolute links. Used as-is unless
    /// `trust_proxy_headers` resolves a per-request value.
    pub base_url: String,
    /// Honour reverse-proxy forwarding headers when generating self-links (#12).
    pub trust_proxy_headers: ds_core::proxy::TrustedProxyHeaders,
}

pub type AppState = Arc<ArcSwap<WmsState>>;

/// What the WMS router's handler reads: the state a reload swaps, and the
/// GetCapabilities documents, which outlive it (#1482).
#[derive(Clone)]
pub(crate) struct Services {
    pub(crate) state: AppState,
    pub(crate) capabilities: Arc<crate::capabilities_cache::CapabilitiesCache>,
}

impl FromRef<Services> for AppState {
    fn from_ref(services: &Services) -> Self {
        services.state.clone()
    }
}

impl FromRef<Services> for Arc<crate::capabilities_cache::CapabilitiesCache> {
    fn from_ref(services: &Services) -> Self {
        services.capabilities.clone()
    }
}

/// Resolve the absolute base URL for the current request, honouring reverse-proxy
/// forwarding headers when `trust_proxy_headers` is enabled (#12).
fn request_base_url(state: &WmsState, headers: &HeaderMap) -> String {
    api_common::request_base_url(&state.base_url, state.trust_proxy_headers, headers)
}

/// A GetMap render's outcome: the encoded image, `None` for an all-nodata
/// view, and how its layers rendered.
type Rendered = Result<(Option<Vec<u8>>, MapRender), DataServerError>;

/// One layer's render: its image, background-free, `None` when every pixel
/// is nodata, and the path it took.
type LayerPixels = Result<(Option<LayerImage>, RenderPath), DataServerError>;

/// One layer's background-free image.
enum LayerImage {
    /// RGBA pixels, of a direct render or of layers drawn together.
    Rgba(Vec<u8>),
    /// A meta-tiled view, whose pixels are still in its tiles.
    Tiled(ds_render::MetaTileView),
}

impl LayerImage {
    fn into_rgba(self) -> Vec<u8> {
        match self {
            LayerImage::Rgba(rgba) => rgba,
            LayerImage::Tiled(view) => view.into_rgba(),
        }
    }
}

/// What a GetMap render job hands back: the image to serve, already encoded
/// on the render worker that held the CPU slot (#1093), never on the async
/// request worker after it.
enum Finished {
    /// A populated image, served `MISS` and, for one layer, inserted in the
    /// rendered cache.
    Image(CachedRendered, MapRender),
    /// An all-nodata view, served `EMPTY`: its memoized empty image, or the
    /// encoder's error.
    Empty(Result<CachedRendered, DataServerError>, MapRender),
    /// A failed render, served `ERROR`: the memoized error tile (or the
    /// encoder's error), and the render's error for the handler to log.
    Error(Result<CachedRendered, DataServerError>, DataServerError),
}

/// What a GetMap that served the red error tile attaches to its response,
/// for `/metrics` `wms_error_tiles_total` (#1375): GetMap answers a failed
/// render with the tile and HTTP 200 (#280), so no status code counts it.
/// `collection` is the bottom layer's, as [`RenderTiming`] labels a served
/// render, which an error tile carries none of; `reason` is one of
/// [`ERROR_TILE_REASONS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorTile {
    pub collection: String,
    pub reason: &'static str,
}

/// Every [`ErrorTile::reason`], a bounded label set, the render error's
/// [`DataServerError::failure_reason`] (#1484): the data a request named is
/// gone (`not_found`), the engine refused the request (`invalid_request`,
/// such as a source read over its pixel cap), a source read failed
/// (`storage`), or anything else (`internal`). The last two are exactly the
/// errors of [`ErrorClass::Internal`] that reach a tile, which the
/// `WmsErrorTiles` alert counts (`docker/prometheus/rules/meteocore.yml`,
/// #1476). The first two are mostly a client's request, but an engine may
/// report a data fault with them too, such as a GeoTIFF source over its
/// pixel cap. The `WmsRefusedTiles` alert counts those once they are most
/// of a collection's GetMaps for an hour (#1506).
pub const ERROR_TILE_REASONS: [&str; 4] = DataServerError::FAILURE_REASONS;

impl ErrorTile {
    /// `finish_render` answers a transient error (a shed, timed-out or
    /// refused render) with the 503, never the tile, so `error` is never
    /// one.
    fn new(collection: &str, error: &DataServerError) -> Self {
        let reason = error.failure_reason();
        Self {
            collection: collection.to_owned(),
            reason,
        }
    }
}

/// Turn a render's outcome into the image a GetMap serves. Runs inside the
/// render job, after the render, so on a memo miss the empty image and the
/// error tile are encoded by the worker that holds the CPU slot, under the
/// render deadline, like every populated image (#1093). A transient error
/// ([`ErrorClass::is_transient`]: a shed or timed-out render, or one whose
/// data source kept refusing the reads, #1355) stays an error, the 503, and
/// encodes nothing.
fn finish_render(
    rendered: Rendered,
    width: u32,
    height: u32,
    background: Option<[u8; 3]>,
    format: ImageFormat,
) -> Result<Finished, DataServerError> {
    Ok(match rendered {
        Ok((Some(bytes), path)) => {
            Finished::Image(CachedRendered::new(bytes::Bytes::from(bytes)), path)
        }
        // Transparent, or for opaque output and JPEG solid background,
        // encoded once per (w, h, background, format) and shared across
        // WMS/Maps/Tiles (#171).
        Ok((None, path)) => Finished::Empty(
            ds_render::background_tile(width, height, background, format),
            path,
        ),
        Err(e) if e.class().is_transient() => return Err(e),
        // Semi-transparent red, so the failed area stays visible; encoded
        // once per (w, h, background, format) like the empty image.
        Err(e) => Finished::Error(ds_render::error_tile(width, height, background, format), e),
    })
}

/// The work a GetMap's `RenderJob` runs: `render`, then [`finish_render`] on
/// the same blocking worker, which holds the output-memory reservation
/// `memory` until both are done, also after the request is gone.
fn render_job(
    memory: Arc<ds_executor::budget::RenderPermit>,
    width: u32,
    height: u32,
    background: Option<[u8; 3]>,
    format: ImageFormat,
    render: impl FnOnce() -> Rendered + Send + 'static,
) -> impl FnOnce() -> Result<Finished, DataServerError> + Send + 'static {
    move || {
        let _memory = memory;
        finish_render(render(), width, height, background, format)
    }
}

/// Cache-Control header value for a WMS response.
///
/// - A `pinned` frame (`ResolvedLayer::pinned`): a TIME the engine draws
///   exactly, from a fixed run (an engine without runs, or the
///   `DIM_REFERENCE_TIME` named and drawn), over immutable content
///   (`content_version == 0`): the pixels for that instant never change —
///   cache for 24 hours, `immutable` (no revalidation at all).
/// - Otherwise — no TIME ("latest" moves), a TIME snapped to another timestep
///   (the URL draws another frame once one lands, or as the window slides,
///   #1415), a TIME the engine has nothing to render for yet (resolved to
///   `None`: its catalog is still empty after a start or reload), a TIME of
///   an engine that retains runs with no `DIM_REFERENCE_TIME` drawn (a newer
///   run or nowcast generation re-covers the valid time, #1421), or content
///   the engine revises in place under a fixed instant
///   (`content_version != 0`, e.g. a push-fed alert set, a lightning frame
///   strikes can still land in): short cache (60 s) and revalidate, so a
///   browser/CDN that holds a tile the URL no longer means asks again (the
///   ETag is content-derived, so an unchanged tile is a cheap 304). The red
///   error tile is always short too.
pub(crate) fn cache_control_value(pinned: bool, content_version: u64) -> &'static str {
    if pinned && content_version == 0 {
        "public, max-age=86400, immutable"
    } else {
        "public, max-age=60, must-revalidate"
    }
}

/// What a GetMap `(LAYERS, STYLES)` pair names: the engine, how its
/// pixels are painted, and the metadata snapshot validation reads.
#[derive(Clone)]
struct MapLayer {
    collection_id: String,
    /// The style layer the style resolved on ([`ds_render::LayerStyle`]):
    /// `collection/param`, or `collection`; for a composite, its layer.
    style_layer: String,
    engine: Arc<dyn MapEngine>,
    paint: Paint,
    /// The resolved style's name: `STYLES=` and `STYLES=default` resolve to
    /// the same one.
    style_name: String,
    /// The parameter drawn: the `/param` of `LAYERS=collection/param`, else
    /// the style's, else the default parameter whose style layer the root
    /// layer's style came from (#1133); for a composite, its name.
    parameter: Option<String>,
    info: Arc<ds_core::map_engine::RasterInfo>,
}

/// How many of a collection's layers a `LayerNotDefined` hint names
/// ([`layer_not_defined`]) before "and N more".
const HINT_LAYER_LIMIT: usize = 20;

/// The `{id}` collection's map engine, if GetCapabilities lists its layers:
/// it is in both the engine and the collection registry, as
/// [`crate::capabilities::get_capabilities_xml`] requires. The server fills
/// them only with collections whose `apis` lists `wms`.
fn advertised_collection<'a>(state: &'a WmsState, id: &str) -> Option<&'a Arc<dyn MapEngine>> {
    state
        .engines
        .get(id)
        .filter(|_| state.collections.contains_key(id))
}

/// Whether GetCapabilities names a layer `layer`: a child layer
/// `{id}/{name}`, or the one layer `{id}` of a collection without children.
fn is_advertised_layer(state: &WmsState, layer: &str) -> bool {
    let (id, name) = match layer.split_once('/') {
        Some((id, name)) => (id, Some(name)),
        None => (layer, None),
    };
    let Some(engine) = advertised_collection(state, id) else {
        return false;
    };
    let info = engine.raster_info_shared();
    let composites = engine.composites();
    match name {
        Some(name) => crate::capabilities::child_layer_names(&info, &composites)
            .is_some_and(|mut children| children.any(|child| child == name)),
        None => !crate::capabilities::has_child_layers(&info, &composites),
    }
}

/// The first `:` of `layer` as `/`: the one rewrite a `LayerNotDefined`
/// hint suggests, for a client that names `collection:parameter`.
pub(crate) fn colon_as_slash(layer: &str) -> Option<String> {
    layer.contains(':').then(|| layer.replacen(':', "/", 1))
}

/// The hint suggesting `candidate`, the [`colon_as_slash`] rewrite of a
/// name that is no layer.
pub(crate) fn did_you_mean(candidate: &str) -> String {
    format!("Did you mean '{candidate}'? Layer names use '/' between collection and parameter.")
}

/// `LayerNotDefined` for `layer`, a name GetMap, GetFeatureInfo or
/// GetLegendGraphic serves no layer by, with [`layer_hint`]'s hint.
pub(crate) fn layer_not_defined(state: &WmsState, layer: &str) -> WmsError {
    WmsError::layer_not_found_with_hint(layer, layer_hint(state, layer).as_deref())
}

/// The hint a `LayerNotDefined` for `layer` gives (#118):
///
/// - When its first `:` as `/` is a layer GetCapabilities names, that
///   layer: clients name `collection:parameter`, and MeteoCore's layers are
///   `collection/parameter`.
/// - Else, when the name is `collection/…` or `collection:…` and
///   GetCapabilities lists `collection`, its layer names, sorted, the first
///   [`HINT_LAYER_LIMIT`] of them and how many more.
///
/// Nothing else: no similarity matching. Both rules read one collection the
/// name itself spells out, and name only layers GetCapabilities already
/// lists, so the error tells a client nothing it could not read there. The
/// hint is text: the ServiceExceptionReport writer escapes it.
fn layer_hint(state: &WmsState, layer: &str) -> Option<String> {
    if let Some(candidate) =
        colon_as_slash(layer).filter(|candidate| is_advertised_layer(state, candidate))
    {
        return Some(did_you_mean(&candidate));
    }
    // The collection the name spells out: as GetMap parses it (before the
    // first '/'), else before the first ':'.
    let (id, engine) = [
        layer.split_once('/').map(|(id, _)| id),
        layer.split_once(':').map(|(id, _)| id),
    ]
    .into_iter()
    .flatten()
    .find_map(|id| advertised_collection(state, id).map(|engine| (id, engine)))?;
    let info = engine.raster_info_shared();
    let composites = engine.composites();
    let listed = match crate::capabilities::child_layer_names(&info, &composites) {
        None => id.to_string(),
        Some(children) => {
            let mut names: Vec<&str> = children.collect();
            names.sort_unstable();
            let shown = names
                .iter()
                .take(HINT_LAYER_LIMIT)
                .map(|name| format!("{id}/{name}"))
                .collect::<Vec<_>>()
                .join(", ");
            match names.len().saturating_sub(HINT_LAYER_LIMIT) {
                0 => shown,
                more => format!("{shown} and {more} more"),
            }
        }
    };
    Some(format!("Layers of collection '{id}': {listed}."))
}

/// A layer name GetMap, GetFeatureInfo and GetLegendGraphic serve
/// ([`served_layer`]): its collection, engine and metadata snapshot, the
/// `/param` segment, and the RGB composite it names, if one.
struct ServedLayer<'a> {
    collection_id: &'a str,
    /// The `/param` of `collection/param`: a parameter or a composite.
    /// `None` for an engine that draws one quantity whatever the name.
    parameter: Option<&'a str>,
    engine: Arc<dyn MapEngine>,
    /// The RGB composite the layer is (#819). It has no style map: its
    /// colours come from its channels, and its one style is `default`.
    composite: Option<Arc<CompositeSpec>>,
    info: Arc<ds_core::map_engine::RasterInfo>,
}

/// The layer `layer` names, or `LayerNotDefined` with its hint
/// ([`layer_not_defined`]): the one check of a layer name that GetMap,
/// GetFeatureInfo and GetLegendGraphic share, so a name one of them refuses
/// is never another's legend or value (#1440).
///
/// `{collection}` names a collection's layer: a single-parameter
/// collection's, or a multi-parameter collection's root, which draws its
/// default parameter (#1133). `{collection}/{name}` names one of the
/// engine's parameters or RGB composites. An engine that lists no
/// parameters takes any `{name}` and draws its one quantity, as Maps and
/// Tiles take any `parameter-name` for it. GetCapabilities lists none of
/// those names (#1479), so each is the collection's layer here, `parameter`
/// `None`: it shares that layer's cached images, value and legend.
fn served_layer<'a>(state: &WmsState, layer: &'a str) -> Result<ServedLayer<'a>, WmsError> {
    let (collection_id, parameter) = match layer.split_once('/') {
        Some((collection_id, parameter)) => (collection_id, Some(parameter)),
        None => (layer, None),
    };
    let engine = state
        .engines
        .get(collection_id)
        .ok_or_else(|| layer_not_defined(state, layer))?
        .clone();
    let composite = composite_layer(engine.as_ref(), layer);
    // One metadata snapshot for this check and the caller's style
    // resolution and dimension validation.
    let info = engine.raster_info_shared();
    // Without this, an unknown parameter would silently render (or label a
    // legend with) whatever the collection's style draws, and GetMap would
    // cache that under the invalid name.
    if let Some(name) = parameter {
        if composite.is_none()
            && !info.parameters.is_empty()
            && !info.parameters.iter().any(|p| p.name == name)
        {
            return Err(layer_not_defined(state, layer));
        }
    }
    // An engine holding no data yet (no extent, or no parameter named) may
    // list its parameters a moment later: the name is kept, so a request
    // racing that load never draws the default parameter for another.
    let one_quantity = composite.is_none()
        && info.parameters.is_empty()
        && !info.parameter.is_empty()
        && info.spatial_extent.is_some();
    let parameter = parameter.filter(|_| !one_quantity);
    Ok(ServedLayer {
        collection_id,
        parameter,
        engine,
        composite,
        info,
    })
}

/// Resolve one GetMap layer and its style: `LayerNotDefined` for a layer
/// this server does not serve ([`served_layer`]), `StyleNotDefined` for a
/// style the layer does not offer (WMS 1.3.0 Table E.1).
fn resolve_map_layer(state: &WmsState, layer: &str, style: &str) -> Result<MapLayer, WmsError> {
    let ServedLayer {
        collection_id,
        parameter: layer_parameter,
        engine,
        composite,
        info,
    } = served_layer(state, layer)?;

    // Look up style, through the resolution Maps and Tiles share: a
    // "collection/param" layer (e.g. "ecmwf-kenya/2t") styles from that
    // parameter's own style layer, else the collection's. The root layer
    // "collection" draws the default parameter with that parameter's
    // style layer when it has one (#1133, #1160),
    // as `collection/<default>` does.
    let (style_layer, paint, style_name, parameter) = match &composite {
        Some(spec) => {
            if style != ds_render::COMPOSITE_STYLE {
                return Err(WmsError::StyleNotDefined(format!(
                    "Style '{style}' not defined for layer '{layer}'. Available: {}",
                    ds_render::COMPOSITE_STYLE
                )));
            }
            (
                layer.to_string(),
                Paint::Composite(spec.clone()),
                ds_render::COMPOSITE_STYLE.to_string(),
                layer_parameter.map(str::to_string),
            )
        }
        None => {
            let resolved = ds_render::resolve_layer_style(
                &state.styles,
                collection_id,
                layer_parameter,
                Some(&info),
                style,
            )
            .map_err(|error| match error {
                ds_render::LayerStyleError::UnknownLayer => layer_not_defined(state, layer),
                ds_render::LayerStyleError::UnknownStyle(offered) => {
                    WmsError::StyleNotDefined(format!(
                        "Style '{style}' not defined for layer '{layer}'. Available: {}",
                        offered.keys().cloned().collect::<Vec<_>>().join(", ")
                    ))
                }
            })?;
            let paint = match ds_render::ContourPaint::of(resolved.style, &info) {
                Some(contour) => Paint::Contour(contour),
                None => Paint::Colormap(resolved.style.colormap.clone()),
            };
            (
                resolved.layer.to_string(),
                paint,
                resolved.style.name.clone(),
                resolved.parameter.map(str::to_string),
            )
        }
    };

    Ok(MapLayer {
        collection_id: collection_id.to_string(),
        style_layer,
        engine,
        paint,
        style_name,
        parameter,
        info,
    })
}

/// One layer of the map a GetMap draws, or a GetFeatureInfo queries: its
/// layer and style, and the parameter, timestep, model run, level and
/// content version GetMap renders it at and keys its caches on.
/// GetFeatureInfo resolves its map part through [`resolve_layers`] too, so
/// the value it reports belongs to the frame the client shows (#1064).
pub(crate) struct ResolvedLayer {
    /// The `LAYERS` name, as requested.
    pub layer: String,
    pub collection_id: String,
    pub engine: Arc<dyn MapEngine>,
    pub paint: Paint,
    /// The style layer the style resolved on: `collection/param` or
    /// `collection`, for a composite its layer. With `style_name` it names
    /// the colormap, so the rendered and meta-tile caches key on it: the
    /// root layer drawing its default parameter keys as
    /// `collection/<default>` does (#1133).
    pub style_layer: String,
    /// The resolved style's name.
    pub style_name: String,
    pub info: Arc<ds_core::map_engine::RasterInfo>,
    /// The parameter drawn: the `/param` of `LAYERS=collection/param`, else
    /// the style's, else on the root layer the default parameter whose style
    /// it draws with (#1133); for a composite, the composite's name.
    pub parameter: Option<String>,
    /// Whether the layer's frame is fixed at this URL: it draws exactly the
    /// request's `TIME` ([`api_common::subset::is_exact_time`], #1415), so it
    /// takes it (a `TIME` was sent, and the layer has a time dimension or no
    /// listed layer has one, #1181) and the engine did not snap it; and from
    /// a fixed run ([`api_common::subset::is_fixed_run`], #1421), so its
    /// engine retains no runs, or it draws the `DIM_REFERENCE_TIME` it takes;
    /// and at the `ELEVATION` it takes, if any, not at the nearest level
    /// to it (#1477). Only such a layer can be `immutable`. The request's,
    /// never a cached entry's.
    pub pinned: bool,
    /// The timestep drawn: `TIME`, or the layer's default (with a
    /// `DIM_REFERENCE_TIME`, that run's own latest step, #1451), snapped by
    /// the engine (#507). `None` when the engine has nothing to draw.
    pub time: Option<DateTime<Utc>>,
    /// The model run drawn (#521); `None` for an engine without runs.
    pub reference_time: Option<DateTime<Utc>>,
    /// The level drawn, for a layer with an elevation dimension: the one
    /// the engine draws for the layer's `ELEVATION`, or without one its
    /// default ([`MapEngine::resolve_elevation`], #1477), resolved after
    /// the run and time. The render is passed it and every cache keys on
    /// it, so `ELEVATION` values drawing one level share their entries.
    /// `None` for a layer without the dimension, which ignores `ELEVATION`
    /// (#1181), and for one whose engine names no default level.
    pub elevation: Option<f64>,
    /// [`MapEngine::content_version_for`] the frame drawn, read right after
    /// the time, run and level resolved.
    pub content_version: u64,
}

/// Resolve a GetMap's (or a GetFeatureInfo's map part's) layers, styles and
/// dimensions, in `LAYERS` order: every WMS exception the map part can
/// raise, then for each layer the parameter, timestep and model run the
/// engine draws.
///
/// Every `(layer, style)` pair is checked first, so a list naming a layer
/// or style this server does not serve gets that error, WMS 1.3.0 Table
/// E.1's `LayerNotDefined` / `StyleNotDefined`, whichever layer of the list
/// it is (#1065), before more than [`LAYER_LIMIT`](crate::params::LAYER_LIMIT)
/// layers are refused. Each distinct pair is resolved once, so a repeat
/// costs a lookup and draws as its first listing does. A list longer than
/// [`MAX_LISTED_LAYERS`](crate::params::MAX_LISTED_LAYERS) is refused as one
/// over the limit before any name is resolved.
///
/// `TIME`, `ELEVATION` and `DIM_REFERENCE_TIME` each apply to the listed
/// layers that have that dimension, and the others ignore it (#1181). A
/// value a layer with the dimension cannot take is that layer's error (an
/// `ELEVATION` its engine has no level to draw at, or a `TIME` the
/// `DIM_REFERENCE_TIME` run has no step for, is `InvalidDimensionValue`,
/// #1477, #1451); a dimension no listed layer has is the
/// request's, as for one layer: `ELEVATION` and `DIM_REFERENCE_TIME` are
/// `InvalidDimensionValue`, while a `TIME` goes to every layer, as it
/// always went to a layer without times.
pub(crate) fn resolve_layers(
    state: &WmsState,
    params: &GetMapParams,
) -> Result<Vec<ResolvedLayer>, WmsError> {
    let listed = params.layers.len();
    if listed > crate::params::MAX_LISTED_LAYERS {
        return Err(crate::params::too_many_layers(listed));
    }
    // In list order, so the first pair this server does not serve is the
    // error, whatever follows it.
    let mut distinct: Vec<MapLayer> = Vec::new();
    let mut index: HashMap<(&str, &str), usize> = HashMap::new();
    let mut listing = Vec::with_capacity(listed);
    for (layer, style) in &params.layers {
        let i = match index.get(&(layer.as_str(), style.as_str())) {
            Some(&i) => i,
            None => {
                distinct.push(resolve_map_layer(state, layer, style)?);
                index.insert((layer, style), distinct.len() - 1);
                distinct.len() - 1
            }
        };
        listing.push(i);
    }
    if listed > crate::params::LAYER_LIMIT {
        return Err(crate::params::too_many_layers(listed));
    }
    let layers: Vec<(&str, MapLayer)> = params
        .layers
        .iter()
        .zip(listing)
        .map(|((layer, _), i)| (layer.as_str(), distinct[i].clone()))
        .collect();

    // Reject an `ELEVATION` no listed layer has a vertical axis for: a
    // sample dimension value the map cannot take, Table E.1's
    // `InvalidDimensionValue`, as a `DIM_REFERENCE_TIME` on layers without
    // runs is below (#1065).
    if params.elevation.is_some() && layers.iter().all(|(_, m)| m.info.vertical.is_none()) {
        return Err(WmsError::InvalidDimensionValue(no_dimension(
            &layers,
            "ELEVATION",
        )));
    }

    // Validate `DIM_REFERENCE_TIME` against the advertised model runs of
    // each layer that has them. The engine requires an exact run match
    // (`select_run` → `ReferenceTimeNotFound`, which the GetMap render path
    // would turn into a red 200 tile); surfacing `InvalidDimensionValue`
    // here is the correct WMS response — mirroring the parameter/ELEVATION
    // checks.
    if let Some(rt) = params.reference_time {
        if layers
            .iter()
            .all(|(_, m)| m.info.reference_times.is_empty())
        {
            return Err(WmsError::InvalidDimensionValue(no_dimension(
                &layers,
                "reference_time",
            )));
        }
        for (_, m) in &layers {
            // Ascending by the `RasterInfo` contract; an archive keeps
            // thousands of runs (#1006).
            let runs = &m.info.reference_times;
            if !runs.is_empty() && runs.binary_search(&rt).is_err() {
                return Err(WmsError::InvalidDimensionValue(format!(
                    "reference_time '{}' is not an available model run for layer \
                     '{}'",
                    rt.to_rfc3339(),
                    m.collection_id
                )));
            }
        }
    }

    // A layer has a time dimension when it has times: the axis capabilities
    // advertises on it, or on the parent its child layer inherits it from.
    let has_time = |m: &MapLayer| !m.info.times.is_empty();
    let any_time = layers.iter().any(|(_, m)| has_time(m));
    layers
        .into_iter()
        .map(|(layer, m)| {
            let time = params.time.filter(|_| !any_time || has_time(&m));
            let elevation = params.elevation.filter(|_| m.info.vertical.is_some());
            let run = params
                .reference_time
                .filter(|_| !m.info.reference_times.is_empty());
            resolve_layer(layer, m, time, elevation, run)
        })
        .collect()
}

/// The `InvalidDimensionValue` message for a `dimension` no layer of
/// `layers` has.
fn no_dimension(layers: &[(&str, MapLayer)], dimension: &str) -> String {
    match layers {
        [(_, m)] => format!("Layer '{}' has no {dimension} dimension", m.collection_id),
        _ => format!(
            "No layer of LAYERS has a {dimension} dimension: {}",
            layers
                .iter()
                .map(|(layer, _)| format!("'{layer}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The timestep, model run, level and content version GetMap draws one
/// layer at, from the `TIME`, `ELEVATION` and `DIM_REFERENCE_TIME` it takes
/// ([`resolve_layers`]). An `ELEVATION` the engine has no level to draw at
/// is `InvalidDimensionValue` (#1477), as is a `TIME` outside the
/// `DIM_REFERENCE_TIME` run, or a run without a step for the layer (#1451).
fn resolve_layer(
    layer: &str,
    map_layer: MapLayer,
    requested_time: Option<DateTime<Utc>>,
    requested_elevation: Option<f64>,
    requested_reference_time: Option<DateTime<Utc>>,
) -> Result<ResolvedLayer, WmsError> {
    let MapLayer {
        collection_id,
        style_layer,
        engine,
        paint,
        style_name,
        parameter,
        info,
    } = map_layer;

    // WMS picks the parameter via `LAYERS=collection/param`, then
    // `style_info.parameter`, then on the root layer the default parameter
    // whose style layer it draws with (`resolve_map_layer`). It is settled
    // first: a parameter can have its own time axis, and so can a
    // composite, whose name the engine resolves like a parameter's.

    // The time step and run drawn, through the rule Maps and map tiles
    // draw by (`api_common::subset::resolve_time_and_run`), so the three
    // APIs draw one frame for one run and time, and resolved BEFORE any
    // cache key is built:
    //
    // - Without `DIM_REFERENCE_TIME`, a `TIME` as sent, else the engine's
    //   default (CAP: active now), else the parameter's (else the
    //   collection's) latest time; the engine picks the run for it, its
    //   cross-run fallback included (GRIB, #1005).
    // - With one, the latest run included, that run drawn exactly (#1451):
    //   without `TIME` its own latest step, a `TIME` inside it snapped
    //   within it, never another run's step, so the URL keeps meaning that
    //   run's frame once a newer run lands. A `TIME` outside the run, or a
    //   run without a step for the layer, is `InvalidDimensionValue`: WMS
    //   1.3.0 C.3.4 has the server issue it when it cannot comply with the
    //   dimensional parameters as specified, and C.4.3's nearest value is
    //   for a value imprecise on the axis, not for a valid time another run
    //   has. Never the error tile: nothing failed.
    //
    // #521: the CONCRETE run the engine renders keys the no-TTL caches,
    // never `None`, which would freeze the first-rendered run's pixels once
    // a newer run re-covers the valid times. #507: so does the time step
    // the engine snaps to, so a not-yet-ingested TIME never caches T−1's
    // pixels under T's key, and one request draws one step.
    let requested = requested_time.map(|t| api_common::subset::RequestedTime {
        selection: api_common::subset::TimeSelection::Instant(t),
        from_subset: false,
    });
    let (time, reference_time) = api_common::subset::resolve_time_and_run(
        requested.as_ref(),
        requested_reference_time,
        engine.as_ref(),
        &info,
        parameter.as_deref(),
    )
    .map_err(|none| WmsError::InvalidDimensionValue(format!("Layer '{layer}': {}", none.0)))?;
    // #1477: the level the engine draws for that frame, the level-axis
    // mirror of #507. Capabilities declare every elevation dimension
    // `nearestValue="1"`, so an ELEVATION between levels draws the nearest
    // level the engine can draw (WMS 1.3.0 C.4.3), which only the engine
    // knows: GRIB's are the parameter's own in its run, a radar volume's
    // the sweeps carrying the quantity. Resolved after the run and time it depends
    // on, before any key is built, and drawn as resolved, so every
    // ELEVATION drawing one level shares its rendered image and meta-tiles,
    // and the default (no ELEVATION) shares them with its level. An
    // ELEVATION the engine has no level for is the exception, never the
    // error tile.
    let elevation = info.vertical.as_ref().and_then(|_| {
        engine.resolve_elevation(
            parameter.as_deref(),
            requested_elevation,
            time,
            reference_time,
        )
    });
    if let (Some(requested), None) = (requested_elevation, elevation) {
        // What has no level: the parameter, at the frame drawn. A radar
        // volume of that time may lack the quantity at every sweep.
        let what = parameter
            .as_deref()
            .map_or_else(|| "the layer".to_string(), |p| format!("'{p}'"));
        let when = match (time, reference_time) {
            (Some(t), Some(run)) => format!(
                " at {} in model run {}",
                t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                run.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
            (Some(t), None) => format!(
                " at {}",
                t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
            _ => String::new(),
        };
        return Err(WmsError::InvalidDimensionValue(format!(
            "Layer '{layer}' has no level to draw at ELEVATION {requested}: \
             {what} has none{when}"
        )));
    }
    // Content revised in place under the same instant (a push-fed
    // alert set, a late GRIB file that changes the message a frame draws)
    // must not hit a stale entry: the version of the frame drawn, at the
    // time, run and level rendered, is part of every rendered/meta-tile
    // key. One frame's, so a change elsewhere keeps this frame's entries
    // (#1334).
    let content_version =
        engine.content_version_for(parameter.as_deref(), time, reference_time, elevation);
    // A named run, the latest included, is drawn exactly (#1451), so it is
    // fixed: a newer run landing changes nothing this URL draws (#1421).
    // Without one the engine picks the run, and a newer run re-covers the
    // valid time later. An ELEVATION drawn at another level is no more
    // fixed than a snapped TIME (#1477): a GRIB run still filling in gains
    // the level asked for.
    let pinned = api_common::subset::is_exact_time(requested_time, time)
        && api_common::subset::is_fixed_run(
            &info.reference_times,
            requested_reference_time,
            reference_time,
        )
        && requested_elevation.is_none_or(|z| elevation == Some(z));

    Ok(ResolvedLayer {
        layer: layer.to_string(),
        collection_id,
        engine,
        paint,
        style_layer,
        style_name,
        pinned,
        info,
        parameter,
        time,
        reference_time,
        elevation,
        content_version,
    })
}

/// Main WMS handler — dispatches on REQUEST parameter. `WmsQuery` keys the
/// query string case-insensitively for every request type.
pub async fn wms_handler(
    headers: HeaderMap,
    Query(query): Query<WmsQuery>,
    State(state): State<AppState>,
    State(capabilities): State<Arc<crate::capabilities_cache::CapabilitiesCache>>,
) -> Result<impl IntoResponse, WmsError> {
    let state = state.load_full();

    match query.request_type()? {
        // The document of this state for this request's base URL, built
        // within the cache's window, on the blocking pool (#1482). It
        // depends on nothing else in the request.
        WmsRequestType::GetCapabilities => {
            let document = capabilities
                .document(&state, request_base_url(&state, &headers))
                .await?;
            Ok(document.response(&headers))
        }
        // Every layer of `LAYERS` drawn with its style, time, level and run,
        // bottom first (WMS 1.3.0 §7.3.3.3), into one image encoded once.
        WmsRequestType::GetMap => {
            let params = query.validate_get_map()?;
            let layers = resolve_layers(&state, &params)?;
            // The render-latency metric's collection label: the bottom
            // layer's.
            let collection_id = layers[0].collection_id.clone();
            // For the logs: the LAYERS names, as requested.
            let layer_names = params
                .layers
                .iter()
                .map(|(layer, _)| layer.as_str())
                .collect::<Vec<_>>()
                .join(",");

            // The format as encoded: an explicit QUALITY, else for WebP the
            // collections' `[wms] webp_quality`, else the format default
            // (JPEG 85, lossless WebP). Resolved before keying, so the
            // rendered cache never serves a lossy image for a lossless
            // request or the reverse.
            let format = params
                .format
                .with_quality(params.quality, webp_quality(&state, &layers));
            let content_type = format.content_type();

            // Immutable only when every layer draws exactly the TIME from a
            // fixed run, over content no layer's engine revises in place.
            let pinned = layers.iter().all(|layer| layer.pinned);
            let content_version = layers
                .iter()
                .map(|layer| layer.content_version)
                .max()
                .unwrap_or_default();
            let cache_control = cache_control_value(pinned, content_version);

            // The rendered cache holds single-layer images only. A layer
            // list is drawn from each layer's cached meta-tiles but never
            // cached as a whole: a key naming one collection could not be
            // evicted when another listed collection reloads (#1181).
            let cache_key = match layers.as_slice() {
                [layer] => Some(CacheKey {
                    // The RESOLVED style layer and style, which name the
                    // colormap: the root layer drawing its default parameter
                    // with that parameter's style keys as `collection/<default>`
                    // does, so the two share entries (#1133).
                    layer: layer.style_layer.clone(),
                    style: layer.style_name.clone(),
                    // Quality included; the meta-tile key needs none, its
                    // tiles are RGBA encoded per request.
                    format,
                    crs: params.crs.clone(),
                    // For a projected output CRS the rendered pixels are laid
                    // out over the projected-metres bbox (carried in
                    // `output_crs`), not the WGS84 envelope in `params.bbox` —
                    // two requests with different projected bboxes can share an
                    // envelope, so key on the metres to avoid serving one's
                    // tile for the other (#267 review).
                    bbox: match &params.output_crs {
                        OutputCrs::Projected { bbox, .. } => ds_render::quantize_bbox(bbox),
                        _ => ds_render::quantize_bbox(&params.bbox),
                    },
                    width: params.width,
                    height: params.height,
                    time: layer.time,
                    // The parameter settled by `resolve_layers` (also in the
                    // meta-tile key), so the rendered cache distinguishes
                    // parameters.
                    parameter: layer.parameter.clone(),
                    z: layer.elevation.map(ds_render::quantize_z),
                    // The forecast run the engine draws (#521), so runs don't
                    // collide in the rendered cache.
                    reference_time: layer.reference_time,
                    content_version: layer.content_version,
                    // TRANSPARENT=FALSE / BGCOLOR (and JPEG) change the
                    // encoded bytes; the meta-tile key stays background-free,
                    // so opaque and transparent views share cached RGBA tiles.
                    background: params.background.into(),
                }),
                _ => None,
            };

            // Read If-None-Match into an owned String so it survives the move
            // into spawn_blocking and the cache-hit/miss branches below.
            // Every line of it (RFC 9110 §5.3), never only the first.
            let if_none_match = api_common::caching::if_none_match_list(&headers);

            // Cache lookup runs BEFORE the If-None-Match check. The ETag is
            // content-derived (see `CachedRendered::new`), so a key-derived
            // 304 short-circuit would be wrong: it would return 304 for any
            // request matching the cache key, even after a server-side fix
            // produces different pixels. Mirror the MVT path in
            // `render_vector_tile` (the bug #145 fixed for raster tiles).
            // The render-latency clock (#466) starts at this lookup, so hits,
            // assembled views and cold renders each report their own tail.
            let render_start = Instant::now();
            if let Some(cached) = cache_key
                .as_ref()
                .and_then(|key| state.rendered_cache.get(key))
            {
                if let Some(ref inm) = if_none_match {
                    if ds_core::http_cache::if_none_match_matches(inm, cached.etag()) {
                        // 304 from the cache-HIT branch. The `x-cache: HIT`
                        // header lets the regression test (and curious
                        // clients) distinguish this from a post-render
                        // MISS→304, which the handler also serves.
                        return Ok(axum::response::Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .header(header::ETAG, cached.etag())
                            .header(header::CACHE_CONTROL, cache_control)
                            .header(header::HeaderName::from_static("x-cache"), "HIT")
                            .extension(RenderTiming::since(
                                &collection_id,
                                RenderOutcome::Hit,
                                render_start,
                            ))
                            .body(axum::body::Body::empty())
                            .unwrap()
                            .into_response());
                    }
                }
                return Ok(axum::response::Response::builder()
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::ETAG, cached.etag())
                    .header(header::CACHE_CONTROL, cache_control)
                    .header(
                        header::HeaderName::from_static("x-content-type-options"),
                        "nosniff",
                    )
                    .header(header::HeaderName::from_static("x-cache"), "HIT")
                    .extension(RenderTiming::since(
                        &collection_id,
                        RenderOutcome::Hit,
                        render_start,
                    ))
                    .body(axum::body::Body::from(cached.into_bytes()))
                    .unwrap()
                    .into_response());
            }

            // Acquire render semaphore (with timeout to shed load under
            // pressure). A composite holds one value plane per band. Several
            // layers render one at a time on one worker, so they hold one
            // layer's planes plus the image of the layers below, never one
            // charge each, under the render deadline once per layer (#1181).
            let t_sem = Instant::now();
            let planes = layers
                .iter()
                .map(|layer| layer.paint.planes())
                .max()
                .unwrap_or(1);
            let slots = state.render_semaphore.clone();
            let (job, memory_permit) = if layers.len() == 1 {
                ds_executor::RenderJob::acquire_raster_planes(
                    slots,
                    params.width,
                    params.height,
                    planes,
                )
                .await
            } else {
                ds_executor::RenderJob::acquire_layered_raster(
                    slots,
                    params.width,
                    params.height,
                    planes,
                    layers.len(),
                )
                .await
            }
            .map_err(WmsError::from)?;

            // Admission wait: the `queue` render phase (#147) and the slow
            // log's `sem_wait_ms`.
            let queue_wait = t_sem.elapsed();
            let sem_wait_ms = queue_wait.as_millis() as u64;

            let frame = Frame {
                bbox: params.bbox,
                output_crs: params.output_crs.clone(),
                width: params.width,
                height: params.height,
            };
            let background = params.background;
            let renders: Vec<LayerRender> = layers
                .into_iter()
                .map(|layer| LayerRender {
                    // Key meta-tiles on the *resolved* style layer and style
                    // name, not the raw LAYERS and STYLES: `STYLES=` (empty →
                    // default) and `STYLES=default` resolve to the same
                    // StyleInfo, and so do the root layer and
                    // `collection/<default>` (#1133), so they must share
                    // cached tiles. The key is the layer's alone, so a layer
                    // list reuses the tiles its layers' own requests cached.
                    prefix: ds_render::TileKeyPrefix {
                        layer: layer.style_layer,
                        parameter: layer.parameter,
                        style: layer.style_name,
                        time: layer.time,
                        z: layer.elevation.map(ds_render::quantize_z),
                        reference_time: layer.reference_time,
                        content_version: layer.content_version,
                    },
                    engine: layer.engine,
                    paint: layer.paint,
                    elevation: layer.elevation,
                })
                .collect();
            let rendered_cache = state.rendered_cache.clone();
            // The miss's cost, from admission to the insert (#1314): a
            // failed or empty render drops it.
            let fill = rendered_cache.fill_timer();
            let tile_cache = state.tile_cache.clone();

            // Spans spawn_blocking *dispatch* + execution, so `render_ms`
            // includes any wait for a free blocking-pool thread (itself a
            // useful signal: if render_ms greatly exceeds the internal phase
            // sum tile_loop_ms+assemble_ms+palette_ms+encode_ms, the gap is
            // scheduling latency). The job also finishes the image: an empty view's
            // empty image and a failed render's error tile are encoded there
            // too (#1093), and the request worker only reads the result.
            let t_render = Instant::now();
            let finished = job
                .run(render_job(
                    memory_permit,
                    frame.width,
                    frame.height,
                    background,
                    format,
                    move || render_layers(&frame, &renders, &tile_cache, format, background),
                ))
                .await
                .map_err(WmsError::from)?;
            let render_ms = t_render.elapsed().as_millis() as u64;

            // How the layers rendered, for the slow log and the render timing:
            // `None` for a failed render (no fabricated placeholder), so the
            // slow-log never reads one.
            let render = match &finished {
                Ok(Finished::Image(_, render) | Finished::Empty(_, render)) => Some(render),
                Ok(Finished::Error(..)) | Err(_) => None,
            };
            // `None` exactly for a failed render: an error tile is not a
            // render outcome and records no latency.
            let outcome = render.map(|render| {
                let mut phases = render.phases();
                phases.add(RenderPhase::Queue, queue_wait);
                (render.outcome(), phases)
            });
            // Only log *successful* slow renders (the 200-status tail we're
            // diagnosing); errors are surfaced by the WmsError render warn arm
            // below.
            if render_ms >= SLOW_RENDER_LOG_MS {
                if let Some(render) = render {
                    log_slow_render(
                        render,
                        &layer_names,
                        sem_wait_ms,
                        render_ms,
                        (params.width, params.height),
                        format,
                    );
                }
            }

            // Every arm is encoded in the requested FORMAT at its quality,
            // the EMPTY and ERROR fast paths included (WMS 1.3.0 answers
            // the format asked for, #1091), so the Content-Type is the
            // requested one on every exit and never lies about the payload
            // (#162). Every arm is a `CachedRendered`, so the response ETag
            // is FNV-1a over the actual bytes — different pixels, different
            // ETag — regardless of which exit we take (#145). The job
            // finished them all (`finish_render`, #1093); this only labels
            // them. Only a single layer's populated image inserts into the
            // rendered cache; the EMPTY and ERROR fast-paths intentionally
            // don't (their bytes are deterministic for fixed dimensions and
            // format and come from their own memo, and the engine error case
            // shouldn't poison the cache).
            let (cached, x_cache, error_tile) = match finished {
                Ok(Finished::Image(cached, _)) => {
                    if let Some(cache_key) = cache_key {
                        rendered_cache.insert(cache_key, cached.clone());
                        fill.finish();
                    }
                    (cached, "MISS", None)
                }
                Ok(Finished::Empty(tile, _)) => {
                    let cached = tile.map_err(|e| {
                        WmsError::Internal(format!(
                            "Failed to encode the empty image for layer '{layer_names}': {e}"
                        ))
                    })?;
                    (cached, "EMPTY", None)
                }
                // Only a transient error is an error here, and it encoded
                // nothing (`finish_render`): a shed or timed-out render, or
                // one whose data source kept refusing the reads (#1355),
                // logged at WARN, its 503 naming no upstream.
                Err(e) if e.class() == ErrorClass::SourceUnavailable => {
                    tracing::warn!("WMS render error for layer '{layer_names}': {e}");
                    return Err(WmsError::SourceUnavailable);
                }
                Err(_) => return Err(WmsError::ServiceUnavailable),
                Ok(Finished::Error(tile, e)) => {
                    tracing::warn!("WMS render error for layer '{layer_names}': {e}");
                    let cached = tile.map_err(|e| {
                        WmsError::Internal(format!(
                            "Failed to encode the error tile for layer '{layer_names}': {e}"
                        ))
                    })?;
                    (cached, "ERROR", Some(ErrorTile::new(&collection_id, &e)))
                }
            };
            // A failed render is transient: never pin its error tile for a
            // day under an explicit TIME.
            let cache_control = if x_cache == "ERROR" {
                cache_control_value(false, content_version)
            } else {
                cache_control
            };

            // Now that we have the content-derived ETag, do the
            // `If-None-Match` comparison. Same flow as `render_vector_tile`
            // in api-tiles: cache lookup → revalidate against cached ETag,
            // miss → encode → revalidate against fresh ETag.
            let not_modified = if_none_match
                .as_deref()
                .is_some_and(|inm| ds_core::http_cache::if_none_match_matches(inm, cached.etag()));
            let mut response = if not_modified {
                // 304 from the post-render branch. Forward the same
                // `x_cache` label the 200 response would carry — `"MISS"`,
                // `"EMPTY"`, or `"ERROR"` — so revalidations look the
                // same on dashboards as initial fetches. A client
                // revalidating a cached empty-image response sees
                // `304 x-cache: EMPTY`, not a misleading `MISS`.
                axum::response::Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::ETAG, cached.etag())
                    .header(header::CACHE_CONTROL, cache_control)
                    .header(header::HeaderName::from_static("x-cache"), x_cache)
                    .body(axum::body::Body::empty())
                    .unwrap()
                    .into_response()
            } else {
                axum::response::Response::builder()
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::ETAG, cached.etag())
                    .header(header::CACHE_CONTROL, cache_control)
                    .header(
                        header::HeaderName::from_static("x-content-type-options"),
                        "nosniff",
                    )
                    .header(header::HeaderName::from_static("x-cache"), x_cache)
                    .body(axum::body::Body::from(cached.into_bytes()))
                    .unwrap()
                    .into_response()
            };
            if let Some((outcome, phases)) = outcome {
                response.extensions_mut().insert(
                    RenderTiming::since(&collection_id, outcome, render_start).with_phases(phases),
                );
            }
            // A revalidated error tile (304) is a failed render too.
            if let Some(error_tile) = error_tile {
                response.extensions_mut().insert(error_tile);
            }
            Ok(response)
        }
        WmsRequestType::GetFeatureInfo => {
            crate::feature_info::get_feature_info(&state, &query).await
        }
        WmsRequestType::GetLegendGraphic => {
            let layer_name = query
                .layers
                .as_deref()
                .or(query.layer.as_deref())
                .ok_or(WmsError::missing_parameter("LAYER"))?;

            // Also accept singular STYLE= — SLD standard for GetLegendGraphic (#165).
            let style_name = query
                .styles
                .as_deref()
                .or(query.style.as_deref())
                .unwrap_or("default");
            let style_name = if style_name.is_empty() {
                "default"
            } else {
                style_name
            };

            // The layer GetMap would draw, through its own check (#1440): a
            // name GetMap refuses is `LayerNotDefined` here too, never the
            // legend of the collection's style.
            let ServedLayer {
                collection_id: legend_collection_id,
                parameter: layer_parameter,
                composite,
                info,
                ..
            } = served_layer(&state, layer_name)?;

            // An RGB composite layer's legend is its channel list (#819).
            if let Some(spec) = composite {
                return composite_legend(
                    &query,
                    layer_name,
                    style_name,
                    &info,
                    spec,
                    &state.render_semaphore,
                )
                .await;
            }

            // Resolve the style exactly as GetMap does
            // (`ds_render::resolve_layer_style`): a "{collection}/{param}"
            // layer carries its own style map (the parameter's colormap from
            // `[[wms.parameters]]`, a bundle parameter entry, or a built-in
            // default), and a collection's root layer draws
            // its default parameter from that parameter's map (#1133).
            // Falling straight through to the collection made the legend
            // describe a different palette than the GetMap of the same LAYER
            // rendered.
            let resolved = ds_render::resolve_layer_style(
                &state.styles,
                legend_collection_id,
                layer_parameter,
                Some(&info),
                style_name,
            )
            .map_err(|error| match error {
                ds_render::LayerStyleError::UnknownLayer => layer_not_defined(&state, layer_name),
                ds_render::LayerStyleError::UnknownStyle(_) => WmsError::StyleNotDefined(format!(
                    "Style '{style_name}' not defined for layer '{layer_name}'"
                )),
            })?;
            let style_info = resolved.style;

            let format = crate::params::parse_legend_format(query.format.as_deref())?;

            // Resolve the parameter + unit the legend describes from the
            // engine's raster metadata (#371). Match GetMap precedence: the
            // "collection/param" layer segment, then the style's configured
            // parameter, then the engine's default. Resolve the unit only
            // after selecting the parameter.
            // Both feed the rendered legend's title and the JSON legend, so the
            // two representations describe the same thing.
            let param = resolved
                .parameter
                .map(str::to_string)
                .or_else(|| Some(info.parameter.clone()).filter(|p| !p.is_empty()));
            let unit = info.parameter_unit(param.as_deref()).map(str::to_string);

            // Machine-readable legend: palette stops + range, for clients that
            // draw their own legend.
            let format = match format {
                crate::params::LegendFormat::Json => {
                    let body =
                        ds_render::legend_json(style_info, param.as_deref(), unit.as_deref());
                    let mut response = axum::Json(body).into_response();
                    let headers = response.headers_mut();
                    headers.insert(
                        header::CACHE_CONTROL,
                        axum::http::HeaderValue::from_static(ds_render::LEGEND_CACHE_CONTROL),
                    );
                    headers.insert(
                        header::HeaderName::from_static("x-content-type-options"),
                        axum::http::HeaderValue::from_static("nosniff"),
                    );
                    return Ok(response);
                }
                crate::params::LegendFormat::Image(format) => format,
            };

            let (width, height) = legend_size(&query);

            // Title shared with the Maps/Tiles legend endpoints so the three
            // services label the same style identically.
            let title = ds_render::legend_title(style_info, param.as_deref(), unit.as_deref());
            // A contour style's legend is its line swatch (#1378).
            let style_info = style_info.clone();

            // Admitted as a map render is (#1610): a burst of legends queues
            // and sheds instead of filling the blocking pool.
            let job = ds_executor::RenderJob::acquire(state.render_semaphore.clone()).await?;
            let legend_bytes = job
                .run(move || {
                    ds_render::render_style_legend(
                        &style_info,
                        unit.as_deref(),
                        width,
                        height,
                        format,
                        title.as_deref(),
                    )
                })
                .await?
                .map_err(|e| {
                    WmsError::Internal(format!(
                        "Legend render for layer '{layer_name}' failed: {e}"
                    ))
                })?;

            Ok((
                [
                    (header::CONTENT_TYPE, format.content_type()),
                    (
                        header::HeaderName::from_static("x-content-type-options"),
                        "nosniff",
                    ),
                    // Legends are static — cache for 24h
                    (header::CACHE_CONTROL, ds_render::LEGEND_CACHE_CONTROL),
                ],
                legend_bytes,
            )
                .into_response())
        }
    }
}

/// The `[wms] webp_quality` a GetMap of `layers` encodes WebP at without a
/// `QUALITY`: its one layer's collection's. A list is lossy only when every
/// layer's collection sets one, at the highest of them, so a layer kept
/// lossless for its discrete classes (radar) keeps the image lossless.
fn webp_quality(state: &WmsState, layers: &[ResolvedLayer]) -> Option<u8> {
    let mut quality: Option<u8> = None;
    for layer in layers {
        let own = state
            .collections
            .get(&layer.collection_id)
            .and_then(CollectionConfig::webp_quality)?;
        quality = Some(quality.map_or(own, |highest| highest.max(own)));
    }
    quality
}

/// The view every layer of a GetMap draws into.
struct Frame {
    /// WGS84 `[west, south, east, north]`, the engine's read window.
    bbox: [f64; 4],
    output_crs: OutputCrs,
    width: u32,
    height: u32,
}

/// One layer of a GetMap, as its render job draws it.
struct LayerRender {
    engine: Arc<dyn MapEngine>,
    paint: Paint,
    /// Its meta-tile key, whose parameter, timestep, run and content
    /// version are the ones the engine draws: the key of the layer drawn
    /// alone, so a layer list shares its layers' cached tiles.
    prefix: ds_render::TileKeyPrefix,
    /// The level it is drawn at, [`ResolvedLayer::elevation`] (the prefix
    /// holds it quantized).
    elevation: Option<f64>,
}

/// Draw every layer of a GetMap, bottom first, each over the image the
/// layers before it made, and encode the result once: `TRANSPARENT` and
/// `BGCOLOR` apply to the whole image, at encode time. Runs inside the
/// render job, which holds the memory for the image of the layers below
/// plus one layer at a time, under the render deadline once per layer. The
/// first failing layer fails the render.
fn render_layers(
    frame: &Frame,
    layers: &[LayerRender],
    tile_cache: &ds_render::TilePixelCache,
    format: ImageFormat,
    background: Option<[u8; 3]>,
) -> Rendered {
    let mut render = MapRender::default();
    // A view wholly outside its CRS, past a pole or a projected box outside
    // the projection, is the empty image without an engine read (WMS 1.3.0
    // §7.3.3.6). Checked before either path: the meta-tile path asks the
    // engine per tile, not through the domain helpers, and its tiles reach
    // past the view (#1089).
    if frame
        .output_crs
        .domain_rows(frame.bbox, frame.height)
        .is_none()
    {
        return Ok((None, render));
    }
    let mut image: Option<LayerImage> = None;
    for layer in layers {
        let (pixels, path) = render_layer(frame, layer, tile_cache)?;
        render.layers.push(path);
        let Some(pixels) = pixels else {
            continue;
        };
        image = Some(match image {
            None => pixels,
            Some(below) => {
                let compose_start = Instant::now();
                let mut below = below.into_rgba();
                ds_render::draw_over(&mut below, &pixels.into_rgba())?;
                render.assemble += compose_start.elapsed();
                LayerImage::Rgba(below)
            }
        });
    }
    let (width, height) = (frame.width, frame.height);
    let encoded = match image {
        None => return Ok((None, render)),
        Some(LayerImage::Rgba(mut rgba)) => {
            ds_render::encode_image(&mut rgba, width, height, format, background.into(), None)?
        }
        // A single meta-tiled layer, assembled as it is encoded.
        Some(LayerImage::Tiled(view)) => {
            let encoded = view.encode(format, background)?;
            render.assemble += encoded.assemble;
            encoded.image
        }
    };
    let rendered = RenderedImage {
        format: encoded.format.as_str(),
        width,
        height,
    };
    render
        .output
        .add_image(rendered, encoded.palette, encoded.encode);
    Ok((Some(encoded.bytes), render))
}

/// One layer's background-free image: meta-tiled for a supported
/// projected CRS, else (or when meta-tiling declines) one direct engine
/// read for the whole view.
fn render_layer(
    frame: &Frame,
    layer: &LayerRender,
    tile_cache: &ds_render::TilePixelCache,
) -> LayerPixels {
    let Frame {
        bbox,
        ref output_crs,
        width,
        height,
    } = *frame;
    let engine = layer.engine.as_ref();
    let prefix = &layer.prefix;
    let (time, reference_time, elevation) = (prefix.time, prefix.reference_time, layer.elevation);
    // Layer parameter (from "collection/param") takes priority over style
    // parameter; for a composite it is the composite's name.
    let parameter = prefix.parameter.as_deref();
    // A composite's bands, in the plane order its spec reads.
    let bands: Vec<&str> = match &layer.paint {
        Paint::Composite(spec) => spec.parameters.iter().map(String::as_str).collect(),
        Paint::Colormap(_) | Paint::Contour(_) => Vec::new(),
    };
    // Bands that share no scan resolve no time (#819): nothing to draw,
    // and nothing to cache under a key that names no timestep.
    if matches!(layer.paint, Paint::Composite(_)) && time.is_none() {
        return Ok((None, RenderPath::Direct(RenderPhases::default())));
    }

    // Direct single-shot render: one get_raster_tile → colorize, or a
    // composite's bands → compose. The engine is asked only for the rows
    // inside the CRS: rows past a pole of a geographic view stay empty, and
    // a view wholly past one is the empty image without an engine read
    // (WMS 1.3.0 §7.3.3.6, #1065).
    let direct = || {
        let mut phases = RenderPhases::default();
        let engine_start = Instant::now();
        let rgba = match &layer.paint {
            Paint::Colormap(colormap) => {
                let Some(tile) = ds_core::map_engine::get_raster_tile_in_domain(
                    engine,
                    bbox,
                    width,
                    height,
                    time,
                    output_crs,
                    parameter,
                    elevation,
                    reference_time,
                )?
                else {
                    return Ok((None, phases));
                };
                phases.add(RenderPhase::Engine, engine_start.elapsed());
                // If every pixel is nodata, skip colorization entirely.
                if tile.is_empty() {
                    return Ok((None, phases));
                }
                let colorize_start = Instant::now();
                let rgba = ds_render::render_tile_rgba(&tile, colormap.as_ref())?;
                phases.add(RenderPhase::Colorize, colorize_start.elapsed());
                rgba
            }
            Paint::Contour(contour) => {
                // The view grown by the lines' margin, through the same
                // domain helper: lines leaving the view meet the next one.
                let plan = contour.plan(bbox, width, height, output_crs);
                let Some(tile) = ds_core::map_engine::get_raster_tile_in_domain(
                    engine,
                    plan.fetch_bbox(),
                    plan.fetch_width(),
                    plan.fetch_height(),
                    time,
                    plan.fetch_crs(),
                    parameter,
                    elevation,
                    reference_time,
                )?
                else {
                    return Ok((None, phases));
                };
                phases.add(RenderPhase::Engine, engine_start.elapsed());
                let draw_start = Instant::now();
                let drawn = contour.draw(&plan, &tile)?;
                phases.add(RenderPhase::Colorize, draw_start.elapsed());
                let Some(rgba) = drawn else {
                    return Ok((None, phases));
                };
                rgba
            }
            Paint::Composite(spec) => {
                // Every band from the one timestep the cache key names
                // (#507).
                let Some(tiles) = ds_core::map_engine::get_raster_tiles_in_domain(
                    engine,
                    bbox,
                    width,
                    height,
                    time,
                    output_crs,
                    &bands,
                    elevation,
                    reference_time,
                )?
                else {
                    return Ok((None, phases));
                };
                phases.add(RenderPhase::Engine, engine_start.elapsed());
                let compose_start = Instant::now();
                let composed = ds_render::render_composite_tiles_rgba(&tiles, spec)?;
                phases.add(RenderPhase::Colorize, compose_start.elapsed());
                let Some(rgba) = composed else {
                    return Ok((None, phases));
                };
                rgba
            }
        };
        Ok::<_, DataServerError>((Some(rgba), phases))
    };

    // Supported projected CRSs: cache 256×256 meta-tiles and resample to
    // the exact viewport (#202). The expensive per-tile work is cached and
    // reused across overlapping fullscreen views; geographic requests
    // render directly. A zero-byte tile cache (`metatile_cache_mb = 0`) is
    // the kill switch: it bypasses meta-tiling so an operator can revert to
    // the direct path via config reload, no redeploy.
    if *output_crs == OutputCrs::Wgs84 || tile_cache.capacity() == 0 {
        return direct()
            .map(|(rgba, phases)| (rgba.map(LayerImage::Rgba), RenderPath::Direct(phases)));
    }
    // Projected output retains its exact metre rectangle; the helper
    // supplies each tile's own OutputCrs and WGS84 source-read envelope to
    // the engine. A composite's tiles cache its composed RGBA.
    let outcome = match &layer.paint {
        Paint::Colormap(colormap) => ds_render::assemble_metatiled(
            bbox,
            output_crs,
            width,
            height,
            prefix,
            colormap.as_ref(),
            tile_cache,
            |tbbox, tw, th, tile_output| {
                engine.get_raster_tile(
                    tbbox,
                    tw,
                    th,
                    time,
                    tile_output,
                    parameter,
                    elevation,
                    reference_time,
                )
            },
        )?,
        Paint::Contour(contour) => ds_render::assemble_metatiled_contours(
            bbox,
            output_crs,
            width,
            height,
            prefix,
            &contour.style,
            contour.fill.as_deref(),
            contour.source_deg,
            tile_cache,
            |tbbox, tw, th, tile_output| {
                engine.get_raster_tile(
                    tbbox,
                    tw,
                    th,
                    time,
                    tile_output,
                    parameter,
                    elevation,
                    reference_time,
                )
            },
        )?,
        Paint::Composite(spec) => ds_render::assemble_metatiled_composite(
            bbox,
            output_crs,
            width,
            height,
            prefix,
            spec,
            tile_cache,
            |tbbox, tw, th, tile_output| {
                engine.get_raster_tiles(
                    tbbox,
                    tw,
                    th,
                    time,
                    tile_output,
                    &bands,
                    elevation,
                    reference_time,
                )
            },
        )?,
    };
    match outcome {
        ds_render::MetaTilePixels::Image { view, stats } => {
            Ok((Some(LayerImage::Tiled(view)), RenderPath::Meta(stats)))
        }
        ds_render::MetaTilePixels::Empty { stats } => Ok((None, RenderPath::MetaEmpty(stats))),
        ds_render::MetaTilePixels::Fallback => direct()
            .map(|(rgba, phases)| (rgba.map(LayerImage::Rgba), RenderPath::Fallback(phases))),
    }
}

/// Log a successful GetMap render that took at least
/// [`SLOW_RENDER_LOG_MS`], so production pinpoints its cost (queue wait vs
/// tile render vs assemble vs encode). One layer's arms stay distinct so a
/// meta render that fell back to direct isn't conflated with a genuine
/// non-meta render; several layers log one line with their totals.
fn log_slow_render(
    render: &MapRender,
    layer: &str,
    sem_wait_ms: u64,
    render_ms: u64,
    (width, height): (u32, u32),
    format: ImageFormat,
) {
    let content_type = format.content_type();
    let phases = render.phases();
    let phase_ms = |phase| phases.get(phase).unwrap_or_default().as_millis() as u64;
    let colorize_ms = phase_ms(RenderPhase::Colorize);
    let palette_ms = phase_ms(RenderPhase::Palette);
    let encode_ms = phase_ms(RenderPhase::Encode);
    let encoded_as = phases.image.map(|image| image.format);
    match render.layers.as_slice() {
        [RenderPath::Meta(s)] => tracing::info!(
            layer,
            sem_wait_ms,
            render_ms,
            tiles = s.tiles,
            misses = s.misses,
            shared = s.shared,
            tile_loop_ms = s.tile_loop.as_millis() as u64,
            colorize_ms,
            assemble_ms = (s.assemble + render.assemble).as_millis() as u64,
            palette_ms,
            encode_ms,
            encoded_as,
            width,
            height,
            format = content_type,
            quality = ?format.quality(),
            "slow WMS meta-tile render"
        ),
        [RenderPath::MetaEmpty(s)] => tracing::info!(
            layer,
            sem_wait_ms,
            render_ms,
            tiles = s.tiles,
            misses = s.misses,
            shared = s.shared,
            tile_loop_ms = s.tile_loop.as_millis() as u64,
            width,
            height,
            format = content_type,
            quality = ?format.quality(),
            "slow WMS meta-tile render (all nodata)"
        ),
        [RenderPath::Fallback(_)] => tracing::info!(
            layer,
            sem_wait_ms,
            render_ms,
            width,
            height,
            format = content_type,
            quality = ?format.quality(),
            "slow WMS render (meta-tiling fell back to direct)"
        ),
        // `Direct` covers geographic output and any request with
        // meta-tiling disabled (metatile_cache_mb = 0), so the label stays
        // generic rather than claiming a CRS. No path at all is a view
        // wholly outside its CRS, which reads nothing.
        [] | [RenderPath::Direct(_)] => tracing::info!(
            layer,
            sem_wait_ms,
            render_ms,
            width,
            height,
            format = content_type,
            quality = ?format.quality(),
            "slow WMS direct render"
        ),
        paths => {
            let meta = paths.iter().filter_map(|path| match path {
                RenderPath::Meta(s) | RenderPath::MetaEmpty(s) => Some(s),
                RenderPath::Fallback(_) | RenderPath::Direct(_) => None,
            });
            let (tiles, misses) = meta.fold((0, 0), |(tiles, misses), s| {
                (tiles + s.tiles, misses + s.misses)
            });
            tracing::info!(
                layer,
                layers = paths.len(),
                sem_wait_ms,
                render_ms,
                tiles,
                misses,
                colorize_ms,
                compose_ms = render.assemble.as_millis() as u64,
                palette_ms,
                encode_ms,
                encoded_as,
                width,
                height,
                format = content_type,
                quality = ?format.quality(),
                "slow WMS multi-layer render"
            )
        }
    }
}

/// The legend image size a GetLegendGraphic asks for: the one function
/// capabilities also reads for its LegendURL size, so the advertised size is
/// the size served.
fn legend_size(query: &WmsQuery) -> (u32, u32) {
    crate::params::legend_size(query.width.as_deref(), query.height.as_deref())
}

/// GetLegendGraphic for an RGB composite layer (#819): the channel list,
/// each channel's bands, range, gamma and unit, with no colour bar. The
/// units are the bands' own, from `info`, the engine's metadata snapshot.
/// Its one style is `default`.
async fn composite_legend(
    query: &WmsQuery,
    layer_name: &str,
    style_name: &str,
    info: &ds_core::map_engine::RasterInfo,
    spec: Arc<CompositeSpec>,
    slots: &Arc<tokio::sync::Semaphore>,
) -> Result<axum::response::Response, WmsError> {
    if style_name != ds_render::COMPOSITE_STYLE {
        return Err(WmsError::StyleNotDefined(format!(
            "Style '{style_name}' not defined for layer '{layer_name}'"
        )));
    }
    let format = crate::params::parse_legend_format(query.format.as_deref())?;
    let units: Vec<Option<String>> = ds_render::composite_units(&spec, info)
        .into_iter()
        .map(|unit| unit.map(str::to_string))
        .collect();
    let format = match format {
        crate::params::LegendFormat::Json => {
            let units: Vec<Option<&str>> = units.iter().map(Option::as_deref).collect();
            let mut response =
                axum::Json(ds_render::composite_legend_json(&spec, &units)).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static(ds_render::LEGEND_CACHE_CONTROL),
            );
            headers.insert(
                header::HeaderName::from_static("x-content-type-options"),
                axum::http::HeaderValue::from_static("nosniff"),
            );
            return Ok(response);
        }
        crate::params::LegendFormat::Image(format) => format,
    };
    let (width, height) = legend_size(query);
    let job = ds_executor::RenderJob::acquire(slots.clone()).await?;
    let legend_bytes = job
        .run(move || {
            let units: Vec<Option<&str>> = units.iter().map(Option::as_deref).collect();
            ds_render::render_composite_legend(&spec, &units, width, height, format)
        })
        .await?
        .map_err(|e| {
            WmsError::Internal(format!(
                "Legend render for layer '{layer_name}' failed: {e}"
            ))
        })?;
    Ok((
        [
            (header::CONTENT_TYPE, format.content_type()),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
            (header::CACHE_CONTROL, ds_render::LEGEND_CACHE_CONTROL),
        ],
        legend_bytes,
    )
        .into_response())
}

impl From<ds_executor::ExecutionError> for WmsError {
    fn from(error: ds_executor::ExecutionError) -> Self {
        match error {
            // A render job's panic or cancellation: its detail is logged
            // once, by `WmsError::into_response`.
            error @ ds_executor::ExecutionError::Task(_) => Self::Internal(error.to_string()),
            _ => Self::ServiceUnavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A render the engine failed.
    fn failed() -> Rendered {
        Err(DataServerError::Engine("source unreachable".into()))
    }

    /// The error tile [`finish_render`] serves for `rendered`.
    fn error_tile(rendered: Rendered, format: ImageFormat) -> CachedRendered {
        match finish_render(rendered, 53, 29, None, format) {
            Ok(Finished::Error(tile, DataServerError::Engine(_))) => tile.unwrap(),
            _ => panic!("an engine error is served as the error tile"),
        }
    }

    /// #1093: during an outage every GetMap fails. Two failed renders of one
    /// size and format share one encode of the error tile (the second gets
    /// the first one's bytes), which is the shared encoder's image of the
    /// red tile in the requested format and quality.
    #[test]
    fn failed_renders_share_one_error_tile_encode() {
        let format = ImageFormat::Webp { quality: 43 };
        let first = error_tile(failed(), format);
        let second = error_tile(failed(), format);
        assert_eq!(
            first.bytes().as_ptr(),
            second.bytes().as_ptr(),
            "the second failure reuses the first one's encode"
        );
        assert_eq!(first.etag(), second.etag());
        let red = [255u8, 0, 0, 100].repeat(53 * 29);
        assert_eq!(
            first.bytes().as_ref(),
            ds_render::encode_webp(&red, 53, 29, 43).unwrap()
        );
        assert_ne!(
            error_tile(failed(), ImageFormat::Png).etag(),
            first.etag(),
            "another format is another encode"
        );
    }

    /// #1375: an error tile's metrics label names why the render failed,
    /// from a bounded set, and the bottom layer's collection. #1476: the
    /// `WmsErrorTiles` alert counts `storage` and `internal`, so those two
    /// are exactly the errors of class `Internal`. Every variant that
    /// reaches a tile (none transient) is listed.
    #[test]
    fn error_tile_reasons_are_a_bounded_set() {
        use DataServerError as E;
        let cases = [
            (E::ReferenceTimeNotFound("run".into()), "not_found"),
            (E::CollectionNotFound("gone".into()), "not_found"),
            (E::LocationNotFound("site".into()), "not_found"),
            (E::FeatureNotFound("cell".into()), "not_found"),
            (E::InvalidParameter("source area".into()), "invalid_request"),
            (E::InvalidDatetime("time".into()), "invalid_request"),
            (E::InvalidBbox("bbox".into()), "invalid_request"),
            (E::QueryTooLarge("cells".into()), "invalid_request"),
            (E::Storage("reset".into()), "storage"),
            (E::Io(std::io::Error::other("eof")), "storage"),
            (E::Engine("decode".into()), "internal"),
            (E::Config("style".into()), "internal"),
            (E::Render("encode".into()), "internal"),
        ];
        for (error, reason) in cases {
            assert!(!error.class().is_transient(), "{error}: the 503, no tile");
            assert_eq!(
                matches!(reason, "storage" | "internal"),
                error.class() == ErrorClass::Internal,
                "{error}: the alert counts exactly the class-Internal errors"
            );
            let tile = ErrorTile::new("radar", &error);
            assert_eq!(
                tile,
                ErrorTile {
                    collection: "radar".into(),
                    reason
                },
                "{error}"
            );
            assert!(ERROR_TILE_REASONS.contains(&tile.reason), "{error}");
        }
    }

    /// Two all-nodata views of one size, background and format share one
    /// encode of the empty image, and keep the render path for the logs.
    #[test]
    fn empty_views_share_one_empty_image_encode() {
        let empty = || {
            let render = MapRender {
                layers: vec![RenderPath::Direct(RenderPhases::default())],
                ..MapRender::default()
            };
            match finish_render(
                Ok((None, render)),
                59,
                31,
                Some([1, 2, 3]),
                ImageFormat::JPEG,
            ) {
                Ok(Finished::Empty(tile, render))
                    if matches!(render.layers[..], [RenderPath::Direct(_)]) =>
                {
                    tile.unwrap()
                }
                _ => panic!("an all-nodata view is served as the empty image"),
            }
        };
        let (first, second) = (empty(), empty());
        assert_eq!(first.bytes().as_ptr(), second.bytes().as_ptr());
        assert!(first.bytes().starts_with(&[0xFF, 0xD8, 0xFF]), "a JPEG");
    }

    /// A shed or timed-out render stays its own 503 error, with no image.
    #[test]
    fn shed_and_timed_out_renders_stay_the_503_error() {
        assert!(matches!(
            finish_render(
                Err(DataServerError::ResourceExhausted),
                8,
                8,
                None,
                ImageFormat::Png
            ),
            Err(DataServerError::ResourceExhausted)
        ));
        assert!(matches!(
            finish_render(
                Err(DataServerError::DeadlineExceeded),
                8,
                8,
                None,
                ImageFormat::Png
            ),
            Err(DataServerError::DeadlineExceeded)
        ));
    }

    /// A populated render is served as rendered, its ETag over its bytes.
    #[test]
    fn a_populated_render_is_served_as_rendered() {
        let view = Ok((Some(vec![1, 2, 3]), MapRender::default()));
        match finish_render(view, 8, 8, None, ImageFormat::Png) {
            Ok(Finished::Image(image, _)) => {
                let expected = CachedRendered::new(bytes::Bytes::from_static(&[1, 2, 3]));
                assert_eq!(image.bytes(), expected.bytes());
                assert_eq!(image.etag(), expected.etag());
            }
            _ => panic!("a populated render is served as rendered"),
        }
    }
}
