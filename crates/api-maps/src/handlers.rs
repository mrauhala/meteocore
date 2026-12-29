use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use api_common::map_frame::MapCrs;
use api_common::subset;
use arc_swap::ArcSwap;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Extension;
use axum::Json;
use serde_json::json;

use api_common::workbench::Surface;
use api_common::{collection_url, mounts, rel, JsonQuery, Mount};
use ds_core::config::CollectionConfig;
use ds_core::discovery::Discovery;
use ds_core::error::DataServerError;
use ds_core::map_engine::{MapEngine, RasterInfo};
use ds_executor::{RenderOutcome, RenderPhase, RenderPhases, RenderTiming, RenderedImage};
use ds_render::{CacheKey, CachedRendered, ColorMap, CompositeSpec, RenderedCache, StyleInfo};

use crate::error::MapsError;
use crate::params::{self, LegendFormat, LegendQueryParams, MapQueryParams, MapRequest};

/// Shared state for the OGC API Maps service.
#[derive(Clone)]
pub struct MapsState {
    pub engines: HashMap<String, Arc<dyn MapEngine>>,
    pub collections: HashMap<String, CollectionConfig>,
    /// What collection descriptions read beyond their configs: the WIS2
    /// discovery catalogue (#1356).
    pub discovery: Discovery,
    /// Map of collection_id -> style_name -> StyleInfo.
    pub styles: HashMap<String, HashMap<String, StyleInfo>>,
    pub render_semaphore: Arc<tokio::sync::Semaphore>,
    pub rendered_cache: Arc<RenderedCache>,
    /// Static fallback base URL for absolute links. Used as-is unless
    /// `trust_proxy_headers` resolves a per-request value.
    pub base_url: String,
    /// Honour reverse-proxy forwarding headers when generating self-links (#12).
    pub trust_proxy_headers: ds_core::proxy::TrustedProxyHeaders,
    /// Collections the Tiles service renders as map tiles. The `tilesets-map`
    /// link is advertised only for these, so it never names a tileset list
    /// that does not exist (`apis` alone cannot tell, #789).
    pub map_tileset_ids: HashSet<String>,
}

pub type AppState = Arc<ArcSwap<MapsState>>;

/// Resolve the absolute base URL for the current request, honouring reverse-proxy
/// forwarding headers when `trust_proxy_headers` is enabled (#12).
pub(crate) fn request_base_url(state: &MapsState, headers: &HeaderMap) -> String {
    api_common::request_base_url(&state.base_url, state.trust_proxy_headers, headers)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn lookup_engine<'a>(
    state: &'a MapsState,
    id: &str,
) -> Result<(&'a Arc<dyn MapEngine>, &'a CollectionConfig), MapsError> {
    let engine = state
        .engines
        .get(id)
        .ok_or_else(|| MapsError::NotFound(format!("Collection '{id}' not found")))?;
    let config = state
        .collections
        .get(id)
        .ok_or_else(|| MapsError::Internal("Collection config missing".into()))?;
    Ok((engine, config))
}

/// The style `style` a request on `collection_id` draws with, and the
/// parameter it draws: [`ds_render::resolve_layer_style`], the resolution
/// WMS and Tiles share, with this API's errors. A `parameter-name` styles
/// from that parameter's own layer, and a request without one from the
/// default parameter's, where it has one (#1133, #1160), so the default
/// parameter draws as it does when named.
fn layer_style<'a>(
    styles: &'a HashMap<String, HashMap<String, StyleInfo>>,
    collection_id: &str,
    parameter: Option<&'a str>,
    info: &'a RasterInfo,
    style: &str,
) -> Result<ds_render::LayerStyle<'a>, MapsError> {
    ds_render::resolve_layer_style(styles, collection_id, parameter, Some(info), style).map_err(
        |error| match error {
            ds_render::LayerStyleError::UnknownLayer => {
                MapsError::NotFound(format!("Collection '{collection_id}' not found"))
            }
            ds_render::LayerStyleError::UnknownStyle(offered) => MapsError::NotFound(format!(
                "Style '{style}' not found for collection '{collection_id}'. Available: {}",
                offered.keys().cloned().collect::<Vec<_>>().join(", ")
            )),
        },
    )
}

/// How a map render turns engine output into pixels.
enum Paint {
    /// One parameter through its style's colormap.
    Colormap(Arc<dyn ColorMap>),
    /// One parameter's contour lines (#1378), over the style's colormap
    /// when it has a fill: read grown by the lines' margin, traced and
    /// drawn by `ds_render::ContourPlan`.
    Contour(ds_render::ContourPaint),
    /// An RGB composite (#819): its bands from `get_raster_tiles`, composed
    /// by its channels. It has one style, `default`.
    Composite(Arc<CompositeSpec>),
}

/// The RGB composite `parameter-name` names, when the engine serves one
/// (#819).
fn composite_parameter(
    engine: &dyn MapEngine,
    parameter: Option<&str>,
) -> Option<Arc<CompositeSpec>> {
    let name = parameter?;
    engine
        .composites()
        .iter()
        .find(|c| c.name == name)
        .map(|def| Arc::new(CompositeSpec::from(def)))
}

/// Reject a `parameter-name` the collection does not serve: neither a
/// parameter nor an RGB composite. A collection without a parameter list
/// has one parameter and ignores the name, matching `get_raster_tile`.
/// The message lists the valid names in order, so it is deterministic.
fn check_parameter_name(
    engine: &dyn MapEngine,
    info: &RasterInfo,
    collection_id: &str,
    parameter: Option<&str>,
) -> Result<(), MapsError> {
    let Some(pname) = parameter else {
        return Ok(());
    };
    if info.parameters.is_empty() || info.parameters.iter().any(|p| p.name == pname) {
        return Ok(());
    }
    let composites = engine.composites();
    if composites.iter().any(|c| c.name == pname) {
        return Ok(());
    }
    let mut supported: Vec<&str> = info
        .parameters
        .iter()
        .map(|p| p.name.as_str())
        .chain(composites.iter().map(|c| c.name.as_str()))
        .collect();
    supported.sort_unstable();
    Err(MapsError::BadRequest(format!(
        "parameter-name '{pname}' is not available for collection '{collection_id}'. \
         Available: {}",
        supported.join(", ")
    )))
}

/// The 404 for a style other than `default` on an RGB composite.
fn composite_style_not_found(collection_id: &str, composite: &str, style: &str) -> MapsError {
    MapsError::NotFound(format!(
        "Style '{style}' not found for parameter '{composite}' of collection \
         '{collection_id}'. Available: {}",
        ds_render::COMPOSITE_STYLE
    ))
}

/// Cache-Control header value: `immutable` (24 h) only for a `pinned` frame,
/// an instant the engine draws exactly ([`subset::is_exact_time`]) from a
/// fixed run ([`subset::is_fixed_run`]), over content it never revises
/// (`content_version == 0`). Everything else gets 60 s + revalidation, so a
/// browser/CDN holding an image the URL no longer means asks again: "latest"
/// and intervals, an instant snapped to another timestep (#1415), a `time`
/// the engine has nothing to render for yet (resolved to `None`: its catalog
/// is still empty after a start or reload), a valid time of an engine that
/// retains runs, which Maps never names, so a newer run re-covers it (#1421),
/// and in-place-revised content (a push-fed alert set, a lightning frame
/// strikes can still land in).
fn cache_control_value(pinned: bool, content_version: u64) -> &'static str {
    if pinned && content_version == 0 {
        "public, max-age=86400, immutable"
    } else {
        "public, max-age=60, must-revalidate"
    }
}

/// Resolve the requested representation from `?f=` + the `Accept` header.
fn negotiate(f: Option<&str>, headers: &HeaderMap) -> Result<ds_core::html::Wanted, MapsError> {
    let accept = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok());
    ds_core::html::negotiate(f, accept).map_err(|e| MapsError::BadRequest(e.to_string()))
}

/// Tag a content-negotiated response with `Vary: Accept` so shared caches
/// don't serve the JSON body to a client that asked for HTML (or vice versa).
fn with_vary(mut resp: Response) -> Response {
    // `append` (not `insert`) so a `Vary` set upstream (e.g. compression's
    // `Vary: Accept-Encoding`) isn't clobbered.
    resp.headers_mut().append(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("accept"),
    );
    resp
}

/// The link entries advertised for one style: the styled-map endpoint and the
/// machine-readable legend. One builder so the `/collections/{id}` and
/// `/collections/{id}/styles` representations can't drift. `root` is the
/// absolute API root (base URL + mount).
///
/// Relations are the registered OGC ones only (Maps Req 53 styled-map links,
/// the legend recommendation): the short `map`/`legend` forms were dropped once
/// no client depended on them (a bare unregistered relation type is not an
/// RFC 8288 extension relation). A style only `parameter`'s layer offers
/// names it as `parameter-name`, without which it is not drawn.
///
/// The collection id and style name are percent-encoded path segments
/// (#1517): either may hold any
/// other character, and a style named `a/b` or `a#b`
/// would otherwise name another resource.
fn style_links_for(
    collection_id: &str,
    style_name: &str,
    parameter: Option<&str>,
    root: &str,
) -> serde_json::Value {
    use api_common::workbench::path_segment;
    let query = parameter
        .map(|p| format!("?parameter-name={}", path_segment(p)))
        .unwrap_or_default();
    let style = format!(
        "{}/styles/{}",
        collection_url(root, collection_id),
        path_segment(style_name)
    );
    let map = format!("{style}/map{query}");
    let legend = format!("{style}/legend{query}");
    json!([
        {"href": map, "rel": rel::MAP, "type": "image/png"},
        {"href": legend, "rel": rel::LEGEND, "type": "application/json"}
    ])
}

/// The style list of a collection (`styles` of its description and of
/// `…/styles`): every style its own layer offers, then those only some of
/// its parameter layers offer, with a `parameters` member naming them and
/// links naming the first ([`ds_render::collection_style_offers`]), such as
/// a parameter's built-in `contours` (#1378).
fn style_list(
    collection_id: &str,
    styles: &HashMap<String, HashMap<String, StyleInfo>>,
    info: &ds_core::map_engine::RasterInfo,
    root: &str,
) -> Vec<serde_json::Value> {
    ds_render::collection_style_offers(styles, collection_id, Some(info))
        .into_iter()
        .map(|offer| {
            let name = &offer.style.name;
            let mut entry = json!({
                "id": name,
                "title": offer.title,
                "links": style_links_for(collection_id, name, offer.parameters.first().copied(), root),
            });
            if !offer.parameters.is_empty() {
                entry["parameters"] = json!(offer.parameters);
            }
            entry
        })
        .collect()
}

/// Maps' description of a collection: its standard fields and data-access
/// links (map, styles), without the `self` link. Shared by the per-API
/// service and the shared OGC API root (#789).
pub(crate) fn collection_parts(
    config: &CollectionConfig,
    engine: &dyn MapEngine,
    info: &ds_core::map_engine::RasterInfo,
    styles: &HashMap<String, HashMap<String, StyleInfo>>,
    root: &str,
) -> (
    serde_json::Map<String, serde_json::Value>,
    Vec<serde_json::Value>,
) {
    // Every CRS a map renders in, and `bbox-crs`/`subset-crs`/`center-crs`
    // accept.
    let crs_uris = MapCrs::uris();

    let style_list = style_list(&config.id, styles, info, root);

    let collection = collection_url(root, &config.id);
    let links = vec![
        // The registered relation Maps Req 46 requires (and the Maps test
        // suite looks for); `…/styles` is the Styles draft's.
        json!({
            "href": format!("{collection}/map"),
            "rel": rel::MAP,
            "type": "image/png",
            "title": "Map"
        }),
        json!({
            "href": format!("{collection}/styles"),
            "rel": rel::STYLES,
            "type": "application/json",
            "title": "Styles"
        }),
    ];

    let mut fields = serde_json::Map::new();
    fields.insert("dataType".into(), json!("map"));
    fields.insert("crs".into(), json!(crs_uris));
    fields.insert("styles".into(), json!(style_list));
    // The valid `parameter-name` values of the map routes (#279).
    if let Some(parameters) =
        api_common::parameter_names(info, &engine.composites(), |p| engine.parameter_times(p))
    {
        fields.insert(api_common::PARAMETER_NAMES.into(), parameters);
    }
    // Only advertise `storageCrs` when the native CRS has a stable OGC URI.
    // Engines label projected/rotated grids with internal names ("TM",
    // "LAEA", "projected", "rotated_ll", …) that have no URI; emitting CRS84
    // for those would mislabel the storage grid, so omit it instead.
    if let Some(storage_crs) = ds_core::geo::native_crs_uri(&info.native_crs) {
        fields.insert("storageCrs".into(), json!(storage_crs));
    }
    if let Some(extent) = build_extent(info) {
        fields.insert("extent".into(), extent);
    }
    (fields, links)
}

/// The collection document of `config`, with its styles, map tilesets and
/// discovery as `state` holds them.
fn build_collection_metadata(
    state: &MapsState,
    config: &CollectionConfig,
    engine: &dyn MapEngine,
    info: &ds_core::map_engine::RasterInfo,
    base_url: &str,
    root: &str,
) -> serde_json::Value {
    let (fields, access) = collection_parts(config, engine, info, &state.styles, root);
    let mut links = vec![json!({
        "href": collection_url(root, &config.id),
        "rel": "self",
        "type": "application/json",
        "title": config.title
    })];
    links.extend(access);

    // Map tilesets — rendered (raster) tiles are an OGC API Maps "map
    // tileset", discoverable from the maps collection via the `tilesets-map`
    // relation. Only advertise it when the Tiles service actually registered
    // this collection for raster tiles (the per-API `/tiles` router serves it).
    if state.map_tileset_ids.contains(&config.id) {
        links.push(json!({
            "href": format!("{}/tiles", collection_url(&format!("{base_url}{}", mounts::TILES), &config.id)),
            "rel": rel::TILESETS_MAP,
            "type": "application/json",
            "title": "Map tilesets"
        }));
    }

    api_common::collection_metadata(
        config,
        &state.discovery,
        serde_json::Value::Object(fields),
        links,
    )
}

/// Build the OGC API Common Part 2 `extent` object (spatial, temporal,
/// vertical, and the model runs as `reference_time` when the collection
/// retains them, #337) including the `grid` resolution descriptors. Returns
/// `None` when the collection advertises no spatial, temporal, or vertical
/// extent.
///
/// The assembly lives in `ds_core::ogc_extent` so Maps, Tiles, and Features
/// share one definition (issue #263).
fn build_extent(info: &ds_core::map_engine::RasterInfo) -> Option<serde_json::Value> {
    let extent = ds_core::ogc_extent::raster_extent(info)?;
    Some(serde_json::to_value(extent).expect("Extent serializes to JSON"))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// GET {mount}/ — Landing page
pub async fn landing_page(
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    JsonQuery(fp): JsonQuery<ds_core::html::FormatParams>,
    headers: HeaderMap,
) -> Result<Response, MapsError> {
    use ds_core::html::{LinkView, Wanted};
    let wanted = negotiate(fp.f.as_deref(), &headers)?;
    let state = state.load_full();
    let base = &request_base_url(&state, &headers);
    let root = &mount.root(base);
    let title = "MeteoCore - Maps";
    let description = "Metocean Data Server — OGC API Maps";
    // (href, rel, type, title) — one source for both representations.
    let links = [
        (
            format!("{root}/"),
            "self",
            "application/json",
            "This document",
        ),
        (
            format!("{root}/api"),
            "service-desc",
            "application/vnd.oai.openapi+json;version=3.0",
            "API definition",
        ),
        (
            format!("{root}/api/docs"),
            "service-doc",
            "text/html",
            "API documentation",
        ),
        (
            format!("{root}/conformance"),
            "conformance",
            "application/json",
            "Conformance classes",
        ),
        (
            format!("{root}/conformance"),
            rel::CONFORMANCE,
            "application/json",
            "Conformance classes",
        ),
        (
            format!("{root}/collections"),
            "data",
            "application/json",
            "Collections",
        ),
        (
            format!("{root}/collections"),
            rel::DATA,
            "application/json",
            "Collections",
        ),
    ];
    Ok(with_vary(match wanted {
        Wanted::Json => {
            let mut json_links: Vec<_> = links
                .iter()
                .map(|(h, r, t, ti)| json!({ "href": h, "rel": r, "type": t, "title": ti }))
                .collect();
            json_links.push(api_common::html_landing_link(&format!("{root}/")));
            Json(json!({ "title": title, "description": description, "links": json_links }))
                .into_response()
        }
        Wanted::Html => {
            let mut views: Vec<LinkView> = links
                .iter()
                .map(|(h, r, t, ti)| LinkView::new(h.clone(), *r, Some(ti)).with_type(*t))
                .collect();
            // rel="alternate" to the JSON representation (parity with the
            // collection-detail HTML page).
            views.push(
                LinkView::new(
                    format!("{root}/?f=json"),
                    "alternate",
                    Some("This document as JSON"),
                )
                .with_type("application/json"),
            );
            Html(api_common::workbench::landing_html(
                Surface {
                    base,
                    root,
                    api: "maps",
                },
                title,
                description,
                &views,
            ))
            .into_response()
        }
    }))
}

/// OpenAPI `f` (output-format) query parameter, shared by the content-negotiated
/// metadata endpoints (landing, conformance, collections, collection detail).
fn format_parameter() -> serde_json::Value {
    json!({"name": "f", "in": "query", "required": false, "schema": {"type": "string", "enum": ["json", "html"]},
           "description": "Output format. 'json' (default) or 'html'; overrides the Accept header."})
}

/// The query parameters of both map routes, in the order Swagger UI lists
/// them: [`params::MAP_PARAMETERS`], the list the handlers accept, so the
/// documented and the accepted set are one.
fn map_parameters() -> Vec<serde_json::Value> {
    params::MAP_PARAMETERS
        .iter()
        .map(|&name| {
            if name == "datetime" {
                MAP_DATETIME
            } else {
                name
            }
        })
        .map(|name| json!({"$ref": format!("#/components/parameters/{name}")}))
        .collect()
}

/// Maps' `datetime` component. It differs from Tiles' instant-only
/// `datetime`, and the shared root keeps one component per name.
const MAP_DATETIME: &str = "map-datetime";

/// The responses of both map routes, with the headers of
/// `/req/core/map-response`.
fn map_responses(not_found: &str) -> serde_json::Value {
    let binary = json!({"schema": {"type": "string", "format": "binary"}});
    json!({
        "200": {
            "description": "Map image",
            "headers": {
                "Content-Crs": {
                    "description": "URI of the CRS the map is rendered in",
                    "schema": {"type": "string"}
                },
                "Content-Bbox": {
                    "description": "The rendered map's lower-left and upper-right corners in its CRS, in the CRS's axis order, comma-separated. A geographic box crossing the antimeridian has its first longitude larger than its second.",
                    "schema": {"type": "string"}
                },
                "Content-Datetime": {
                    "description": "The instant rendered (RFC 3339, UTC), on collections with a temporal extent",
                    "schema": {"type": "string"}
                }
            },
            "content": {
                "image/png": binary,
                "image/jpeg": binary,
                "image/webp": binary
            }
        },
        "400": {"description": "Bad request"},
        "404": {"description": not_found},
        "500": {"description": "Server error"}
    })
}

/// Per-collection OpenAPI paths (detail, map, styles, styled map, legend),
/// keyed below the mount `m`.
pub(crate) fn collection_openapi_paths(
    state: &MapsState,
    m: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut collection_paths = json!({});
    for config in state.collections.values() {
        let id = &config.id;

        // GET {mount}/collections/{id}
        let detail_path = collection_url(m, id);
        collection_paths[&detail_path] = json!({
            "get": {
                "summary": format!("Get {} collection metadata", config.title),
                "operationId": format!("getCollection_{id}"),
                "tags": [id],
                "parameters": [format_parameter()],
                "responses": {
                    "200": {"description": "Collection metadata"},
                    "400": api_common::format_error_response(),
                    "404": {"description": "Collection not found"}
                }
            }
        });

        // GET {mount}/collections/{id}/map
        let map_path = format!("{detail_path}/map");
        collection_paths[&map_path] = json!({
            "get": {
                "summary": format!("Get map for {}", config.title),
                "operationId": format!("getMap_{id}"),
                "tags": [id],
                "parameters": map_parameters(),
                "responses": map_responses("Collection not found, or no data for the requested time or subset")
            }
        });

        // GET {mount}/collections/{id}/styles
        let styles_path = format!("{detail_path}/styles");
        collection_paths[&styles_path] = json!({
            "get": {
                "summary": format!("List styles for {}", config.title),
                "operationId": format!("getStyles_{id}"),
                "tags": [id],
                "responses": {
                    "200": {
                        "description": "List of styles",
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/styleList"}
                            }
                        }
                    },
                    "404": {"description": "Collection not found"},
                    "500": {"description": "Server error"}
                }
            }
        });
        api_common::errors::declare_json_only(&mut collection_paths[&styles_path]);

        // GET {mount}/collections/{id}/styles/{styleId}/map
        let styled_map_path = format!("{detail_path}/styles/{{styleId}}/map");
        let styled_parameters: Vec<serde_json::Value> = std::iter::once(json!({
            "name": "styleId",
            "in": "path",
            "required": true,
            "schema": {"type": "string"},
            "description": "Style identifier"
        }))
        .chain(map_parameters())
        .collect();
        collection_paths[&styled_map_path] = json!({
            "get": {
                "summary": format!("Get styled map for {}", config.title),
                "operationId": format!("getStyledMap_{id}"),
                "tags": [id],
                "parameters": styled_parameters,
                "responses": map_responses("Collection or style not found, or no data for the requested time or subset")
            }
        });

        // GET {mount}/collections/{id}/styles/{styleId}/legend
        let legend_path = format!("{detail_path}/styles/{{styleId}}/legend");
        collection_paths[&legend_path] = json!({
            "get": {
                "summary": format!("Get style legend for {}", config.title),
                "operationId": format!("getStyleLegend_{id}"),
                "tags": [id],
                "parameters": [
                    {
                        "name": "styleId",
                        "in": "path",
                        "required": true,
                        "schema": {"type": "string"},
                        "description": "Style identifier"
                    },
                    {
                        "name": "f",
                        "in": "query",
                        "required": false,
                        "schema": {"type": "string", "default": "json", "enum": ["json", "application/json", "png", "image/png"]},
                        "description": "Legend representation: the machine-readable description (default) or a rendered legend image."
                    },
                    {
                        "name": "parameter-name",
                        "in": "query",
                        "required": false,
                        "schema": {"type": "string"},
                        "description": "Describe the style of this parameter's layer, matching `parameter-name` on the map routes. Falls back to the collection-level style when the collection has no per-parameter layer."
                    }
                ],
                "responses": {
                    "200": {
                        "description": "Legend description or image",
                        "content": {
                            "application/json": {
                                "schema": {"$ref": "#/components/schemas/legend"}
                            },
                            "image/png": {
                                "schema": {"type": "string", "format": "binary"}
                            }
                        }
                    },
                    "400": {"description": "Bad request"},
                    "404": {"description": "Collection or style not found"},
                    "500": {"description": "Server error"}
                }
            }
        });
    }

    match collection_paths {
        serde_json::Value::Object(paths) => paths,
        _ => serde_json::Map::new(),
    }
}

/// OpenAPI components (parameters, schemas) referenced by the Maps paths.
pub(crate) fn openapi_components() -> serde_json::Value {
    let mut components = json!({
        "parameters": {
            // The standard's own OpenAPI fragments (OGC 20-058 requirement
            // texts; `subset` and `center` from its building blocks), copied
            // verbatim, each description followed by this server's rules.
            "bbox": {
                "name": "bbox",
                "in": "query",
                "description": "Bounding box of the rendered map. The bounding box is provided as four or six coordinates\n\n* Lower left corner, coordinate axis 1\n* Lower left corner, coordinate axis 2\n* Minimum value, coordinate axis 3 (optional)\n* Upper right corner, coordinate axis 1\n* Upper right corner, coordinate axis 2\n* Maximum value, coordinate axis 3 (optional)\n\nThe coordinate reference system and axis order of the values are indicated in the `bbox-crs` parameter or if the parameter is missing in https://www.opengis.net/def/crs/OGC/1.3/CRS84\n\nThis server's maps are two-dimensional: give four values. For WGS 84 longitude/latitude the values are in most cases the sequence of minimum longitude, minimum latitude, maximum longitude and maximum latitude. However, in cases where the box spans the antimeridian the first value (west-most box edge) is larger than the third value (east-most box edge). Not with `center` or a spatial `subset` (400). Without `bbox`, `center` or a spatial `subset` the map covers the collection's whole spatial extent.",
                "required": false,
                "schema": {
                    "type": "array",
                    "oneOf": [
                        {"minItems": 4, "maxItems": 4},
                        {"minItems": 6, "maxItems": 6}
                    ],
                    "items": {"type": "number", "format": "double"}
                },
                "style": "form",
                "explode": false
            },
            "bbox-crs": {
                "name": "bbox-crs",
                "in": "query",
                "description": "A URI (or safe CURIE) of the coordinate reference system for the coordinates specified in the `bbox` parameter. The valid values are [OGC:CRS84], the native (storage) CRS (if different), or the output `crs` (if specified).\n\nThis server accepts every CRS a collection lists in `crs`, as URI, safe CURIE or short identifier (`CRS:84`, `EPSG:3857`, …); the values follow the CRS's axis order (EPSG:4326 latitude first, EPSG:3035 northing first). Ignored without `bbox`.",
                "required": false,
                "schema": {"type": "string"},
                "example": "https://www.opengis.net/def/crs/OGC/1.3/CRS84"
            },
            "subset": {
                "name": "subset",
                "in": "query",
                "description": "Retrieve only part of the data by slicing or trimming along one or more axis\nFor trimming: {axisAbbrev}({low}:{high}) (preserves dimensionality)\nFor slicing:  {axisAbbrev}({value})      (reduces dimensionality)\nAn asterisk (`*`) can be used instead of {low} or {high} to indicate the minimum/maximum value.\nFor a temporal dimension, a single asterisk can be used to indicate the high value.\nSupport for `*` is required for time, but optional for spatial and other dimensions.\n\nAxes: `Lon` and `Lat` (also `Long`, `Longitude`, `Latitude`) in a geographic `subset-crs`, `E` and `N` (also `X`, `Easting`, `Y`, `Northing`) in a projected one, each trimmed with an interval; `*` is the collection extent's edge, and an axis left out keeps the extent. A `Lon` low greater than its high crosses the antimeridian. `time` (also `t`) takes double-quoted RFC 3339 values or the partial forms `yyyy`, `yyyy-mm`, `yyyy-mm-dd`, `yyyy-mm-ddThhZ` and `yyyy-mm-ddThh:mmZ`: an instant is snapped like `datetime`, an interval, a partial value or `*` renders the latest time inside it. `reference_time`, on a collection whose `extent` has a `reference_time` dimension, selects its model run: one double-quoted RFC 3339 run of that dimension, the run's EDR instance id, or `*` for the latest run, as omitting it is. A named run is drawn exactly, the latest included: the time is one of that run's own valid times, by default its latest, an instant inside the run snaps to one of its steps, and an instant outside it or an interval holding none of them is a 404. With `*` or no run, the run is the one the collection draws the time from, an older one where the newest lacks it. A run the collection does not have is a 404; an interval of runs, or the axis on a collection without runs, a 400. Any other axis is a 400; an interval entirely outside its axis' valid values, or holding no time, a 404. Spatial axes not with `bbox` or `center`, `time` not with `datetime` (400). Examples: `subset=Lon(19:32),Lat(59:70)`, `subset=reference_time(\"2026-10-01T06:00:00Z\")`.",
                "style": "form",
                "explode": false,
                "required": false,
                "schema": {
                    "type": "array",
                    "items": {"type": "string"}
                }
            },
            "subset-crs": {
                "name": "subset-crs",
                "in": "query",
                "description": "A URI (or safe CURIE) of the coordinate reference system for the coordinates specified in the `subset` parameter. The valid values are [OGC:CRS84], the native (storage) CRS (if different), or the output `crs` (if specified).\n\nThis server accepts every CRS a collection lists in `crs`, as URI, safe CURIE or short identifier. Ignored without a spatial `subset` axis.",
                "required": false,
                "schema": {"type": "string"},
                "example": "https://www.opengis.net/def/crs/OGC/1.3/CRS84"
            },
            "center": {
                "name": "center",
                "in": "query",
                "description": "Coordinates of center point for subsetting, in conjunction with the `width` and/or `height` parameters, taking into consideration the scale and display resolution of the map. The center coordinates are comma-separated and interpreted as [ogc:CRS84], unless the `center-crs` parameter specifies otherwise.\n\nThe coordinates follow the `center-crs` axis order. Without `scale-denominator` the map is at the collection's native resolution. An omitted `width` or `height` is the other's value, both omitted 1024. Not with `bbox` or a spatial `subset` (400).",
                "required": false,
                "style": "form",
                "explode": false,
                "schema": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 2,
                    "items": {"type": "number"}
                }
            },
            "center-crs": {
                "name": "center-crs",
                "in": "query",
                "description": "A URI (or safe CURIE) of the coordinate reference system for the coordinates specified in the `center` parameter. The valid values are [OGC:CRS84], the native (storage) CRS (if different), or the output `crs` (if specified).\n\nThis server accepts every CRS a collection lists in `crs`, as URI, safe CURIE or short identifier. Ignored without `center`.",
                "required": false,
                "schema": {"type": "string"},
                "example": "https://www.opengis.net/def/crs/OGC/1.3/CRS84"
            },
            "width": {
                "name": "width",
                "in": "query",
                "description": "Width of the viewport in pixel units to present the response (the map subset).\n\nA positive integer up to 8000, and `width` × `height` up to 64000000. Omitted over an area (`bbox`, a spatial `subset` or the collection's extent): the width that keeps pixels square, 1024 for the longer side when `height` is omitted too, or the width `scale-denominator` gives. With `center`, or `scale-denominator` and no area, it sets the map's extent at that scale; omitted, it is `height`'s value, else 1024.",
                "required": false,
                "style": "form",
                "schema": {"type": "number", "maximum": 8000}
            },
            "height": {
                "name": "height",
                "in": "query",
                "description": "Height of the viewport in pixel units to present the response (the map subset).\n\nA positive integer up to 8000, and `width` × `height` up to 64000000. Omitted over an area (`bbox`, a spatial `subset` or the collection's extent): the height that keeps pixels square, 1024 for the longer side when `width` is omitted too, or the height `scale-denominator` gives. With `center`, or `scale-denominator` and no area, it sets the map's extent at that scale; omitted, it is `width`'s value, else 1024.",
                "required": false,
                "style": "form",
                "schema": {"type": "number", "maximum": 8000}
            },
            "scale-denominator": {
                "name": "scale-denominator",
                "in": "query",
                "description": "Number of units in the real-world corresponding to one such unit on the display.\n\nA positive number, on the standard 0.28 mm pixel: one pixel spans `scale-denominator` × 0.28 mm on the ground at the map's centre (ground metres, not CRS units). With `bbox` or a spatial `subset` it sets the map's size, and is a 400 together with `width` or `height`; otherwise it sets the map's extent around `center`, or the centre of the collection's extent.",
                "required": false,
                "style": "form",
                "schema": {"type": "number"}
            },
            "crs": {
                "name": "crs",
                "in": "query",
                "description": "A coordinate reference system of the map response. A list of all supported CRS values can be found under the collection metadata.\n\nA URI the collection lists in `crs`, its safe CURIE, or a short identifier: `CRS:84`, `EPSG:4326`, `EPSG:3857`, `EPSG:3067`, `EPSG:3035`. Default: the collection's `storageCrs` when it is one of these, else CRS84. `Content-Crs` names the CRS of the response.",
                "required": false,
                "schema": {"type": "string"},
                "example": "https://www.opengis.net/def/crs/OGC/1.3/CRS84"
            },
            "map-datetime": {
                "name": "datetime",
                "in": "query",
                "description": "Either a date-time or an interval. Date and time expressions adhere to RFC 3339, section 5.6. Intervals may be bounded or half-bounded (double-dots at start or end).\n\nAn instant is snapped to an available time step; an interval renders the latest time step inside it, and is a 404 when it holds none. Without `datetime` or a `time` subset the map shows the collection's default (normally latest) time, or the latest time of the model run a `reference_time` subset names; with a named run, an instant outside it is a 404. `Content-Datetime` reports the instant rendered. Not with `subset=time(…)` (400). Examples: `2018-02-12T23:20:50Z`, `2018-02-12T00:00:00Z/2018-03-18T12:31:12Z`, `2018-02-12T00:00:00Z/..`.",
                "required": false,
                "schema": {"type": "string"},
                "style": "form",
                "explode": false
            },
            "f": {
                "name": "f",
                "in": "query",
                "required": false,
                "schema": {
                    "type": "string",
                    "default": "image/png",
                    "enum": ["image/png", "image/jpeg", "image/webp"]
                },
                "description": "Output format. `image/png` auto-emits an 8-bit indexed-palette PNG (~3–4× smaller) for colormap-rendered layers; falls back to 32-bit RGBA above 256 distinct colours."
            },
            "elevation": {
                "name": "elevation",
                "in": "query",
                "required": false,
                "schema": {"type": "number"},
                "description": "Vertical level (e.g. radar elevation angle). Only valid for collections with a vertical dimension."
            },
            "quality": api_common::quality_parameter(ds_render::DEFAULT_JPEG_QUALITY),
            "parameter-name": api_common::parameter_name_parameter()
        },
        "schemas": {
            "styleList": {
                "type": "object",
                "properties": {
                    "styles": {
                        "type": "array",
                        "items": {"$ref": "#/components/schemas/style"}
                    },
                    "links": {"type": "array", "items": {"$ref": "#/components/schemas/link"}}
                }
            },
            "style": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "title": {"type": "string"},
                    "parameters": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "The parameter-name values the style is drawn with, for a style only those parameters offer (a parameter's built-in `contours`). Absent: every request may name it."
                    },
                    "links": {"type": "array", "items": {"$ref": "#/components/schemas/link"}}
                }
            },
            "legend": api_common::legend_schema(),
            "link": {
                "type": "object",
                "required": ["href"],
                "properties": {
                    "href": {"type": "string"},
                    "rel": {"type": "string"},
                    "type": {"type": "string"},
                    "title": {"type": "string"}
                }
            }
        }
    });
    // The Background parameters, one definition with map tiles' (#894).
    if let Some(parameters) = components["parameters"].as_object_mut() {
        parameters.extend(api_common::background_parameters());
    }
    components
}

/// GET {mount}/api — OpenAPI 3.0.3 definition. Path keys include the mount.
pub async fn api_definition(
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let state = state.load_full();
    let m = mount.0;
    let collection_paths = serde_json::Value::Object(collection_openapi_paths(&state, m));
    let mut paths = json!({
        format!("{m}/"): {
            "get": {
                "summary": "Landing page",
                "operationId": "getLandingPage",
                "tags": [api_common::openapi_tags::DISCOVERY],
                "parameters": [format_parameter()],
                "responses": {
                    "200": {"description": "Landing page"},
                    "400": api_common::format_error_response()
                }
            }
        },
        format!("{m}/conformance"): {
            "get": {
                "summary": "Conformance classes",
                "operationId": "getConformance",
                "tags": [api_common::openapi_tags::DISCOVERY],
                "parameters": [format_parameter()],
                "responses": {
                    "200": {"description": "Conformance classes"},
                    "400": api_common::format_error_response()
                }
            }
        },
        format!("{m}/collections"): {"get": api_common::collection_operation()}
    });

    // Merge collection paths into main paths
    if let (Some(main_obj), Some(coll_obj)) = (paths.as_object_mut(), collection_paths.as_object())
    {
        for (k, v) in coll_obj {
            main_obj.insert(k.clone(), v.clone());
        }
    }

    let mut openapi = json!({
        "openapi": "3.0.3",
        "info": {
            "title": "MeteoCore - OGC API Maps",
            "version": "1.0.0",
            "description": "OGC API - Maps implementation"
        },
        "paths": paths,
        "components": openapi_components()
    });
    api_common::set_openapi_servers(&mut openapi, &request_base_url(&state, &headers));

    Json(openapi)
}

/// GET {mount}/api/docs — Swagger UI
pub async fn api_docs(
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let state = state.load_full();
    let spec_url = format!("{}/api", mount.root(&request_base_url(&state, &headers)));
    (
        [
            (
                header::CONTENT_SECURITY_POLICY,
                ds_core::openapi::SWAGGER_UI_CSP,
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        axum::response::Html(ds_core::openapi::swagger_ui_html(
            "MeteoCore - Maps API",
            &spec_url,
        )),
    )
}

/// Pinned Swagger assets embedded in ds-core, available under each API root.
pub async fn api_docs_asset(Path(asset): Path<String>) -> Response {
    match ds_core::openapi::swagger_ui_asset(&asset) {
        Some((content_type, bytes)) => (
            [
                (header::CONTENT_TYPE, content_type),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CACHE_CONTROL, "public, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// OGC API - Maps classes this implementation declares, on either surface.
///
/// "Map Tilesets" (`…/conf/tilesets`) is deliberately absent. It needs map
/// tiles under the map resource, `{map}/tiles`, honouring the Scaling
/// parameters (`/req/tilesets/tiles-parameters`). The per-API `/maps`
/// service has none: its `tilesets-map` link points at the separate `/tiles`
/// service. At the shared root the Tiles block serves exactly that layout
/// and declares the class there (`api_tiles::handlers::SHARED_CONFORMANCE`,
/// #259, #946).
pub(crate) const CONFORMANCE: &[&str] = &[
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/collection-map",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/styled-map",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/spatial-subsetting",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/scaling",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/datetime",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/crs",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/png",
    "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/jpeg",
    MAPS_BACKGROUND,
];

/// OGC API - Maps "Background" (`/req/background`, #894): `bgcolor`,
/// `transparent`, `void-color` and `void-transparent` on every map route,
/// and, through Map Tilesets `/req/tilesets/tiles-parameters`, on the map
/// tiles of the shared root, which api-tiles serves.
pub const MAPS_BACKGROUND: &str = "http://www.opengis.net/spec/ogcapi-maps-1/1.0/conf/background";

/// GET {mount}/conformance
pub async fn conformance(
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    JsonQuery(fp): JsonQuery<ds_core::html::FormatParams>,
    headers: HeaderMap,
) -> Result<Response, MapsError> {
    use ds_core::html::{LinkView, Wanted};
    let wanted = negotiate(fp.f.as_deref(), &headers)?;
    let state = state.load_full();
    let base = &request_base_url(&state, &headers);
    let root = &mount.root(base);
    let classes = api_common::conformance_classes(CONFORMANCE);
    Ok(with_vary(match wanted {
        Wanted::Json => Json(json!({ "conformsTo": classes })).into_response(),
        Wanted::Html => {
            let nav = [
                LinkView::new(format!("{root}/"), "up", Some("Landing page")),
                LinkView::new(
                    format!("{root}/conformance?f=json"),
                    "alternate",
                    Some("This document as JSON"),
                ),
            ];
            Html(api_common::workbench::conformance_html(
                Surface {
                    base,
                    root,
                    api: "maps",
                },
                &classes,
                &nav,
            ))
            .into_response()
        }
    }))
}

/// GET {mount}/collections
pub async fn collections(
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    request: api_common::CollectionRequest,
    headers: HeaderMap,
) -> Response {
    let state = state.load_full();
    let base = &request_base_url(&state, &headers);
    let root = &mount.root(base);
    let entries = state
        .collections
        .values()
        .filter_map(|config| {
            let Some(engine) = state.engines.get(&config.id) else {
                tracing::warn!(
                    collection = %config.id,
                    "collection has no registered map engine; omitting from /collections"
                );
                return None;
            };
            let info = engine.raster_info_shared();
            let metadata =
                build_collection_metadata(&state, config, engine.as_ref(), &info, base, root);
            Some(api_common::CollectionEntry {
                config,
                metadata,
                bbox: info.spatial_extent,
                time: info.times.first().copied().zip(info.times.last().copied()),
            })
        })
        .collect();
    api_common::collections_response(
        Surface {
            base,
            root,
            api: "maps",
        },
        request,
        entries,
    )
}

/// GET {mount}/collections/{id} — Collection detail
pub async fn collection(
    Path(id): Path<String>,
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    JsonQuery(fp): JsonQuery<ds_core::html::FormatParams>,
    headers: HeaderMap,
) -> Result<Response, MapsError> {
    use ds_core::html::Wanted;
    let wanted = negotiate(fp.f.as_deref(), &headers)?;
    let state = state.load_full();
    let (engine, config) = lookup_engine(&state, &id)?;
    let base = &request_base_url(&state, &headers);
    let root = &mount.root(base);
    Ok(with_vary(match wanted {
        Wanted::Json => {
            let info = engine.raster_info_shared();
            Json(build_collection_metadata(
                &state,
                config,
                engine.as_ref(),
                &info,
                base,
                root,
            ))
            .into_response()
        }
        Wanted::Html => {
            let metadata = build_collection_metadata(
                &state,
                config,
                engine.as_ref(),
                &engine.raster_info_shared(),
                base,
                root,
            );
            Html(api_common::workbench::collection_html(
                Surface {
                    base,
                    root,
                    api: "maps",
                },
                &metadata,
                config.license.as_ref(),
            ))
            .into_response()
        }
    }))
}

/// GET {mount}/collections/{id}/styles
pub async fn styles(
    Path(id): Path<String>,
    State(state): State<AppState>,
    Extension(mount): Extension<Mount>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, MapsError> {
    let state = state.load_full();
    let (engine, config) = lookup_engine(&state, &id)?;
    let root = &mount.root(&request_base_url(&state, &headers));

    let info = engine.raster_info_shared();
    let style_list = style_list(&config.id, &state.styles, &info, root);

    Ok(Json(json!({
        "styles": style_list,
        "links": [
            {
                "href": format!("{}/styles", collection_url(root, &id)),
                "rel": "self",
                "type": "application/json"
            }
        ]
    })))
}

/// GET {mount}/collections/{id}/styles/{styleId}/legend
///
/// `?f=json` (the default) returns the machine-readable legend — palette
/// stops, value range, interpolation — so a client can draw its own legend;
/// `?f=png` returns the rendered legend image. Cacheable for a day but NOT
/// immutable: palettes are hot-reloadable.
pub async fn style_legend(
    Path((id, style_id)): Path<(String, String)>,
    JsonQuery(params): JsonQuery<LegendQueryParams>,
    RawQuery(query): RawQuery,
    State(state): State<AppState>,
) -> Result<Response, MapsError> {
    // As on the map routes, a parameter the legend does not take is a 400,
    // never dropped (#1073).
    params::reject_unknown_parameters(query.as_deref(), params::LEGEND_PARAMETERS)?;
    let state = state.load_full();
    let (engine, _config) = lookup_engine(&state, &id)?;
    legend(
        engine,
        &state.styles,
        &id,
        &style_id,
        &params,
        &state.render_semaphore,
    )
    .await
}

/// The legend of style `style_id` of collection `id`, drawn by `engine`
/// with the style layers `styles`: the body of every Maps legend route,
/// the shared root's for a collection only Tiles draws included (#792). An
/// image is admitted to the render `slots` and queue as a map is, so a burst
/// of legends sheds instead of filling the blocking pool (#1610).
pub(crate) async fn legend(
    engine: &Arc<dyn MapEngine>,
    styles: &HashMap<String, HashMap<String, StyleInfo>>,
    id: &str,
    style_id: &str,
    params: &LegendQueryParams,
    slots: &Arc<tokio::sync::Semaphore>,
) -> Result<Response, MapsError> {
    let format = params.validate()?;

    // An RGB composite's legend is its channel list (#819).
    if let Some(spec) = composite_parameter(engine.as_ref(), params.parameter_name.as_deref()) {
        if style_id != ds_render::COMPOSITE_STYLE {
            return Err(composite_style_not_found(id, &spec.name, style_id));
        }
        return composite_legend(engine.as_ref(), spec, format, slots).await;
    }

    // The style resolves as on the map routes: `?parameter-name=` selects
    // the per-parameter style layer, and without it, on a multi-parameter
    // collection, the default parameter's (#1133), so the legend a client draws matches the pixels the map/tile
    // routes render for that same request.
    let info = engine.raster_info_shared();
    let resolved = layer_style(
        styles,
        id,
        params.parameter_name.as_deref(),
        &info,
        style_id,
    )?;
    let style_info = resolved.style;

    // Mirror the render path's validation: an unknown `parameter-name` must
    // 400 with the available list, not fall back to the collection style and
    // emit a legend labelled with a parameter that doesn't exist.
    check_parameter_name(engine.as_ref(), &info, id, params.parameter_name.as_deref())?;
    let (parameter, unit) = ds_render::legend_parameter_unit(style_info, &info, resolved.parameter);

    match format {
        LegendFormat::Json => {
            let body = ds_render::legend_json(style_info, parameter.as_deref(), unit.as_deref());
            let mut response = Json(body).into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static(ds_render::LEGEND_CACHE_CONTROL),
            );
            response.headers_mut().insert(
                header::HeaderName::from_static("x-content-type-options"),
                axum::http::HeaderValue::from_static("nosniff"),
            );
            Ok(response)
        }
        LegendFormat::Png => {
            let title = ds_render::legend_title(style_info, parameter.as_deref(), unit.as_deref());
            // A contour style's legend is its line swatch (#1378).
            let style_info = style_info.clone();
            let job = ds_executor::RenderJob::acquire(slots.clone()).await?;
            let bytes = job
                .run(move || {
                    ds_render::render_style_legend(
                        &style_info,
                        unit.as_deref(),
                        ds_render::LEGEND_DEFAULT_WIDTH,
                        ds_render::LEGEND_DEFAULT_HEIGHT,
                        ds_render::ImageFormat::Png,
                        title.as_deref(),
                    )
                })
                .await?
                .map_err(|e| MapsError::Internal(format!("Legend render error: {e}")))?;

            Ok((
                [
                    (header::CONTENT_TYPE, "image/png"),
                    (header::CACHE_CONTROL, ds_render::LEGEND_CACHE_CONTROL),
                    (
                        header::HeaderName::from_static("x-content-type-options"),
                        "nosniff",
                    ),
                ],
                bytes,
            )
                .into_response())
        }
    }
}

/// The legend of an RGB composite (#819): its channel list, each channel's
/// bands, range, gamma and unit, with no colour bar. The units are the
/// bands' own. The image takes one of the render `slots`, as a style's does.
async fn composite_legend(
    engine: &dyn MapEngine,
    spec: Arc<CompositeSpec>,
    format: LegendFormat,
    slots: &Arc<tokio::sync::Semaphore>,
) -> Result<Response, MapsError> {
    let info = engine.raster_info_shared();
    let units: Vec<Option<String>> = ds_render::composite_units(&spec, &info)
        .into_iter()
        .map(|unit| unit.map(str::to_string))
        .collect();
    let (content_type, body) = match format {
        LegendFormat::Json => {
            let units: Vec<Option<&str>> = units.iter().map(Option::as_deref).collect();
            let mut response =
                Json(ds_render::composite_legend_json(&spec, &units)).into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static(ds_render::LEGEND_CACHE_CONTROL),
            );
            response.headers_mut().insert(
                header::HeaderName::from_static("x-content-type-options"),
                axum::http::HeaderValue::from_static("nosniff"),
            );
            return Ok(response);
        }
        LegendFormat::Png => {
            let job = ds_executor::RenderJob::acquire(slots.clone()).await?;
            let bytes = job
                .run(move || {
                    let units: Vec<Option<&str>> = units.iter().map(Option::as_deref).collect();
                    ds_render::render_composite_legend(
                        &spec,
                        &units,
                        ds_render::LEGEND_DEFAULT_WIDTH,
                        ds_render::LEGEND_DEFAULT_HEIGHT,
                        ds_render::ImageFormat::Png,
                    )
                })
                .await?
                .map_err(|e| MapsError::Internal(format!("Legend render error: {e}")))?;
            ("image/png", bytes)
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, ds_render::LEGEND_CACHE_CONTROL),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        body,
    )
        .into_response())
}

/// GET {mount}/collections/{id}/map — render map with default style
pub async fn get_map(
    headers: HeaderMap,
    Path(id): Path<String>,
    JsonQuery(params): JsonQuery<MapQueryParams>,
    RawQuery(query): RawQuery,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, MapsError> {
    // A parameter the route does not take is a 400, never dropped (#954).
    params::reject_unknown_parameters(query.as_deref(), params::MAP_PARAMETERS)?;
    let subsets = subset::query_values(query.as_deref(), "subset");
    render_map(&id, "default", params, &subsets, headers, state).await
}

/// GET {mount}/collections/{id}/styles/{styleId}/map — render map with named style
pub async fn get_styled_map(
    headers: HeaderMap,
    Path((id, style_id)): Path<(String, String)>,
    JsonQuery(params): JsonQuery<MapQueryParams>,
    RawQuery(query): RawQuery,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, MapsError> {
    params::reject_unknown_parameters(query.as_deref(), params::MAP_PARAMETERS)?;
    let subsets = subset::query_values(query.as_deref(), "subset");
    render_map(&id, &style_id, params, &subsets, headers, state).await
}

/// The time step, model run and level a map draws (#507, #521, #1477):
/// [`subset::resolve_frame`], shared with map tiles. A time that selects no
/// time step is a 404 here (`/req/datetime/subset-definition` D).
fn drawn_frame(
    request: &MapRequest,
    run: Option<chrono::DateTime<chrono::Utc>>,
    engine: &dyn MapEngine,
    info: &RasterInfo,
    parameter: Option<&str>,
) -> Result<subset::DrawnFrame, MapsError> {
    subset::resolve_frame(
        request.time.as_ref(),
        run,
        request.z,
        engine,
        info,
        parameter,
    )
    .map_err(|none| MapsError::NotFound(none.0))
}

/// A map render's outcome: the encoded image, `None` for an all-nodata view,
/// and the phases it ran.
type Rendered = Result<(Option<Vec<u8>>, RenderPhases), DataServerError>;

/// What a map render job hands back: the image to serve, already encoded on
/// the render worker that held the CPU slot (#1093), never on the async
/// request worker after it.
enum Finished {
    /// A populated image, served `MISS` and inserted in the rendered cache.
    Image(CachedRendered),
    /// An all-nodata view, served `EMPTY`: its memoized empty image, or the
    /// encoder's error.
    Empty(Result<CachedRendered, DataServerError>),
}

/// The work a map's `RenderJob` runs: `render`, then the image it serves, on
/// the same blocking worker, which holds the output-memory reservation
/// `memory` until both are done. An all-nodata view takes `empty`'s image,
/// so a memo miss encodes it there too, like every populated image (#1093).
fn render_job(
    memory: Arc<ds_executor::budget::RenderPermit>,
    empty: impl FnOnce() -> Result<CachedRendered, DataServerError> + Send + 'static,
    render: impl FnOnce() -> Rendered + Send + 'static,
) -> impl FnOnce() -> Result<(Finished, RenderPhases), DataServerError> + Send + 'static {
    move || {
        let _memory = memory;
        let (bytes, phases) = render()?;
        let finished = match bytes {
            Some(bytes) => Finished::Image(CachedRendered::new(bytes::Bytes::from(bytes))),
            None => Finished::Empty(empty()),
        };
        Ok((finished, phases))
    }
}

/// Shared rendering logic for get_map and get_styled_map.
async fn render_map(
    collection_id: &str,
    style_name: &str,
    params: MapQueryParams,
    subsets: &[String],
    headers: HeaderMap,
    state: AppState,
) -> Result<impl IntoResponse, MapsError> {
    let state = state.load_full();
    let (engine, config) = lookup_engine(&state, collection_id)?;
    // Share one metadata snapshot across the `subset` axes, style
    // resolution, default-time resolution, the map area and parameter-name
    // validation.
    let raster_info = engine.raster_info_shared();

    // `reference_time` is an axis of a collection with model runs only.
    let validated = params.validate_for(subsets, !raster_info.reference_times.is_empty())?;
    // The format as encoded: an explicit `quality`, else for WebP the
    // collection's `[wms] webp_quality`, else the format default (JPEG 85,
    // lossless WebP). It keys the rendered cache, so a lossy and a lossless
    // image of one view never alias.
    let format = validated
        .format
        .with_quality(validated.quality, config.webp_quality());
    // `bgcolor`, `transparent`, `void-color`, `void-transparent` (#894). It
    // keys the rendered cache, so an opaque and a transparent map of one
    // view never share an entry.
    let background = validated.background;

    // An RGB composite (#819) has no style map: its colours come from its
    // channels, and its one style is `default`.
    let composite = composite_parameter(engine.as_ref(), validated.parameter_name.as_deref());

    // Look up style, and the parameter it draws. A `?parameter-name=`
    // request styles from that parameter's own layer when the collection
    // registers one — otherwise a per-parameter colormap would be
    // unreachable through Maps and every parameter would render with the
    // collection-level default. Without one, on a multi-parameter
    // collection, the default parameter's layer styles it (#1133), as when
    // the request names it. For a composite, the
    // parameter is its name: the engine resolves its time axis, the scans
    // every band has, like a parameter's.
    let (style_layer_key, paint, effective_parameter) = match &composite {
        Some(spec) => {
            if style_name != ds_render::COMPOSITE_STYLE {
                return Err(composite_style_not_found(
                    collection_id,
                    &spec.name,
                    style_name,
                ));
            }
            (
                format!("{collection_id}/{}", spec.name),
                Paint::Composite(spec.clone()),
                validated.parameter_name.clone(),
            )
        }
        None => {
            let resolved = layer_style(
                &state.styles,
                collection_id,
                validated.parameter_name.as_deref(),
                &raster_info,
                style_name,
            )?;
            let paint = match ds_render::ContourPaint::of(resolved.style, &raster_info) {
                Some(contour) => Paint::Contour(contour),
                None => Paint::Colormap(resolved.style.colormap.clone()),
            };
            (
                resolved.layer.to_string(),
                paint,
                resolved.parameter.map(str::to_string),
            )
        }
    };

    let content_type = format.content_type();

    // Parameter selection precedence: ?parameter-name= wins over style.parameter.
    // Validate against the engine's advertised parameters and composites
    // when the query supplied one — passing through unrecognised names
    // produces a confusing "default parameter rendered with wrong colormap"
    // rather than a clear 400.
    check_parameter_name(
        engine.as_ref(),
        &raster_info,
        collection_id,
        validated.parameter_name.as_deref(),
    )?;

    // The model run named by `subset=reference_time(…)` (#337): a 404 for
    // a run the collection does not have.
    let run = subset::named_run(
        validated.reference_time,
        &raster_info.reference_times,
        collection_id,
    )
    .map_err(MapsError::from)?;
    // The time step and run drawn, resolved BEFORE the cache key is built
    // (#507, #521): the concrete run the engine renders, the named one or its
    // pick, and the step it draws in that run. Shared with map tiles.
    let subset::DrawnFrame {
        time,
        reference_time,
        z,
        pinned,
    } = drawn_frame(
        &validated,
        run,
        engine.as_ref(),
        &raster_info,
        effective_parameter.as_deref(),
    )?;

    // Reject an `elevation` against a collection with no vertical axis
    // rather than silently rendering the default layer.
    if validated.z.is_some() && raster_info.vertical.is_none() {
        return Err(MapsError::BadRequest(format!(
            "collection '{collection_id}' has no vertical dimension; \
             the `elevation` parameter is not supported"
        )));
    }

    // The area and size, and the headers that report them
    // (`/req/core/map-response`): computed from the request and the
    // resolved time, so a cache hit carries the same values as the render.
    let view = validated.view(&raster_info, collection_id)?;
    let output = view.frame.crs();
    let content_crs = output.uri();
    let content_bbox = view.content_bbox.clone();
    // `Content-Datetime` on a collection with a temporal extent: the instant
    // rendered, not the one requested.
    let content_datetime = time
        .filter(|_| !raster_info.times.is_empty())
        .map(subset::rfc3339);

    // Build cache key
    let cache_key = CacheKey {
        // The RESOLVED style-layer key ("{coll}" or "{coll}/{param}"), so a
        // parameter-layer style and a collection style with the same name
        // and data parameter can never alias one cached image. A request
        // without `parameter-name` that resolved to its default parameter's
        // layer keys that layer and parameter, so it shares the entry of one
        // naming it (#1133).
        layer: style_layer_key,
        style: style_name.to_string(),
        format,
        crs: output.code().to_string(),
        // Projected output renders over the projected-metres bbox carried in
        // `output_crs`, not the WGS84 envelope in `view.bbox`; key on the
        // metres so two projected requests sharing an envelope don't collide
        // (#267 review).
        bbox: match &view.output_crs {
            ds_core::map_engine::OutputCrs::Projected { bbox, .. } => {
                ds_render::quantize_bbox(bbox)
            }
            _ => ds_render::quantize_bbox(&view.bbox),
        },
        width: view.width,
        height: view.height,
        time,
        parameter: effective_parameter.clone(),
        // The level drawn (#1477): `elevation` values drawing one level, and
        // the default, share one entry, as WMS's `ELEVATION` values do.
        z: z.map(ds_render::quantize_z),
        // The run drawn, resolved above (#521): the one named, or the
        // engine's pick for the time when none is.
        reference_time,
        // Content revised in place under the same instant (a push-fed alert
        // set, a late GRIB file) must not hit a stale entry: the version of
        // the frame drawn, so a change elsewhere keeps its entry (#1334).
        content_version: engine.content_version_for(
            effective_parameter.as_deref(),
            time,
            reference_time,
            z,
        ),
        // The default (transparent, no `bgcolor`) keys as WMS
        // `TRANSPARENT=TRUE` does, and `transparent=false` as WMS's opaque
        // `BGCOLOR`, so those views keep sharing entries.
        background,
    };

    // This request's, never the cached entry's: a snapped and an exact request
    // for one timestep share the entry, not the header. On an engine with
    // runs only a named run the engine drew is fixed (#1421).
    let cache_control = cache_control_value(pinned, cache_key.content_version);
    // Every line of it (RFC 9110 §5.3), never only the first.
    let if_none_match = api_common::caching::if_none_match_list(&headers);

    // Cache lookup runs BEFORE the If-None-Match check. The ETag is
    // content-derived (see `CachedRendered::new`), so a key-derived 304
    // short-circuit would be wrong: it would let a browser holding the
    // pre-fix entry keep getting 304 after the server starts producing
    // different pixels. Mirror the MVT path in `render_vector_tile`
    // (the bug #145 fixed for raster tiles). The render-latency clock
    // (#466) starts at this lookup, so hits and cold renders each report
    // their own tail.
    let render_start = std::time::Instant::now();
    if let Some(cached) = state.rendered_cache.get(&cache_key) {
        if let Some(ref inm) = if_none_match {
            if ds_core::http_cache::if_none_match_matches(inm, cached.etag()) {
                // 304 from the cache-HIT branch. The `x-cache: HIT` header
                // lets the regression test (and curious clients) distinguish
                // this from a post-render MISS→304, which the handler also
                // serves.
                return Ok(axum::response::Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::ETAG, cached.etag())
                    .header(header::CACHE_CONTROL, cache_control)
                    .header(header::HeaderName::from_static("x-cache"), "HIT")
                    .extension(RenderTiming::since(
                        collection_id,
                        RenderOutcome::Hit,
                        render_start,
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap()
                    .into_response());
            }
        }
        return Ok(map_headers(
            axum::response::Response::builder(),
            content_crs,
            &content_bbox,
            content_datetime.as_deref(),
        )
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ETAG, cached.etag())
        .header(header::CACHE_CONTROL, cache_control)
        .header(
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        )
        .header(header::HeaderName::from_static("x-cache"), "HIT")
        .extension(RenderTiming::since(
            collection_id,
            RenderOutcome::Hit,
            render_start,
        ))
        .body(axum::body::Body::from(cached.into_bytes()))
        .unwrap()
        .into_response());
    }

    // Acquire render semaphore (with timeout to shed load under pressure).
    // A composite holds one value plane per band.
    let queue_start = std::time::Instant::now();
    let planes = match &paint {
        Paint::Colormap(_) | Paint::Contour(_) => 1,
        Paint::Composite(spec) => spec.parameters.len(),
    };
    let (job, memory_permit) = ds_executor::RenderJob::acquire_raster_planes(
        state.render_semaphore.clone(),
        view.width,
        view.height,
        planes,
    )
    .await
    .map_err(MapsError::from)?;
    // Where the render's time goes (#147): admission here, the rest in the
    // worker.
    let mut phases = RenderPhases::default();
    phases.add(RenderPhase::Queue, queue_start.elapsed());

    // Render on a blocking thread
    let engine = engine.clone();
    let bbox = view.bbox;
    let width = view.width;
    let height = view.height;
    let output_crs = view.output_crs;
    let rendered_cache = state.rendered_cache.clone();
    // The miss's cost, from admission to the insert (#1314): a failed or
    // empty render drops it.
    let fill = rendered_cache.fill_timer();

    let render_parameter = effective_parameter;
    let render_z = z;

    // An all-nodata view's image: its background, solid, encoded once per
    // (w, h, fill, format) and shared across WMS/Maps/Tiles (#171), unless
    // its `void-color` or `void-transparent` paint part of it apart (#894).
    // The job finishes it too (#1093), so the request worker only reads the
    // result.
    let empty_crs = output_crs.clone();
    let empty = move || {
        let earth = background.earth_columns(&empty_crs, bbox, width, height);
        ds_render::empty_map(width, height, background, earth.as_deref(), format)
    };
    let render_result = job
        .run(render_job(memory_permit, empty, move || {
            let mut phases = phases;
            // Encode the drawn pixels, `None` when there are none.
            let finish = |drawn: Option<Vec<u8>>, mut phases: RenderPhases| -> Rendered {
                let Some(mut rgba) = drawn else {
                    return Ok((None, phases));
                };
                // Only a background whose void fill differs maps the Earth:
                // it settles pixels' colours, so it counts as colourising.
                let earth_start = std::time::Instant::now();
                let earth = background.earth_columns(&output_crs, bbox, width, height);
                phases.add(RenderPhase::Colorize, earth_start.elapsed());
                let image = ds_render::encode_image(
                    &mut rgba,
                    width,
                    height,
                    format,
                    background,
                    earth.as_deref(),
                )?;
                let rendered = RenderedImage {
                    format: image.format.as_str(),
                    width,
                    height,
                };
                phases.add_image(rendered, image.palette, image.encode);
                Ok((Some(image.bytes), phases))
            };

            let colormap = match &paint {
                Paint::Colormap(colormap) => colormap,
                Paint::Contour(contour) => {
                    // The view grown by the lines' margin, through the same
                    // domain helper, so lines meet the next view's.
                    let plan = contour.plan(bbox, width, height, &output_crs);
                    let engine_start = std::time::Instant::now();
                    let Some(tile) = ds_core::map_engine::get_raster_tile_in_domain(
                        engine.as_ref(),
                        plan.fetch_bbox(),
                        plan.fetch_width(),
                        plan.fetch_height(),
                        time,
                        plan.fetch_crs(),
                        render_parameter.as_deref(),
                        render_z,
                        reference_time,
                    )?
                    else {
                        return Ok((None, phases));
                    };
                    phases.add(RenderPhase::Engine, engine_start.elapsed());
                    let colorize_start = std::time::Instant::now();
                    let drawn = contour.draw(&plan, &tile)?;
                    phases.add(RenderPhase::Colorize, colorize_start.elapsed());
                    drop(tile);
                    return finish(drawn, phases);
                }
                Paint::Composite(spec) => {
                    // Bands that share no scan resolve no time: nothing to
                    // draw, and nothing to cache under a key naming none.
                    if time.is_none() {
                        return Ok((None, phases));
                    }
                    // Every band from the one timestep the cache key names
                    // (#507), in the plane order the spec reads.
                    let bands: Vec<&str> = spec.parameters.iter().map(String::as_str).collect();
                    let engine_start = std::time::Instant::now();
                    let Some(tiles) = ds_core::map_engine::get_raster_tiles_in_domain(
                        engine.as_ref(),
                        bbox,
                        width,
                        height,
                        time,
                        &output_crs,
                        &bands,
                        render_z,
                        reference_time,
                    )?
                    else {
                        return Ok((None, phases));
                    };
                    phases.add(RenderPhase::Engine, engine_start.elapsed());
                    let colorize_start = std::time::Instant::now();
                    let drawn = ds_render::render_composite_tiles_rgba(&tiles, spec)?;
                    phases.add(RenderPhase::Colorize, colorize_start.elapsed());
                    return finish(drawn, phases);
                }
            };

            // Only the rows inside the CRS: a geographic view reaching past a
            // pole leaves those rows empty, and one wholly past it renders
            // nothing (#1065).
            let engine_start = std::time::Instant::now();
            let Some(tile) = ds_core::map_engine::get_raster_tile_in_domain(
                engine.as_ref(),
                bbox,
                width,
                height,
                time,
                &output_crs,
                render_parameter.as_deref(),
                render_z,
                // The run resolved before keying (#521): `Some(latest)` renders
                // the same pixels as `None` by the engine contract, but survives
                // a run swap mid-render without mixing runs in one response.
                reference_time,
            )?
            else {
                return Ok((None, phases));
            };
            phases.add(RenderPhase::Engine, engine_start.elapsed());
            // If every pixel is nodata, skip colorization + encoding entirely.
            if tile.is_empty() {
                return Ok((None, phases));
            }
            let colorize_start = std::time::Instant::now();
            let rgba = ds_render::render_tile_rgba(&tile, colormap.as_ref())?;
            phases.add(RenderPhase::Colorize, colorize_start.elapsed());
            finish(Some(rgba), phases)
        }))
        .await
        .map_err(MapsError::from)?;
    let phases = render_result
        .as_ref()
        .map_or(RenderPhases::default(), |&(_, phases)| phases);

    // The EMPTY fast path skips colorization but encodes in the requested
    // format at its quality like a populated render (#1091), so the
    // Content-Type is the requested one on every exit and never lies about
    // the payload (#162). Every arm is a `CachedRendered`, so the response
    // ETag is FNV-1a over the actual bytes — different pixels, different
    // ETag — regardless of which exit we take (#145). The job finished
    // them (`render_job`, #1093); this only labels them. Only the populated
    // image inserts into the rendered cache; the EMPTY fast-path
    // intentionally doesn't (its bytes are deterministic for fixed
    // dimensions and format, and come from their own memo). Engine errors
    // are mapped to their HTTP status in the `Err` arm.
    let (cached, x_cache) = match render_result {
        Ok((Finished::Image(cached), _)) => {
            rendered_cache.insert(cache_key, cached.clone());
            fill.finish();
            (cached, "MISS")
        }
        Ok((Finished::Empty(tile), _)) => {
            let cached =
                tile.map_err(|e| MapsError::Internal(format!("Failed to encode empty tile: {e}")))?;
            (cached, "EMPTY")
        }
        Err(e) => return Err(MapsError::from_engine(e, collection_id)),
    };

    // Content-derived ETag now available — do the `If-None-Match`
    // comparison here, after rendering. Same flow as `render_vector_tile`
    // in api-tiles. Forward the same `x_cache` label the 200 response
    // would carry (`"MISS"` or `"EMPTY"`) so revalidations look the
    // same on dashboards as initial fetches — a client revalidating a
    // cached empty-image response sees `304 x-cache: EMPTY`, not
    // a misleading `MISS`.
    if let Some(ref inm) = if_none_match {
        if ds_core::http_cache::if_none_match_matches(inm, cached.etag()) {
            return Ok(axum::response::Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, cached.etag())
                .header(header::CACHE_CONTROL, cache_control)
                .header(header::HeaderName::from_static("x-cache"), x_cache)
                .extension(
                    RenderTiming::since(collection_id, RenderOutcome::Cold, render_start)
                        .with_phases(phases),
                )
                .body(axum::body::Body::empty())
                .unwrap()
                .into_response());
        }
    }

    Ok(map_headers(
        axum::response::Response::builder(),
        content_crs,
        &content_bbox,
        content_datetime.as_deref(),
    )
    .header(header::CONTENT_TYPE, content_type)
    .header(header::ETAG, cached.etag())
    .header(header::CACHE_CONTROL, cache_control)
    .header(
        header::HeaderName::from_static("x-content-type-options"),
        "nosniff",
    )
    .header(header::HeaderName::from_static("x-cache"), x_cache)
    .extension(
        RenderTiming::since(collection_id, RenderOutcome::Cold, render_start).with_phases(phases),
    )
    .body(axum::body::Body::from(cached.into_bytes()))
    .unwrap()
    .into_response())
}

/// The headers `/req/core/map-response` requires of a map: `Content-Crs`
/// (sent for CRS84 too, `/rec/core/content-crs`), `Content-Bbox`, and
/// `Content-Datetime` when the collection has a temporal extent. One
/// builder for the render and the cache hit, so they never differ.
fn map_headers(
    builder: axum::http::response::Builder,
    content_crs: &str,
    content_bbox: &str,
    content_datetime: Option<&str>,
) -> axum::http::response::Builder {
    let builder = builder
        .header(header::HeaderName::from_static("content-crs"), content_crs)
        .header(
            header::HeaderName::from_static("content-bbox"),
            content_bbox,
        );
    match content_datetime {
        Some(datetime) => builder.header(
            header::HeaderName::from_static("content-datetime"),
            datetime,
        ),
        None => builder,
    }
}

impl From<ds_executor::ExecutionError> for MapsError {
    fn from(error: ds_executor::ExecutionError) -> Self {
        match error {
            ds_executor::ExecutionError::Task(e) => Self::Internal(e.to_string()),
            _ => Self::ServiceUnavailable,
        }
    }
}
