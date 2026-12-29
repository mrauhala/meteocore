//! Built-in preview UI surface.
//!
//! Two responsibilities:
//!
//! * `GET /preview/manifest.json` — aggregated discovery JSON consumed by
//!   the SPA. Replaces five separate `/{api}/collections` probes per page
//!   load and reconciles per-API schema drift server-side.
//! * `GET /preview` (and `/preview/{*path}`) — serve the SPA's static
//!   assets (HTML, JS, CSS, vendored MapLibre) embedded at build time via
//!   `rust-embed`. No external requests at runtime; the binary is a
//!   self-contained demo.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use api_common::csp::Policy;
use api_common::{collection_url, JsonQuery};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};

use ds_core::config::CollectionConfig;

use crate::admin::AdminState;

// ---------------------------------------------------------------------------
// Static-asset embedding
// ---------------------------------------------------------------------------

/// Everything under `crates/server/preview/` gets baked into the binary at
/// compile time. The `manifest.json` route is *not* served from here; it
/// has its own handler that reads live `ServerState`.
#[derive(RustEmbed)]
#[folder = "preview/"]
#[exclude = "*.map"]
struct PreviewAssets;

/// Locked-down CSP for the SPA shell. All resources are same-origin; the
/// only exceptions are MapLibre's WebGL worker (which uses `blob:` URLs
/// internally) and `data:`/`blob:` image URIs MapLibre generates for raster
/// tiles in some code paths. No inline scripts and no `unsafe-eval` — every
/// dynamic value in `app.js` reaches the DOM via `.textContent`, which CSP
/// doesn't restrict. Defence in depth for future phases.
///
/// **Phase 3 caveat:** when external basemap tile providers land,
/// `connect-src 'self'` will silently block the basemap fetch. Either
/// relax it to a specific allowlist (e.g. `connect-src 'self'
/// https://basemaps.example.com`) or expose basemap tiles through this
/// server's own routes. Same caveat applies to `img-src` if tiles are
/// rendered as `<img>` rather than fetched.
static PREVIEW_CSP: LazyLock<HeaderValue> = LazyLock::new(|| {
    let own = &["'self'"];
    Policy::new()
        .allow("default-src", own)
        .allow("style-src", own)
        .allow("script-src", own)
        .allow("img-src", &["'self'", "data:", "blob:"])
        .allow("worker-src", &["blob:"])
        .allow("connect-src", own)
        .allow("object-src", &["'none'"])
        .allow("base-uri", own)
        .allow("form-action", own)
        .header_value()
});

/// Format the `[u8; 32]` SHA-256 hash that `rust-embed` exposes per asset
/// into a weak quoted hex ETag (`W/"hexhexhex..."`, 64 hex chars). Weak, as
/// `index.html`'s: the server's `CompressionLayer` gzips the asset after it
/// was tagged, so one tag names both forms (#1500). Stable across binary
/// rebuilds for the same asset bytes; changes the moment the embedded
/// content does.
///
/// `write!` straight onto the `String` avoids the 32 temporary
/// `format!(...)` heap allocations the obvious push-loop would do.
fn sha256_etag(hash: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(4 + 64);
    out.push_str("W/\"");
    for b in hash {
        // `write!` into a String never fails — `Write` impl for String is
        // infallible — so unwrapping is safe and the compiler optimises
        // the panic away.
        write!(&mut out, "{b:02x}").expect("writing to String cannot fail");
    }
    out.push('"');
    out
}

/// `GET /preview` — serve the SPA shell. Equivalent to `/preview/index.html`.
pub async fn index_handler(
    State(state): State<AdminState>,
    headers: axum::http::HeaderMap,
) -> Response {
    serve_index(&state, &headers)
}

/// `GET /preview/{*path}` — serve any embedded asset by relative path.
pub async fn asset_handler(
    State(state): State<AdminState>,
    Path(path): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if path == "index.html" {
        return serve_index(&state, &headers);
    }
    serve_asset(&path, &headers)
}

/// The SPA shell, its root-relative `/preview/` URLs moved below the path of
/// the request's base URL (#1403). Behind a gateway that strips a prefix,
/// `/preview/app.js` would reach another door of the gateway;
/// `/open/preview/app.js` reaches this server. Root-relative, not absolute:
/// the shell's CSP allows only `'self'`, and the base's host can differ from
/// the one the browser used (`127.0.0.1` vs `localhost`). The ETag hashes
/// the shell as sent, so a shared cache cannot answer one prefix's
/// revalidation with another's body.
fn serve_index(state: &AdminState, request_headers: &axum::http::HeaderMap) -> Response {
    let tiles = state.tiles.load();
    let base =
        api_common::request_base_url(&tiles.base_url, tiles.trust_proxy_headers, request_headers);
    let Some(html) = index_html(ds_core::proxy::path_of(&base)) else {
        return not_found();
    };
    let etag = ds_core::http_cache::weak_etag_of(html.as_bytes());
    respond("index.html", html.into_bytes(), etag, request_headers)
}

/// The embedded `index.html` with its `/preview/` URLs below `path`.
fn index_html(path: &str) -> Option<String> {
    let content = PreviewAssets::get("index.html")?;
    let html = std::str::from_utf8(&content.data).ok()?;
    let rooted = format!("\"{}/preview/", ds_core::html::escape(path));
    Some(html.replace("\"/preview/", &rooted))
}

fn not_found() -> Response {
    // Generic body — `path` is user-controlled. Reflecting it isn't an
    // XSS vector here (`text/plain`) but matches the project's
    // "no internal detail in client errors" guideline. `nosniff` on
    // the 404 matches the 200 path so a browser can't sniff this
    // `text/plain` response as something else under any edge case.
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        )
        .body(Body::from("Not Found"))
        .expect("static 404 response headers are valid")
}

fn serve_asset(path: &str, request_headers: &axum::http::HeaderMap) -> Response {
    let Some(content) = PreviewAssets::get(path) else {
        return not_found();
    };
    let etag = sha256_etag(&content.metadata.sha256_hash());
    respond(path, content.data.into_owned(), etag, request_headers)
}

/// An asset's 200, or its 304 when `If-None-Match` names `etag`.
fn respond(
    path: &str,
    body: Vec<u8>,
    etag: String,
    request_headers: &axum::http::HeaderMap,
) -> Response {
    let mime = mime_for(path);
    let is_html = mime.starts_with("text/html");
    // Cache strategy splits by asset class:
    //
    // * `index.html` — entry point with a stable URL. `no-cache` forces the
    //   browser to revalidate on every load so a binary upgrade ships the
    //   new shell immediately. The ETag below lets that revalidation come
    //   back as `304 Not Modified` (~0 bytes on the wire) when nothing
    //   changed; without it every reload re-fetches the body.
    // * `vendor/*` — version-pinned via `scripts/vendor-maplibre.sh` but
    //   the URL itself is **not** content-addressed (path doesn't carry
    //   the version), so `immutable` is wrong: after a vendor bump
    //   clients would keep the old bundle until the entry expired. Keep
    //   the long `max-age` for cheap reuse and rely on the ETag to
    //   short-circuit revalidation when nothing changed.
    // * Everything else (`app.js`, `app.css`, etc.) — non-fingerprinted
    //   stable URLs that change with every binary; `max-age=300` +
    //   `must-revalidate` gives browsers cheap reuse during a session
    //   without pinning them across deploys.
    let cache_control = if is_html {
        "no-cache"
    } else if path.starts_with("vendor/") {
        "public, max-age=86400"
    } else {
        "public, max-age=300, must-revalidate"
    };
    // Conditional GET: short-circuit to `304 Not Modified` when the client
    // already has the same body. Saves the full payload on every reload of
    // a `no-cache`-marked asset.
    if api_common::caching::if_none_match(request_headers, &etag) {
        // `nosniff` here is mostly cosmetic — browsers fold a 304's
        // headers into the cached 200, which already carried this
        // value — but keeping the two paths symmetric removes a
        // class of "did we cover that header in every branch?"
        // bookkeeping when the response shape evolves.
        let mut response = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, cache_control)
            .header(
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            )
            .body(Body::empty())
            .expect("static 304 response headers are valid");
        // The `Vary` the compression layer gives the 200 (RFC 9110 §15.4.5).
        if api_common::caching::compressed_by_server(Some(mime), Some(body.len() as u64)) {
            api_common::caching::vary_as_compressed(response.headers_mut());
        }
        return response;
    }
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ETAG, &etag)
        .header(
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        );
    if is_html {
        builder = builder.header(
            header::HeaderName::from_static("content-security-policy"),
            PREVIEW_CSP.clone(),
        );
    }
    builder
        .body(Body::from(body))
        .expect("static preview response headers are valid")
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Maximum number of explicit timestamps emitted per collection.
/// Datasets with more timesteps set `temporal_extent.truncated = true`.
const MAX_TEMPORAL_VALUES: usize = 1000;

/// Soft byte limit above which we warn the operator that the manifest is large.
/// Doesn't reject — operators can paginate or filter the collection list.
const MANIFEST_WARN_BYTES: usize = 1_048_576;

/// Default and maximum number of collections returned per page.
const DEFAULT_PAGE_LIMIT: usize = 100;
const MAX_PAGE_LIMIT: usize = 1000;

/// Query parameters for `GET /preview/manifest.json`.
///
/// Pagination defaults are conservative — a 1000-collection deployment can
/// fetch additional pages without ever returning a manifest large enough to
/// stall the browser.
#[derive(Debug, Deserialize, Default)]
pub struct ManifestParams {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

impl ManifestParams {
    fn resolved(&self) -> (usize, usize) {
        let offset = self.offset.unwrap_or(0);
        let limit = self
            .limit
            .unwrap_or(DEFAULT_PAGE_LIMIT)
            .clamp(1, MAX_PAGE_LIMIT);
        (offset, limit)
    }
}

/// `GET /preview/manifest.json` — aggregated collection inventory for the UI.
pub async fn manifest_handler(
    State(state): State<AdminState>,
    JsonQuery(params): JsonQuery<ManifestParams>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let (offset, limit) = params.resolved();
    // Resolve the link base per request so the emitted tile-URL templates honour
    // reverse-proxy forwarding headers (#12), matching the OGC API handlers.
    let tiles = state.tiles.load_full();
    let base_url =
        api_common::request_base_url(&tiles.base_url, tiles.trust_proxy_headers, &headers);
    let manifest = build_manifest_with_base(&state, &base_url, offset, limit);

    // Size guard — log only, never reject; pagination defaults already prevent
    // pathological responses, and the soft warn lets operators see drift early.
    //
    // `serde_json::to_vec` on a `serde_json::Value` essentially never fails
    // (the input is already validated JSON), but if it does we log and fall
    // back to `{}` rather than 500-ing the request — preview UIs can keep
    // rendering whatever cached snapshot they hold while operators see the
    // error in logs.
    let body = serde_json::to_vec(&manifest).unwrap_or_else(|e| {
        tracing::error!(error = %e, "preview manifest JSON serialisation failed");
        b"{}".to_vec()
    });
    if body.len() > MANIFEST_WARN_BYTES {
        tracing::warn!(
            "preview manifest body is {} bytes ({} collections, offset={}, limit={}); \
             consider filtering or shrinking temporal extents",
            body.len(),
            manifest["pagination"]["returned"].as_u64().unwrap_or(0),
            offset,
            limit
        );
    }

    // `no-store`: the manifest mirrors live `ArcSwap` state. After a
    // `POST /admin/collections/reload` any cached copy (browser, CDN,
    // intermediary) would mask the new state until its TTL expires.
    // Cheaper to re-fetch every load than to debug stale-cache reports.
    // `nosniff` is paranoia for `application/json` (no browser MIME-sniffs
    // JSON) but matching `serve_asset`'s 200/304/404 paths keeps the
    // security-header surface uniform across the entire `/preview` route.
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        body,
    )
}

/// Build a denormalized inventory across every per-API `*State`.
///
/// Pure: takes `&AdminState`, returns JSON. Used by the handler and by tests.
///
/// **Snapshot semantics.** The six `load_full()` calls below are *not*
/// atomic — a concurrent `POST /admin/collections/reload` racing between
/// them can produce a torn snapshot where a collection is in EDR's view
/// but not Tiles' (or vice versa). The cost would be momentarily-wrong
/// `apis[]`/extents on the next request after a reload; the LRU clears
/// once all six `ArcSwap`s settle. This is an accepted trade-off of
/// the per-API `ArcSwap` pattern — wrapping all six in a single outer
/// `ArcSwap` would fix it but is out of scope for this PR.
#[cfg(test)]
pub(crate) fn build_manifest(state: &AdminState, offset: usize, limit: usize) -> Value {
    // Tests and any non-HTTP caller get the static startup base URL. The HTTP
    // handler uses `build_manifest_with_base` with a per-request,
    // reverse-proxy-aware base so tile URL templates are correct behind a proxy
    // (#12).
    //
    // All five `*State.base_url` fields are initialised from the same
    // `config.server.base_url()` at load time, so `tiles.base_url` is correct;
    // sourcing it from `tiles` makes the dependency explicit (this builds tile
    // URL templates), and keeps a tile-only deployment correct if per-API
    // base-URL overrides ever land.
    let base_url = state.tiles.load_full().base_url.clone();
    build_manifest_with_base(state, &base_url, offset, limit)
}

/// As [`build_manifest`], but with an explicit, already-resolved link base URL
/// — the per-request, reverse-proxy-aware value computed by `manifest_handler`.
pub(crate) fn build_manifest_with_base(
    state: &AdminState,
    base_url: &str,
    offset: usize,
    limit: usize,
) -> Value {
    let edr = state.edr.load_full();
    let features = state.features.load_full();
    let maps = state.maps.load_full();
    let tiles = state.tiles.load_full();
    let wms = state.wms.load_full();
    let tiles_3d = state.tiles_3d.load_full();

    // Build the canonical id ordering: union of all *State.collections keys,
    // sorted lexicographically. Stable across reloads when configs are stable.
    let mut ids: BTreeSet<&str> = BTreeSet::new();
    ids.extend(edr.collections.keys().map(String::as_str));
    ids.extend(features.collections.keys().map(String::as_str));
    ids.extend(maps.collections.keys().map(String::as_str));
    ids.extend(tiles.collections.keys().map(String::as_str));
    ids.extend(tiles.feature_collections.keys().map(String::as_str));
    ids.extend(wms.collections.keys().map(String::as_str));

    let total = ids.len();
    let returned: Vec<&str> = ids.into_iter().skip(offset).take(limit).collect();
    let returned_count = returned.len();

    let entries: Vec<Value> = returned
        .into_iter()
        .map(|id| {
            build_entry(
                id, base_url, &edr, &features, &maps, &tiles, &wms, &tiles_3d,
            )
        })
        .collect();

    let next = if offset + returned_count < total {
        Some(offset + returned_count)
    } else {
        None
    };

    json!({
        "collections": entries,
        "pagination": {
            "offset": offset,
            "limit": limit,
            "total": total,
            "returned": returned_count,
            "next": next
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn build_entry(
    id: &str,
    base_url: &str,
    edr: &api_edr::handlers::EdrState,
    features: &api_features::handlers::FeaturesState,
    maps: &api_maps::handlers::MapsState,
    tiles: &api_tiles::handlers::TilesState,
    wms: &api_wms::handlers::WmsState,
    tiles_3d: &api_3dtiles::TilesState3d,
) -> Value {
    // Pull a CollectionConfig from whichever state was the first to register
    // this id, for its title and description. Its `apis` are NOT what the
    // collection serves: a radar network's base id lists every API but is
    // registered only as a Features inventory, and its per-site collections
    // inherit `features` without serving it (#1134).
    let config = first_config(id, edr, features, maps, tiles, wms);

    let title = config.map(|c| c.title.as_str()).unwrap_or(id);
    let description = config.map(|c| c.description.as_str()).unwrap_or("");
    let apis = served_apis(id, edr, features, maps, tiles, wms, tiles_3d);

    let mut entry = json!({
        "id": id,
        "title": title,
        "description": description,
        "apis": apis,
    });

    if let Some(page) = collection_page_url(id, base_url, &apis) {
        entry["page_url"] = json!(page);
    }

    if let Some(extent) = resolve_spatial_extent(id, edr, features, maps, tiles, wms) {
        entry["spatial_extent"] = json!(extent);
    }

    if let Some(temporal) = resolve_temporal_extent(id, config, edr, maps, tiles, wms) {
        entry["temporal_extent"] = temporal;
    }

    // One style list for the entry's `styles[]` and the raster tile
    // descriptor's `default_style`, so the default is always listed. `maps`
    // first (it owns the canonical Maps styles), `tiles` second (independent
    // style set when only Tiles is wired), `wms` third (WMS-only collections
    // still expose colormaps via `[wms]`). As in the Maps and Tiles lists, a
    // style only some parameter layers offer names those parameters (#567).
    let info = map_engine(id, maps, tiles, wms).map(|engine| engine.raster_info_shared());
    let styles = [&maps.styles, &tiles.styles, &wms.styles]
        .into_iter()
        .map(|styles| ds_render::collection_style_offers(styles, id, info.as_deref()))
        .find(|offers| !offers.is_empty())
        .unwrap_or_default();

    // Tile representations — emit only what's actually wired up so the UI
    // doesn't render a layer toggle for a dead endpoint.
    let mut tile_block = serde_json::Map::new();
    if tiles.feature_engines.contains_key(id) {
        tile_block.insert("vector".into(), vector_tile_descriptor(id, base_url));
    }
    if tiles.map_engines.contains_key(id) {
        tile_block.insert(
            "raster".into(),
            raster_tile_descriptor(id, base_url, &styles),
        );
    }
    let has_raster_tiles = tile_block.contains_key("raster");
    let has_tiles = !tile_block.is_empty();
    if has_tiles {
        entry["tiles"] = Value::Object(tile_block);
    }

    if !styles.is_empty() {
        entry["styles"] = json!(style_list(&styles));
    }

    // Parameter list for the per-collection dropdown in /preview. A
    // collection with raster tiles lists what its map engine renders. One
    // with no map tiles at all that EDR serves lists EDR's parameters, plus
    // the URL of its position query when EDR answers one: the SPA reads the
    // selected parameter there at a clicked point (#414). A vector layer's
    // FeatureEngine is not parameterised.
    if has_raster_tiles {
        if let Some(params) = collection_parameters(id, config, edr, maps, tiles, wms) {
            entry["parameters"] = json!(params);
        }
    } else if !has_tiles {
        if let Some(engine) = edr.engines.get(id) {
            let params = edr_parameters(id, config, engine.as_ref());
            if !params.is_empty() {
                entry["parameters"] = json!(params);
            }
            if let Some(url) = edr_position_url(id, base_url, engine.as_ref()) {
                entry["edr"] = json!({ "position_url": url });
            }
        }
    }

    entry
}

/// EDR's parameters as `parameters: [{name, title, unit}]`, the shape of
/// [`collection_parameters`]' entries, for a collection without map tiles
/// (#414). Sorted by name. A parameter with timesteps of its own
/// (`EdrEngine::get_parameter_available_times`) carries them as
/// `temporal_extent`, as a map parameter's own axis does: the SPA queries
/// the time its slider shows, and the collection axis is the union.
fn edr_parameters(
    id: &str,
    config: Option<&CollectionConfig>,
    engine: &dyn ds_core::edr_engine::EdrEngine,
) -> Vec<Value> {
    // The engine's snapshot (#1500), in name order.
    engine
        .get_parameter_descriptions()
        .iter()
        .map(|(name, description)| {
            let mut entry = json!({
                "name": name,
                "title": description.label,
                "unit": description.unit,
            });
            if let Some(times) = engine.get_parameter_available_times(name) {
                entry["temporal_extent"] = parameter_temporal_extent(id, config, None, &times);
            }
            entry
        })
        .collect()
}

/// The collection's EDR position query, `{base}/edr/collections/{id}/position`,
/// when its engine answers position queries: what the SPA requests on a map
/// click for a collection without map tiles (#414).
fn edr_position_url(
    id: &str,
    base_url: &str,
    engine: &dyn ds_core::edr_engine::EdrEngine,
) -> Option<String> {
    let edr = format!("{base_url}{}", api_common::mounts::EDR);
    engine
        .supported_query_types()
        .iter()
        .any(|query| query == "position")
        .then(|| format!("{}/position", collection_url(&edr, id)))
}

/// The APIs that serve `id`, in a fixed order: membership of each API's
/// engine registry, the registries its routes look the collection up in.
/// The configured `apis` overstate it: the server registers a collection
/// only where its engine supports the API, and derives some ids (a radar
/// network's site inventory, its per-site collections) with a subset.
#[allow(clippy::too_many_arguments)]
fn served_apis(
    id: &str,
    edr: &api_edr::handlers::EdrState,
    features: &api_features::handlers::FeaturesState,
    maps: &api_maps::handlers::MapsState,
    tiles: &api_tiles::handlers::TilesState,
    wms: &api_wms::handlers::WmsState,
    tiles_3d: &api_3dtiles::TilesState3d,
) -> Vec<&'static str> {
    [
        ("edr", edr.engines.contains_key(id)),
        ("features", features.engines.contains_key(id)),
        ("maps", maps.engines.contains_key(id)),
        (
            "tiles",
            tiles.map_engines.contains_key(id) || tiles.feature_engines.contains_key(id),
        ),
        ("wms", wms.engines.contains_key(id)),
        ("3dtiles", tiles_3d.volume_engines.contains_key(id)),
    ]
    .into_iter()
    .filter_map(|(api, served)| served.then_some(api))
    .collect()
}

/// The collection's HTML page: at the shared OGC API root (#789) when Maps,
/// Tiles or Features serves it, else under EDR. `None` for a collection
/// with neither (WMS only), which has no collection page.
fn collection_page_url(id: &str, base_url: &str, apis: &[&str]) -> Option<String> {
    let mount = if apis
        .iter()
        .any(|api| matches!(*api, "maps" | "tiles" | "features"))
    {
        // The shared root's mount (`SharedApi::new("")` in `main.rs`), as
        // the tile templates below assume.
        ""
    } else if apis.contains(&"edr") {
        api_common::mounts::EDR
    } else {
        return None;
    };
    Some(format!(
        "{}?f=html",
        collection_url(&format!("{base_url}{mount}"), id)
    ))
}

/// Parameter list emitted as `parameters: [{name, title, unit}]` in the
/// per-collection manifest entry. Sorted by name for stable ordering.
///
/// The engine's default parameter, `raster_info().parameter`, carries
/// `"default": true`: the one Maps, Tiles and WMS render without
/// `parameter-name`, and the one the SPA selects first. The alphabetical
/// first is often a parameter nobody opens on, or one that is costly to
/// draw (a radar volume's `CELLS` overlay before its `DBZH`, #1134).
///
/// The collection's RGB composites (`MapEngine::composites`, #819) are
/// listed too, marked `"composite": true`, with an empty unit and their own
/// time axis, the scans every band has. They render only with the default
/// style, so the SPA requests them on the unstyled tile route.
///
/// A parameter with its own time axis (`MapEngine::parameter_times`, e.g. a
/// satellite product that lags the others) also carries `temporal_extent`,
/// shaped like the collection's and filtered by the same
/// `[collections.preview].time_window`: the collection axis is the union, so
/// sliding a lagging parameter across it would request instants it doesn't
/// have. Omitted when the engine reports no axis of the parameter's own
/// (the default: every parameter has every collection time).
///
/// **Caller invariant:** this is only invoked when the collection has
/// raster tiles (see `build_entry`'s `if has_raster_tiles` guard), so a
/// `MapEngine` is always registered; a collection with no map tiles at all
/// lists EDR's parameters instead ([`edr_parameters`]). Two branches:
///
/// 1. `raster_info().parameters` non-empty (multi-parameter engines like
///    GRIB / multi-param QueryData): that list is the renderable source of
///    truth. Names also present in EDR are enriched with EDR's richer
///    `(label, unit)`; names absent from EDR fall back to the raster-side
///    descriptor, including its unit.
/// 2. `raster_info().parameters` empty (single-band engines like
///    single-band GeoTIFF): the tile handler ignores `?parameter-name=`
///    regardless of value — emitting dropdown options would lie about what
///    the SPA can do. Suppress, even if EDR is multi-param.
fn collection_parameters(
    id: &str,
    config: Option<&CollectionConfig>,
    edr: &api_edr::handlers::EdrState,
    maps: &api_maps::handlers::MapsState,
    tiles: &api_tiles::handlers::TilesState,
    wms: &api_wms::handlers::WmsState,
) -> Option<Vec<Value>> {
    let engine = map_engine(id, maps, tiles, wms)?;
    // The engine's snapshot (#1485): borrowed, never a deep copy per request.
    let info = engine.raster_info_shared();
    let default_parameter = default_parameter_name(&info);

    // Single-band engine → no meaningful per-request selection.
    if info.parameters.is_empty() {
        return None;
    }

    let edr_descs = edr
        .engines
        .get(id)
        .map(|engine| engine.get_parameter_descriptions())
        .unwrap_or_default();

    let mut out: Vec<Value> = info
        .parameters
        .iter()
        .map(|parameter| {
            let name = parameter.name.as_str();
            let (label, unit) = edr_descs
                .get(name)
                .map(|d| (d.label.as_str(), d.unit.as_str()))
                .unwrap_or((parameter.title.as_str(), parameter.unit.as_str()));
            let mut entry = json!({ "name": name, "title": label, "unit": unit });
            if default_parameter.as_deref() == Some(name) {
                entry["default"] = json!(true);
            }
            if let Some(times) = engine.parameter_times(name) {
                entry["temporal_extent"] =
                    parameter_temporal_extent(id, config, engine.default_time(), &times);
            }
            entry
        })
        .collect();
    for composite in engine.composites().iter() {
        let mut entry = json!({
            "name": composite.name,
            "title": composite.title,
            "unit": "",
            "composite": true,
        });
        if let Some(times) = engine.parameter_times(&composite.name) {
            entry["temporal_extent"] =
                parameter_temporal_extent(id, config, engine.default_time(), &times);
        }
        out.push(entry);
    }

    out.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    Some(out)
}

/// The map engine that describes `id`: Maps', else Tiles', else WMS'.
fn map_engine<'a>(
    id: &str,
    maps: &'a api_maps::handlers::MapsState,
    tiles: &'a api_tiles::handlers::TilesState,
    wms: &'a api_wms::handlers::WmsState,
) -> Option<&'a std::sync::Arc<dyn ds_core::map_engine::MapEngine>> {
    maps.engines
        .get(id)
        .or_else(|| tiles.map_engines.get(id))
        .or_else(|| wms.engines.get(id))
}

/// The `parameters[]` name of the engine's default, `info.parameter`, when
/// the list holds it. Engines name the default as they list it, QueryData
/// by its short name too (#1215).
fn default_parameter_name(info: &ds_core::map_engine::RasterInfo) -> Option<String> {
    let default = info.parameter.as_str();
    (!default.is_empty() && info.parameters.iter().any(|p| p.name == default))
        .then(|| default.to_string())
}

/// One parameter's own time axis in the manifest's `temporal_extent` shape;
/// `default_time` is the map engine's `default_time()`, `None` without one.
fn parameter_temporal_extent(
    id: &str,
    config: Option<&CollectionConfig>,
    default_time: Option<chrono::DateTime<chrono::Utc>>,
    times: &[chrono::DateTime<chrono::Utc>],
) -> Value {
    let mut values = times.to_vec();
    apply_preview_window(id, config, &mut values, default_time);
    let interval = values.first().zip(values.last()).map(|(a, b)| (*a, *b));
    let mut temporal = serialize_temporal(interval, Some(&values));
    if let Some(default) = default_time {
        temporal["default"] = json!(default.to_rfc3339());
    }
    temporal
}

fn first_config<'a>(
    id: &str,
    edr: &'a api_edr::handlers::EdrState,
    features: &'a api_features::handlers::FeaturesState,
    maps: &'a api_maps::handlers::MapsState,
    tiles: &'a api_tiles::handlers::TilesState,
    wms: &'a api_wms::handlers::WmsState,
) -> Option<&'a CollectionConfig> {
    edr.collections
        .get(id)
        .or_else(|| features.collections.get(id))
        .or_else(|| maps.collections.get(id))
        .or_else(|| tiles.collections.get(id))
        .or_else(|| tiles.feature_collections.get(id))
        .or_else(|| wms.collections.get(id))
}

// `resolve_spatial_extent` and `resolve_temporal_extent` read each map
// engine's metadata through `raster_info_shared()`, the engine's snapshot
// (#1485): an `Arc` clone, never a copy of its times per call.
#[allow(clippy::too_many_arguments)]
fn resolve_spatial_extent(
    id: &str,
    edr: &api_edr::handlers::EdrState,
    features: &api_features::handlers::FeaturesState,
    maps: &api_maps::handlers::MapsState,
    tiles: &api_tiles::handlers::TilesState,
    wms: &api_wms::handlers::WmsState,
) -> Option<[f64; 4]> {
    if let Some(engine) = edr.engines.get(id) {
        if let Some(bbox) = engine.get_spatial_extent() {
            return Some(bbox);
        }
    }
    if let Some(engine) = maps.engines.get(id) {
        if let Some(bbox) = engine.raster_info_shared().spatial_extent {
            return Some(bbox);
        }
    }
    if let Some(engine) = tiles.map_engines.get(id) {
        if let Some(bbox) = engine.raster_info_shared().spatial_extent {
            return Some(bbox);
        }
    }
    if let Some(engine) = features.engines.get(id) {
        if let Some(bbox) = engine.spatial_extent() {
            return Some(bbox);
        }
    }
    if let Some(engine) = tiles.feature_engines.get(id) {
        if let Some(bbox) = engine.spatial_extent() {
            return Some(bbox);
        }
    }
    // WMS-only collection — same `MapEngine` interface as Maps/Tiles.
    if let Some(engine) = wms.engines.get(id) {
        if let Some(bbox) = engine.raster_info_shared().spatial_extent {
            return Some(bbox);
        }
    }
    None
}

fn resolve_temporal_extent(
    id: &str,
    config: Option<&CollectionConfig>,
    edr: &api_edr::handlers::EdrState,
    maps: &api_maps::handlers::MapsState,
    tiles: &api_tiles::handlers::TilesState,
    wms: &api_wms::handlers::WmsState,
) -> Option<Value> {
    // Build interval from EDR (canonical source), then fill in discrete
    // values from EDR first, falling back to raster_info().times. The fallback
    // covers geotiff-style engines that expose timestep instants only through
    // their raster surface — without it, a radar collection with EDR enabled
    // would surface a continuous interval but no slider stops.
    let (edr_interval, edr_values) = edr.engines.get(id).map_or((None, None), |e| {
        (e.get_temporal_extent(), e.get_available_times())
    });

    let raster_engine = maps
        .engines
        .get(id)
        .or_else(|| tiles.map_engines.get(id))
        .or_else(|| wms.engines.get(id));
    let default_time = raster_engine.and_then(|e| e.default_time());
    let raster_times = raster_engine
        .map(|e| e.raster_info_shared())
        .filter(|info| !info.times.is_empty())
        .map(|info| info.times.clone());

    // Pick the source that backs `values`, then derive `interval` from the
    // same source so the preview card's "Time" row matches the slider's
    // reachable range. EDR's interval can otherwise span a wider horizon
    // (e.g. T-24h forecast bound) than the discrete raster timesteps cover,
    // leaving the user looking at a span the slider can't reach.
    //
    // The slider drives the MAP surface, so when the collection has one its
    // raster time axis wins: a derived collection can serve a different
    // product over EDR (the nowcast's motion field is valid at generation
    // anchors, while its WMS/Maps/Tiles axis is the forecast leads — #661),
    // and taking the EDR instants there would collapse the slider onto the
    // past anchors and hide every extrapolated frame. Collections whose two
    // surfaces share one axis are unaffected.
    let (mut interval, mut values) = match (raster_times, edr_values) {
        (Some(t), _) => {
            let int = t.first().zip(t.last()).map(|(a, b)| (*a, *b));
            (int, Some(t))
        }
        (None, Some(v)) => {
            let int = edr_interval.or_else(|| v.first().zip(v.last()).map(|(a, b)| (*a, *b)));
            (int, Some(v))
        }
        (None, None) => (edr_interval, None),
    };

    // Preview-only window filter: when [collections.preview].time_window is
    // set, drop entries older than `max(values) - duration` and re-derive
    // start/end from the survivors. The engine sees its full range
    // unchanged; this only shrinks what the SPA slider exposes (useful for
    // STAC archives spanning years of 5-min radar items).
    if let Some(vs) = values.as_mut() {
        if apply_preview_window(id, config, vs, default_time) {
            interval = vs.first().zip(vs.last()).map(|(a, b)| (*a, *b));
        }
    }

    if interval.is_some() || values.is_some() {
        let mut temporal = serialize_temporal(interval, values.as_deref());
        if let Some(default) = default_time {
            temporal["default"] = json!(default.to_rfc3339());
        }
        return Some(temporal);
    }
    None
}

/// Apply `[collections.preview].time_window`: drop entries older than
/// `max(values) - duration`, keeping `default_time` (an alert collection's
/// active-now instant can precede its future boundaries). Returns whether
/// the window applied, so the caller re-derives its interval from the
/// survivors. An invalid window is a warning, not an error.
fn apply_preview_window(
    id: &str,
    config: Option<&CollectionConfig>,
    values: &mut Vec<chrono::DateTime<chrono::Utc>>,
    default_time: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    let Some(window_str) = config
        .and_then(|c| c.preview.as_ref())
        .and_then(|p| p.time_window.as_deref())
    else {
        return false;
    };
    match ds_core::datetime::parse_iso8601_duration(window_str) {
        Ok(duration) => {
            let Some(latest) = values.iter().max().copied() else {
                return false;
            };
            let cutoff = latest - duration;
            values.retain(|t| *t >= cutoff || Some(*t) == default_time);
            true
        }
        Err(e) => {
            tracing::warn!(
                collection = id,
                time_window = window_str,
                error = %e,
                "preview.time_window is invalid; ignoring"
            );
            false
        }
    }
}

fn serialize_temporal(
    interval: Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
    values: Option<&[chrono::DateTime<chrono::Utc>]>,
) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some((start, end)) = interval {
        obj.insert("start".into(), json!(start.to_rfc3339()));
        obj.insert("end".into(), json!(end.to_rfc3339()));
    }
    // Always emit `values` / `truncated` / `total_values`, even when the
    // engine doesn't override `get_available_times()`. This keeps the
    // manifest shape stable so UI clients don't have to null-guard each
    // field individually. The `EdrEngine` trait's default impl returns
    // `None` for several engines (CSV, PostGIS, QueryData) — without
    // this fallback those collections would emit only `start`/`end`.
    let (slice, truncated, total): (&[_], bool, usize) = match values {
        Some(vs) => {
            let total = vs.len();
            if total > MAX_TEMPORAL_VALUES {
                (&vs[..MAX_TEMPORAL_VALUES], true, total)
            } else {
                (vs, false, total)
            }
        }
        None => (&[], false, 0),
    };
    let serialized: Vec<String> = slice.iter().map(|t| t.to_rfc3339()).collect();
    obj.insert("values".into(), json!(serialized));
    obj.insert("truncated".into(), json!(truncated));
    obj.insert("total_values".into(), json!(total));
    Value::Object(obj)
}

// Templates target the shared OGC API root (#789): map tiles under
// `/collections/{id}/map/tiles/…`, vector tiles (MVT) under
// `/collections/{id}/tiles/…`. Placeholders match the axum route variables
// (`{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}`).
// Using `{tms}` and `{z}` here would yield a path that the server rejects
// with a 404 — even though the URL looks "tile-shaped" it doesn't match
// the registered route names.
fn vector_tile_descriptor(id: &str, base_url: &str) -> Value {
    json!({
        "tile_matrix_sets": ["WebMercatorQuad", "WorldCRS84Quad"],
        "url_template": format!(
            "{}/tiles/{{tileMatrixSetId}}/{{tileMatrix}}/{{tileRow}}/{{tileCol}}",
            collection_url(base_url, id)
        ),
        "media_type": "application/vnd.mapbox-vector-tile"
    })
}

fn raster_tile_descriptor(id: &str, base_url: &str, styles: &[ds_render::StyleOffer]) -> Value {
    let collection = collection_url(base_url, id);
    let mut desc = json!({
        "tile_matrix_sets": ["WebMercatorQuad", "WorldCRS84Quad"],
        "url_template": format!(
            "{collection}/map/tiles/{{tileMatrixSetId}}/{{tileMatrix}}/{{tileRow}}/{{tileCol}}"
        ),
        "media_type": "image/png"
    });

    // Only advertise the styled-tile URL when the collection actually has
    // styles registered — otherwise a SPA following `styled_url_template`
    // with `default_style` would hit a 404. The default is the first style
    // every parameter has: `default`, else the first by name.
    if !styles.is_empty() {
        desc["styled_url_template"] = json!(format!(
            "{collection}/styles/{{styleId}}/map/tiles/{{tileMatrixSetId}}/{{tileMatrix}}/{{tileRow}}/{{tileCol}}"
        ));
    }
    if let Some(offer) = styles.iter().find(|offer| offer.parameters.is_empty()) {
        desc["default_style"] = json!(offer.style.name);
    }
    desc
}

/// The entry's `styles[]`, in the offers' order. `parameters` is there only
/// on a style some of the collection's parameters offer: the SPA lists it
/// while one of them is selected.
fn style_list(styles: &[ds_render::StyleOffer]) -> Vec<Value> {
    styles
        .iter()
        .map(|offer| {
            let mut entry = json!({ "id": offer.style.name, "title": offer.title });
            if !offer.parameters.is_empty() {
                entry["parameters"] = json!(offer.parameters);
            }
            entry
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};

    use arc_swap::ArcSwap;
    use axum::http::{HeaderMap, HeaderValue};
    use chrono::{DateTime, Utc};
    use ds_core::edr_engine::EdrEngine;
    use ds_core::error::DataServerError;
    use ds_core::feature::{Feature, FeaturePage, FeatureQuery};
    use ds_core::feature_engine::FeatureEngine;
    use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile};
    use ds_core::model::{CoverageResponse, LocationSnapshot};

    use crate::admin::ServerState;

    // ---- Mock engines (only the methods touched by the manifest builder) ----

    struct EdrMock {
        extent: Option<[f64; 4]>,
        times: Vec<DateTime<Utc>>,
    }

    impl EdrEngine for EdrMock {
        fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
            Ok(LocationSnapshot::empty())
        }
        fn query_location(
            &self,
            _location_id: &str,
            _datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
            _parameters: Option<&[String]>,
            _z: Option<&[f64]>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<CoverageResponse, DataServerError> {
            unimplemented!()
        }
        fn get_parameters(&self) -> Vec<String> {
            Vec::new()
        }
        fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
            Some((*self.times.first()?, *self.times.last()?))
        }
        fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
            Some(self.times.clone())
        }
        fn get_spatial_extent(&self) -> Option<[f64; 4]> {
            self.extent
        }
    }

    /// Mock MapEngine that rebuilds RasterInfo on each call (it isn't `Clone`).
    struct RasterMock {
        default_time: Option<DateTime<Utc>>,
        spatial_extent: Option<[f64; 4]>,
        times: Vec<DateTime<Utc>>,
        parameter: String,
        unit: String,
        /// `parameters` returned by `raster_info()`. Empty by default
        /// (single-band convention). Tests for multi-parameter raster
        /// behaviour set this explicitly.
        parameters: Vec<ds_core::map_engine::ParameterInfo>,
    }

    impl Default for RasterMock {
        fn default() -> Self {
            Self {
                spatial_extent: None,
                default_time: None,
                times: Vec::new(),
                parameter: "value".into(),
                unit: String::new(),
                parameters: Vec::new(),
            }
        }
    }

    impl MapEngine for RasterMock {
        fn default_time(&self) -> Option<DateTime<Utc>> {
            self.default_time
        }
        #[allow(clippy::too_many_arguments)]
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            _w: u32,
            _h: u32,
            _t: Option<DateTime<Utc>>,
            _crs: &OutputCrs,
            _param: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            unimplemented!()
        }
        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "EPSG:3857".into(),
                spatial_extent: self.spatial_extent,
                times: self.times.clone(),
                parameter: self.parameter.clone(),
                unit: self.unit.clone(),
                parameters: self.parameters.clone(),
                vertical: None,
                grid_size: None,
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    struct PointFeatureMock {
        extent: Option<[f64; 4]>,
    }

    impl FeatureEngine for PointFeatureMock {
        fn get_features(&self, _query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            unimplemented!()
        }
        fn get_feature(&self, _id: &str) -> Result<Feature, DataServerError> {
            unimplemented!()
        }
        fn feature_count(&self) -> usize {
            0
        }
        fn spatial_extent(&self) -> Option<[f64; 4]> {
            self.extent
        }
    }

    // ---- Empty/seed helpers ----

    fn empty_edr() -> api_edr::handlers::EdrState {
        api_edr::handlers::EdrState {
            engines: HashMap::new(),
            feature_engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }
    }

    fn empty_features() -> api_features::handlers::FeaturesState {
        api_features::handlers::FeaturesState {
            engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            vector_tileset_ids: Default::default(),
            collection_pages: Default::default(),
        }
    }

    fn empty_wms() -> api_wms::handlers::WmsState {
        api_wms::handlers::WmsState {
            engines: HashMap::new(),
            collections: HashMap::new(),
            styles: HashMap::new(),
            point_engines: HashMap::new(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            rendered_cache: Arc::new(ds_render::RenderedCache::new(1)),
            tile_cache: Arc::new(ds_render::MetaTileCache::new(1)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }
    }

    fn empty_maps() -> api_maps::handlers::MapsState {
        api_maps::handlers::MapsState {
            engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            rendered_cache: Arc::new(ds_render::RenderedCache::new(1)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
            map_tileset_ids: Default::default(),
        }
    }

    fn empty_tiles() -> api_tiles::TilesState {
        api_tiles::TilesState {
            map_engines: HashMap::new(),
            collections: HashMap::new(),
            discovery: Default::default(),
            styles: HashMap::new(),
            feature_engines: HashMap::new(),
            feature_collections: HashMap::new(),
            render_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            rendered_cache: Arc::new(ds_render::RenderedCache::new(1)),
            vector_tile_cache: Arc::new(ds_mvt::VectorTileCache::new(1)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }
    }

    fn empty_tiles_3d() -> api_3dtiles::TilesState3d {
        api_3dtiles::TilesState3d {
            volume_engines: HashMap::new(),
            collections: HashMap::new(),
            colormap: api_3dtiles::default_point_colormap(),
            quantity_styles: HashMap::new(),
            collection_pages: HashMap::new(),
            content_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            base_url: String::new(),
            trust_proxy_headers: Default::default(),
        }
    }

    fn make_state(
        edr: api_edr::handlers::EdrState,
        features: api_features::handlers::FeaturesState,
        maps: api_maps::handlers::MapsState,
        tiles: api_tiles::TilesState,
        wms: api_wms::handlers::WmsState,
    ) -> AdminState {
        make_state_with_3d(edr, features, maps, tiles, wms, empty_tiles_3d())
    }

    fn make_state_with_3d(
        edr: api_edr::handlers::EdrState,
        features: api_features::handlers::FeaturesState,
        maps: api_maps::handlers::MapsState,
        tiles: api_tiles::TilesState,
        wms: api_wms::handlers::WmsState,
        tiles_3d: api_3dtiles::TilesState3d,
    ) -> AdminState {
        Arc::new(ServerState {
            edr: Arc::new(ArcSwap::from_pointee(edr)),
            mcp: None,
            features: Arc::new(ArcSwap::from_pointee(features)),
            wms: Arc::new(ArcSwap::from_pointee(wms)),
            maps: Arc::new(ArcSwap::from_pointee(maps)),
            tiles: Arc::new(ArcSwap::from_pointee(tiles)),
            tiles_3d: Arc::new(ArcSwap::from_pointee(tiles_3d)),
            served_by: Default::default(),
            accepted_load: RwLock::new(None),
            recovery_shutdown: ds_poll::Shutdown::new(),
            config_path: String::new(),
            health: RwLock::new(Vec::new()),
            geotiff_engines: RwLock::new(Vec::new()),
            querydata_engines: RwLock::new(Vec::new()),
            grib_engines: RwLock::new(Vec::new()),
            zarr_engines: RwLock::new(Vec::new()),
            satellite_engines: RwLock::new(Vec::new()),
            netcdf_engines: RwLock::new(Vec::new()),
            netcdf_parameters: RwLock::new(HashMap::new()),
            odim_engines: RwLock::new(Vec::new()),
            odim_volume_engines: RwLock::new(Vec::new()),
            pvol_sites: RwLock::new(HashMap::new()),
            cap_engines: RwLock::new(Vec::new()),
            bufr_engines: RwLock::new(Vec::new()),
            postgis_engines: RwLock::new(Vec::new()),
            nowcast_engines: RwLock::new(Vec::new()),
            station_grid_engines: RwLock::new(Vec::new()),
            period_engines: RwLock::new(Vec::new()),
            reload_lock: Default::default(),
            learned_records: Default::default(),
            admin_token: None,
            admin_failures: crate::admin::admin_failure_budget(),
            style_fingerprint: std::sync::atomic::AtomicU64::new(0),
            last_collections: RwLock::new(HashMap::new()),
            engine_handles: RwLock::new(HashMap::new()),
            wind_handles: RwLock::new(HashMap::new()),
            delivery_delays: Default::default(),
            metrics_body: Default::default(),
            startup: Default::default(),
        })
    }

    fn config(id: &str, apis: &[&str]) -> CollectionConfig {
        CollectionConfig {
            id: id.into(),
            title: format!("{id} title"),
            description: format!("{id} description"),
            data_path: None,
            apis: apis.iter().map(|s| s.to_string()).collect(),
            engine_type: "mock".into(),
            keywords: Vec::new(),
            license: None,
            attribution: None,
            geotiff: None,
            querydata: None,
            wms: None,
            grib: None,
            zarr: None,
            odim: None,
            cap: None,
            postgis: None,
            nowcast: None,
            station_grid: None,
            period: None,
            bufr: None,
            satellite: None,
            netcdf: None,
            csv: None,
            preview: None,
            derive_wind: None,
            derive_geopotential_height: None,
            discovery: None,
            derive_humidity: None,
            allow_insecure_http: false,
            expected_interval: None,
        }
    }

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // ---- Tests ----

    #[test]
    fn manifest_is_empty_when_no_collections_registered() {
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        assert_eq!(m["collections"].as_array().unwrap().len(), 0);
        assert_eq!(m["pagination"]["total"], 0);
        assert!(m["pagination"]["next"].is_null());
    }

    #[test]
    fn manifest_aggregates_edr_collection_with_temporal_extent() {
        let mut edr = empty_edr();
        let engine: Arc<dyn EdrEngine> = Arc::new(EdrMock {
            extent: Some([10.0, 55.0, 30.0, 70.0]),
            times: vec![t("2024-01-01T00:00:00Z"), t("2024-01-02T00:00:00Z")],
        });
        edr.engines.insert("weather".into(), engine);
        edr.collections
            .insert("weather".into(), config("weather", &["edr"]));

        let state = make_state(
            edr,
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);

        let collections = m["collections"].as_array().unwrap();
        assert_eq!(collections.len(), 1);
        let c = &collections[0];
        assert_eq!(c["id"], "weather");
        assert_eq!(c["apis"], serde_json::json!(["edr"]));
        assert_eq!(
            c["spatial_extent"],
            serde_json::json!([10.0, 55.0, 30.0, 70.0])
        );
        let temporal = &c["temporal_extent"];
        assert_eq!(temporal["start"], "2024-01-01T00:00:00+00:00");
        assert_eq!(temporal["end"], "2024-01-02T00:00:00+00:00");
        assert_eq!(temporal["values"].as_array().unwrap().len(), 2);
        assert_eq!(temporal["truncated"], false);
        assert_eq!(temporal["total_values"], 2);
    }

    #[test]
    fn manifest_truncates_temporal_values_at_cap() {
        let mut edr = empty_edr();
        let times: Vec<DateTime<Utc>> = (0..MAX_TEMPORAL_VALUES + 50)
            .map(|i| DateTime::<Utc>::from_timestamp(1_700_000_000 + i as i64 * 60, 0).unwrap())
            .collect();
        let engine: Arc<dyn EdrEngine> = Arc::new(EdrMock {
            extent: None,
            times: times.clone(),
        });
        edr.engines.insert("obs".into(), engine);
        edr.collections
            .insert("obs".into(), config("obs", &["edr"]));

        let state = make_state(
            edr,
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);

        let temporal = &m["collections"][0]["temporal_extent"];
        assert_eq!(
            temporal["values"].as_array().unwrap().len(),
            MAX_TEMPORAL_VALUES
        );
        assert_eq!(temporal["truncated"], true);
        assert_eq!(temporal["total_values"], times.len());
    }

    #[test]
    fn manifest_emits_vector_and_raster_tile_descriptors_when_wired() {
        let mut tiles = empty_tiles();
        // Seed a realistic base_url so the assertions can verify the full
        // `https://…` prefix. An empty base would silently absorb a future
        // regression that drops the base from the URL template.
        tiles.base_url = "https://api.example.com".into();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: Some([-180.0, -85.0, 180.0, 85.0]),
            times: vec![],
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        let feature_engine: Arc<dyn FeatureEngine> = Arc::new(PointFeatureMock {
            extent: Some([20.0, 60.0, 30.0, 70.0]),
        });
        tiles.map_engines.insert("radar".into(), raster);
        tiles
            .collections
            .insert("radar".into(), config("radar", &["tiles"]));
        tiles
            .feature_engines
            .insert("stations".into(), feature_engine);
        tiles.feature_collections.insert(
            "stations".into(),
            config("stations", &["features", "tiles"]),
        );

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);

        let by_id: HashMap<&str, &Value> = m["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["id"].as_str().unwrap(), c))
            .collect();

        // Raster-only collection: tiles.raster present, tiles.vector absent.
        // URL template must carry the absolute base + the *route's* literal
        // path variable names — `{tileMatrixSetId}`/`{tileMatrix}`, not the
        // generic `{tms}`/`{z}` that don't match the axum route.
        let radar = by_id["radar"];
        let raster_url = radar["tiles"]["raster"]["url_template"].as_str().unwrap();
        assert!(
            raster_url.starts_with("https://api.example.com/collections/radar/map/tiles/"),
            "raster url_template must carry the absolute base, got: {raster_url}"
        );
        assert!(
            raster_url.contains("{tileMatrixSetId}") && raster_url.contains("{tileMatrix}"),
            "raster url_template must use the axum route's placeholder names, got: {raster_url}"
        );
        // `radar` has no styles registered in this fixture, so the
        // styled-tile fields must be absent — otherwise we'd advertise a
        // URL the server can't honour. Locks in the conditional emit in
        // `raster_tile_descriptor`.
        assert!(radar["tiles"]["raster"]
            .get("styled_url_template")
            .is_none());
        assert!(radar["tiles"]["raster"].get("default_style").is_none());
        assert!(radar["tiles"].get("vector").is_none());

        // Vector-only collection: tiles.vector present (MVT path); tiles.raster absent.
        let stations = by_id["stations"];
        let vector_url = stations["tiles"]["vector"]["url_template"]
            .as_str()
            .unwrap();
        assert!(
            vector_url.starts_with("https://api.example.com/collections/stations/tiles/"),
            "vector url_template must carry the absolute base, got: {vector_url}"
        );
        assert!(
            vector_url.contains("{tileMatrixSetId}") && vector_url.contains("{tileMatrix}"),
            "vector url_template must use the axum route's placeholder names, got: {vector_url}"
        );
        assert!(
            !vector_url.contains('?'),
            "shared-root vector tiles need no ?f=mvt"
        );
        assert!(stations["tiles"].get("raster").is_none());
    }

    #[tokio::test]
    async fn manifest_handler_honours_proxy_headers() {
        use api_common::JsonQuery;
        use axum::extract::State;
        // Regression guard (#12): the preview manifest's tile URL templates must
        // follow reverse-proxy forwarding headers when trust_proxy_headers is on
        // — this is the /preview/manifest.json endpoint that was initially missed.
        let mut tiles = empty_tiles();
        tiles.base_url = "http://127.0.0.1:8000".into();
        tiles.trust_proxy_headers = ds_core::proxy::TrustedProxyHeaders::Any;
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: Some([-180.0, -85.0, 180.0, 85.0]),
            times: vec![],
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        tiles.map_engines.insert("radar".into(), raster);
        tiles
            .collections
            .insert("radar".into(), config("radar", &["tiles"]));

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );

        let mut req_headers = axum::http::HeaderMap::new();
        req_headers.insert(
            "x-forwarded-host",
            axum::http::HeaderValue::from_static("radar.example.com"),
        );
        req_headers.insert(
            "x-forwarded-proto",
            axum::http::HeaderValue::from_static("https"),
        );

        let resp = manifest_handler(
            State(state),
            JsonQuery(ManifestParams::default()),
            req_headers,
        )
        .await
        .into_response();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let m: Value = serde_json::from_slice(&body).unwrap();

        let url = m["collections"][0]["tiles"]["raster"]["url_template"]
            .as_str()
            .unwrap();
        assert!(
            url.starts_with("https://radar.example.com/collections/radar/map/tiles/"),
            "manifest tile URL must use the proxy host, got: {url}"
        );
    }

    #[test]
    fn pagination_skips_offset_and_caps_at_limit() {
        let mut edr = empty_edr();
        for id in ["alpha", "beta", "gamma", "delta", "epsilon"] {
            edr.collections.insert(id.into(), config(id, &["edr"]));
        }

        let state = make_state(
            edr,
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let m = build_manifest(&state, 1, 2);

        assert_eq!(m["pagination"]["total"], 5);
        assert_eq!(m["pagination"]["offset"], 1);
        assert_eq!(m["pagination"]["limit"], 2);
        assert_eq!(m["pagination"]["returned"], 2);
        assert_eq!(m["pagination"]["next"], 3);

        // Ids appear in sorted order — alpha, beta, delta, epsilon, gamma —
        // so offset=1 skips alpha and returns [beta, delta].
        let ids: Vec<&str> = m["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["beta", "delta"]);
    }

    #[test]
    fn pagination_next_is_null_on_last_page() {
        let mut edr = empty_edr();
        edr.collections
            .insert("only".into(), config("only", &["edr"]));

        let state = make_state(
            edr,
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        assert!(m["pagination"]["next"].is_null());
    }

    #[test]
    fn collection_in_multiple_apis_appears_once() {
        let mut edr = empty_edr();
        let mut features = empty_features();
        edr.engines.insert(
            "dual".into(),
            Arc::new(EdrMock {
                extent: None,
                times: Vec::new(),
            }),
        );
        edr.collections
            .insert("dual".into(), config("dual", &["edr", "features"]));
        features
            .engines
            .insert("dual".into(), Arc::new(PointFeatureMock { extent: None }));
        features
            .collections
            .insert("dual".into(), config("dual", &["edr", "features"]));

        let state = make_state(edr, features, empty_maps(), empty_tiles(), empty_wms());
        let m = build_manifest(&state, 0, 100);
        assert_eq!(m["collections"].as_array().unwrap().len(), 1);
        assert_eq!(
            m["collections"][0]["apis"],
            serde_json::json!(["edr", "features"])
        );
    }

    #[test]
    fn temporal_extent_shape_is_stable_when_engine_omits_available_times() {
        // Regression: engines that implement `get_temporal_extent()` but
        // leave `get_available_times()` at its default `None` (CSV,
        // PostGIS, QueryData) used to produce `{"start","end"}` only,
        // breaking UI clients that read `.values`/`.truncated`/
        // `.total_values` without a null-guard. Manifest now always emits
        // those three fields with empty defaults.
        struct IntervalOnlyMock {
            interval: (DateTime<Utc>, DateTime<Utc>),
        }
        impl EdrEngine for IntervalOnlyMock {
            fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
                Ok(LocationSnapshot::empty())
            }
            fn query_location(
                &self,
                _: &str,
                _: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _: Option<&[String]>,
                _: Option<&[f64]>,
                _: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                unimplemented!()
            }
            fn get_parameters(&self) -> Vec<String> {
                Vec::new()
            }
            fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
                Some(self.interval)
            }
            fn get_spatial_extent(&self) -> Option<[f64; 4]> {
                None
            }
            // Note: no `get_available_times` override — falls back to default `None`.
        }
        let mut edr = empty_edr();
        let engine: Arc<dyn EdrEngine> = Arc::new(IntervalOnlyMock {
            interval: (
                "2024-01-01T00:00:00Z".parse().unwrap(),
                "2024-01-02T00:00:00Z".parse().unwrap(),
            ),
        });
        edr.engines.insert("obs".into(), engine);
        edr.collections
            .insert("obs".into(), config("obs", &["edr"]));
        let state = make_state(
            edr,
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        let temporal = &m["collections"][0]["temporal_extent"];
        assert_eq!(temporal["start"], "2024-01-01T00:00:00+00:00");
        assert_eq!(temporal["end"], "2024-01-02T00:00:00+00:00");
        assert_eq!(
            temporal["values"],
            serde_json::json!([]),
            "values key must be present (as empty array) even when get_available_times() is None"
        );
        assert_eq!(temporal["truncated"], false);
        assert_eq!(temporal["total_values"], 0);
    }

    #[test]
    fn temporal_extent_prefers_the_map_axis_when_edr_serves_a_different_product() {
        // #661: a nowcast collection serves its motion field over EDR, valid
        // at the generation ANCHORS (past), while its map axis is the
        // forecast leads (future). The slider drives the map surface, so
        // the map axis must win — taking the EDR instants would collapse
        // the slider onto two past stops and hide every extrapolated frame.
        let anchor = "2024-01-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let anchors = vec![anchor - chrono::Duration::minutes(5), anchor];
        let leads: Vec<DateTime<Utc>> = (0..=12)
            .map(|i| anchor + chrono::Duration::minutes(5 * i))
            .collect();

        let mut edr = empty_edr();
        let edr_engine: Arc<dyn EdrEngine> = Arc::new(EdrMock {
            extent: Some([0.0, 0.0, 10.0, 10.0]),
            times: anchors.clone(),
        });
        edr.engines.insert("nowcast".into(), edr_engine);
        edr.collections
            .insert("nowcast".into(), config("nowcast", &["edr", "wms"]));

        let mut wms = empty_wms();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: Some([0.0, 0.0, 10.0, 10.0]),
            times: leads.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        wms.engines.insert("nowcast".into(), raster);
        wms.collections
            .insert("nowcast".into(), config("nowcast", &["edr", "wms"]));

        let state = make_state(edr, empty_features(), empty_maps(), empty_tiles(), wms);
        let m = build_manifest(&state, 0, 100);
        let temporal = &m["collections"][0]["temporal_extent"];

        assert_eq!(temporal["start"], leads[0].to_rfc3339());
        assert_eq!(temporal["end"], leads[12].to_rfc3339());
        assert_eq!(
            temporal["values"].as_array().map(|a| a.len()),
            Some(13),
            "slider stops must be the map axis (anchor + 12 leads), not the EDR anchors"
        );
    }

    #[test]
    fn temporal_extent_values_fall_back_to_raster_times_when_edr_lacks_them() {
        // Regression guard for the round-4 fix in `resolve_temporal_extent`.
        // Some engines (notably geotiff/radar) expose discrete timestep
        // instants only through their raster surface — `get_available_times`
        // returns `None`, but `MapEngine::raster_info().times` has the list.
        // The manifest must merge: take the EDR interval (canonical), and
        // backfill `values` from raster_info() when EDR doesn't expose them.
        // Without the fallback, the preview's time slider has no stops to
        // snap to even though the data has discrete steps.
        let times = vec![
            "2024-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
            "2024-01-01T01:00:00Z".parse::<DateTime<Utc>>().unwrap(),
            "2024-01-01T02:00:00Z".parse::<DateTime<Utc>>().unwrap(),
        ];

        struct IntervalOnlyEdr {
            interval: (DateTime<Utc>, DateTime<Utc>),
        }
        impl EdrEngine for IntervalOnlyEdr {
            fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
                Ok(LocationSnapshot::empty())
            }
            fn query_location(
                &self,
                _: &str,
                _: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _: Option<&[String]>,
                _: Option<&[f64]>,
                _: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                unimplemented!()
            }
            fn get_parameters(&self) -> Vec<String> {
                Vec::new()
            }
            fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
                Some(self.interval)
            }
            fn get_spatial_extent(&self) -> Option<[f64; 4]> {
                None
            }
            // No `get_available_times` override — defaults to `None`.
        }

        // Use a deliberately wider EDR interval than the raster's discrete
        // timesteps so the test catches the "interval/values divergence"
        // bug: a slider with three 1-hour stops should not report a 24-hour
        // span in the card header.
        let wide_edr_interval = (
            "2023-12-31T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
            "2024-01-02T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
        );

        let mut edr = empty_edr();
        let edr_engine: Arc<dyn EdrEngine> = Arc::new(IntervalOnlyEdr {
            interval: wide_edr_interval,
        });
        edr.engines.insert("radar".into(), edr_engine);
        edr.collections
            .insert("radar".into(), config("radar", &["edr", "tiles"]));

        let mut tiles = empty_tiles();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: Some([0.0, 0.0, 10.0, 10.0]),
            times: times.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        tiles.map_engines.insert("radar".into(), raster);
        tiles
            .collections
            .insert("radar".into(), config("radar", &["edr", "tiles"]));

        let state = make_state(edr, empty_features(), empty_maps(), tiles, empty_wms());
        let m = build_manifest(&state, 0, 100);
        let temporal = &m["collections"][0]["temporal_extent"];

        // Interval must come from the *values* source (raster), not from EDR's
        // wider span. Without this anchoring, the card's Time row would show
        // 2023-12-31→2024-01-02 while the slider only has 00/01/02 stops.
        assert_eq!(temporal["start"], "2024-01-01T00:00:00+00:00");
        assert_eq!(temporal["end"], "2024-01-01T02:00:00+00:00");
        assert_eq!(
            temporal["values"].as_array().map(|a| a.len()),
            Some(3),
            "values must be backfilled from RasterMock.times when EDR's \
             get_available_times returns None — otherwise the preview slider \
             has no stops to snap to"
        );
        assert_eq!(temporal["total_values"], 3);
        assert_eq!(temporal["truncated"], false);
    }

    #[test]
    fn wms_only_collection_surfaces_extent_and_styles() {
        // Regression guard for the discovery gap flagged in review: a
        // collection with `apis = ["wms"]` only (no EDR/Maps/Tiles
        // surface) must still get its extent + temporal + styles fields
        // populated from the WMS state.
        let mut wms = empty_wms();
        let times = vec![
            "2024-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
            "2024-01-01T01:00:00Z".parse::<DateTime<Utc>>().unwrap(),
        ];
        let engine: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: Some([10.0, 55.0, 30.0, 70.0]),
            times: times.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        wms.engines.insert("radar-wms".into(), engine);
        wms.collections
            .insert("radar-wms".into(), config("radar-wms", &["wms"]));
        let mut styles = HashMap::new();
        styles.insert(
            "default".to_string(),
            ds_render::StyleInfo {
                name: "default".to_string(),
                title: "Default".to_string(),
                palette: ds_render::builtin_palette_arc("viridis").unwrap(),
                colormap: Arc::new(ds_render::LutColorMap::from_builtin(
                    ds_render::BuiltinColormap::Viridis,
                    0.0,
                    1.0,
                )),
                min: 0.0,
                max: 1.0,
                parameter: None,
                contour: None,
            },
        );
        wms.styles.insert("radar-wms".into(), styles);

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            empty_tiles(),
            wms,
        );
        let m = build_manifest(&state, 0, 100);
        let c = &m["collections"][0];
        assert_eq!(c["id"], "radar-wms");
        assert_eq!(c["apis"], serde_json::json!(["wms"]));
        assert_eq!(
            c["spatial_extent"],
            serde_json::json!([10.0, 55.0, 30.0, 70.0])
        );
        let temporal = &c["temporal_extent"];
        assert!(
            temporal["start"].is_string(),
            "WMS-only collection should expose temporal start, got: {temporal}"
        );
        assert_eq!(temporal["total_values"], 2);
        let styles_array = c["styles"].as_array().expect("styles must be present");
        assert_eq!(styles_array.len(), 1);
        assert_eq!(styles_array[0]["id"], "default");
        // WMS-only collections have no `tiles` block (no MVT or raster-tile
        // route exists). Worth asserting because a future refactor might
        // accidentally synthesise one.
        assert!(c.get("tiles").is_none());
    }

    /// #567: a style only some parameter layers offer is listed with those
    /// parameters, whose tiles it draws, and is never the default style.
    #[test]
    fn styles_of_some_parameters_name_them() {
        let style = |name: &str| ds_render::StyleInfo {
            name: name.to_string(),
            title: name.to_uppercase(),
            palette: ds_render::builtin_palette_arc("viridis").unwrap(),
            colormap: Arc::new(ds_render::LutColorMap::from_builtin(
                ds_render::BuiltinColormap::Viridis,
                0.0,
                1.0,
            )),
            min: 0.0,
            max: 1.0,
            parameter: None,
            contour: None,
        };
        let layer = |names: &[&str]| -> HashMap<String, ds_render::StyleInfo> {
            names.iter().map(|n| (n.to_string(), style(n))).collect()
        };
        let parameter = |name: &str| ds_core::map_engine::ParameterInfo {
            name: name.into(),
            title: name.into(),
            unit: String::new(),
        };
        let mut tiles = empty_tiles();
        tiles.map_engines.insert(
            "nwp".into(),
            Arc::new(RasterMock {
                parameter: "t".into(),
                parameters: ["msl", "rh", "t"].map(parameter).into(),
                ..RasterMock::default()
            }),
        );
        tiles
            .collections
            .insert("nwp".into(), config("nwp", &["tiles"]));
        for (key, names) in [
            ("nwp", &["default", "grey"][..]),
            ("nwp/msl", &["default", "grey", "contours"]),
            ("nwp/rh", &["default", "grey"]),
            ("nwp/t", &["default", "grey", "contours"]),
        ] {
            tiles.styles.insert(key.into(), layer(names));
        }
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        let c = &m["collections"][0];
        assert_eq!(
            c["styles"],
            json!([
                {"id": "default", "title": "DEFAULT"},
                {"id": "grey", "title": "GREY"},
                {"id": "contours", "title": "CONTOURS", "parameters": ["msl", "t"]},
            ])
        );
        assert_eq!(c["tiles"]["raster"]["default_style"], "default");
    }

    #[test]
    fn alert_default_survives_future_axis_and_preview_window() {
        let now = "2026-09-16T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let future = now + chrono::Duration::days(2);
        let mut wms = empty_wms();
        wms.engines.insert(
            "alerts".into(),
            Arc::new(RasterMock {
                default_time: Some(now),
                times: vec![now, future],
                ..RasterMock::default()
            }),
        );
        let config = config_with_window("alerts", &["wms"], "PT1H");
        let temporal = resolve_temporal_extent(
            "alerts",
            Some(&config),
            &empty_edr(),
            &empty_maps(),
            &empty_tiles(),
            &wms,
        )
        .unwrap();
        assert_eq!(temporal["default"], now.to_rfc3339());
        assert_eq!(
            temporal["values"],
            json!([now.to_rfc3339(), future.to_rfc3339()])
        );
    }

    // -----------------------------------------------------------------------
    // [collections.preview] tests
    // -----------------------------------------------------------------------

    fn config_with_window(id: &str, apis: &[&str], window: &str) -> CollectionConfig {
        let mut c = config(id, apis);
        c.preview = Some(ds_core::config::PreviewConfig {
            time_window: Some(window.into()),
        });
        c
    }

    #[test]
    fn preview_time_window_filters_values_to_recent_slice() {
        // 100 timesteps spanning 50h at 30-min cadence. `time_window = "PT12H"`
        // should retain only the last ~24 entries (12h × 2/hour) plus the
        // anchor itself.
        let start = "2026-05-13T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let times: Vec<DateTime<Utc>> = (0..100)
            .map(|i| start + chrono::Duration::minutes(30 * i as i64))
            .collect();
        let latest = *times.last().unwrap();

        let mut tiles = empty_tiles();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: Some([0.0, 0.0, 1.0, 1.0]),
            times: times.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        tiles.map_engines.insert("radar".into(), raster);
        tiles.collections.insert(
            "radar".into(),
            config_with_window("radar", &["tiles"], "PT12H"),
        );

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        let temporal = &m["collections"][0]["temporal_extent"];
        let values = temporal["values"].as_array().expect("values present");

        // 12h window over a 30-min cadence = 24 entries plus the anchor = 25.
        assert_eq!(values.len(), 25, "12h × 2/hour + anchor = 25 entries");
        let cutoff = latest - chrono::Duration::hours(12);
        for v in values {
            let parsed: DateTime<Utc> = v.as_str().unwrap().parse().unwrap();
            assert!(
                parsed >= cutoff,
                "value {v} is older than the 12h cutoff {cutoff}"
            );
        }
        // Interval must re-anchor to the filtered slice — otherwise the card
        // header reports a 50h span while the slider only reaches 12h.
        assert_eq!(&temporal["start"], values.first().unwrap());
        assert_eq!(&temporal["end"], values.last().unwrap());
        // `truncated` follows the post-filter length vs MAX_TEMPORAL_VALUES.
        assert_eq!(temporal["truncated"], false);
    }

    #[test]
    fn preview_time_window_unset_returns_unfiltered_values() {
        let start = "2026-05-13T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let times: Vec<DateTime<Utc>> = (0..6)
            .map(|i| start + chrono::Duration::hours(i as i64))
            .collect();

        let mut tiles = empty_tiles();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: None,
            times: times.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        tiles.map_engines.insert("radar".into(), raster);
        tiles
            .collections
            .insert("radar".into(), config("radar", &["tiles"]));

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        let temporal = &m["collections"][0]["temporal_extent"];
        assert_eq!(temporal["values"].as_array().map(|a| a.len()), Some(6));
    }

    #[test]
    fn preview_time_window_invalid_is_warning_not_error() {
        // A bad duration string should not 500 the request — the manifest
        // should fall back to the unfiltered values and the operator gets
        // a `WARN` line. This protects against the manifest endpoint
        // becoming a config-error tripwire when an operator typos.
        let start = "2026-05-13T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let times: Vec<DateTime<Utc>> = (0..4)
            .map(|i| start + chrono::Duration::hours(i as i64))
            .collect();

        let mut tiles = empty_tiles();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            spatial_extent: None,
            times: times.clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
        });
        tiles.map_engines.insert("radar".into(), raster);
        tiles.collections.insert(
            "radar".into(),
            config_with_window("radar", &["tiles"], "not-a-duration"),
        );

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        let temporal = &m["collections"][0]["temporal_extent"];
        assert_eq!(
            temporal["values"].as_array().map(|a| a.len()),
            Some(4),
            "invalid time_window must be ignored, not applied"
        );
    }

    // -----------------------------------------------------------------------
    // `parameters` array tests
    // -----------------------------------------------------------------------

    #[test]
    fn manifest_emits_parameters_for_multi_param_raster() {
        use ds_core::model::ParameterDescription;
        // Mock EdrEngine returning three parameters; RasterMock supplies the
        // tile descriptor so the dropdown surfaces in the SPA.
        struct MultiParamEdr;
        impl EdrEngine for MultiParamEdr {
            fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
                Ok(LocationSnapshot::empty())
            }
            fn query_location(
                &self,
                _: &str,
                _: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _: Option<&[String]>,
                _: Option<&[f64]>,
                _: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                unimplemented!()
            }
            fn get_parameters(&self) -> Vec<String> {
                vec!["2t".into(), "msl".into(), "10u".into()]
            }
            fn get_parameter_descriptions(&self) -> Arc<ds_core::model::ParameterDescriptions> {
                let mut m = ds_core::model::ParameterDescriptions::new();
                m.insert(
                    "2t".into(),
                    ParameterDescription {
                        label: "2 metre temperature".into(),
                        unit: "K".into(),
                        observed_property: "2t".into(),
                        standard_name: None,
                    },
                );
                m.insert(
                    "msl".into(),
                    ParameterDescription {
                        label: "Mean sea level pressure".into(),
                        unit: "Pa".into(),
                        observed_property: "msl".into(),
                        standard_name: None,
                    },
                );
                m.insert(
                    "10u".into(),
                    ParameterDescription {
                        label: "10 metre U wind".into(),
                        unit: "m/s".into(),
                        observed_property: "10u".into(),
                        standard_name: None,
                    },
                );
                Arc::new(m)
            }
            fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
                None
            }
            fn get_spatial_extent(&self) -> Option<[f64; 4]> {
                None
            }
        }

        let mut edr = empty_edr();
        let edr_engine: Arc<dyn EdrEngine> = Arc::new(MultiParamEdr);
        edr.engines.insert("ecmwf-fc".into(), edr_engine);
        edr.collections
            .insert("ecmwf-fc".into(), config("ecmwf-fc", &["edr", "tiles"]));

        let mut tiles = empty_tiles();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock {
            default_time: None,
            parameter: "2t".into(),
            unit: "K".into(),
            // GRIB shape: raster exposes the same param set as EDR.
            parameters: vec![
                ds_core::map_engine::ParameterInfo {
                    name: "2t".into(),
                    title: "Temperature".into(),
                    unit: "K".into(),
                },
                ds_core::map_engine::ParameterInfo {
                    name: "msl".into(),
                    title: "Pressure".into(),
                    unit: "hPa".into(),
                },
                ds_core::map_engine::ParameterInfo {
                    name: "10u".into(),
                    title: "Wind U".into(),
                    unit: "".into(),
                },
            ],
            ..RasterMock::default()
        });
        tiles.map_engines.insert("ecmwf-fc".into(), raster);
        tiles
            .collections
            .insert("ecmwf-fc".into(), config("ecmwf-fc", &["edr", "tiles"]));

        let state = make_state(edr, empty_features(), empty_maps(), tiles, empty_wms());
        let m = build_manifest(&state, 0, 100);
        let params = m["collections"][0]["parameters"]
            .as_array()
            .expect("parameters array");
        assert_eq!(params.len(), 3);
        // Sorted by name → 10u, 2t, msl
        assert_eq!(params[0]["name"], "10u");
        assert_eq!(params[1]["name"], "2t");
        assert_eq!(params[2]["name"], "msl");
        assert_eq!(params[1]["unit"], "K");
        assert_eq!(params[1]["title"], "2 metre temperature");
    }

    #[test]
    fn manifest_keeps_raster_units_without_an_edr_engine() {
        let mut tiles = empty_tiles();
        tiles.map_engines.insert(
            "mixed".into(),
            Arc::new(RasterMock {
                parameters: [("t2m", "°C"), ("msl", "hPa"), ("ws", "m/s")]
                    .map(|(name, unit)| ds_core::map_engine::ParameterInfo {
                        name: name.into(),
                        title: name.into(),
                        unit: unit.into(),
                    })
                    .into(),
                ..RasterMock::default()
            }),
        );
        tiles
            .collections
            .insert("mixed".into(), config("mixed", &["tiles"]));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let manifest = build_manifest(&state, 0, 100);
        let parameters = manifest["collections"][0]["parameters"].as_array().unwrap();
        assert_eq!(
            parameters
                .iter()
                .map(|p| (p["name"].as_str().unwrap(), p["unit"].as_str().unwrap()))
                .collect::<Vec<_>>(),
            vec![("msl", "hPa"), ("t2m", "°C"), ("ws", "m/s")]
        );
    }

    /// A parameter with its own time axis carries it as `temporal_extent`,
    /// windowed like the collection's; one on the collection axis doesn't.
    #[test]
    fn manifest_emits_per_parameter_time_axes() {
        struct Lagging {
            inner: RasterMock,
            lagging: Vec<DateTime<Utc>>,
        }
        impl MapEngine for Lagging {
            #[allow(clippy::too_many_arguments)]
            fn get_raster_tile(
                &self,
                _bbox: [f64; 4],
                _w: u32,
                _h: u32,
                _t: Option<DateTime<Utc>>,
                _crs: &OutputCrs,
                _param: Option<&str>,
                _z: Option<f64>,
                _reference_time: Option<DateTime<Utc>>,
            ) -> Result<RasterTile, DataServerError> {
                unimplemented!()
            }
            fn raster_info(&self) -> RasterInfo {
                self.inner.raster_info()
            }
            fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
                (parameter == "cloud_top").then(|| Arc::from(self.lagging.clone()))
            }
        }

        // IR every 10 minutes 00:00–03:00; cloud top lags by 20 minutes.
        let start = t("2026-09-27T00:00:00Z");
        let step = |i: i64| start + chrono::Duration::minutes(10 * i);
        let union: Vec<DateTime<Utc>> = (0..=18).map(step).collect();
        let lagging: Vec<DateTime<Utc>> = (0..=16).map(step).collect();
        let parameters = ["cloud_top", "ir"]
            .map(|name| ds_core::map_engine::ParameterInfo {
                name: name.into(),
                title: name.into(),
                unit: "K".into(),
            })
            .into();
        let mut tiles = empty_tiles();
        tiles.map_engines.insert(
            "sat".into(),
            Arc::new(Lagging {
                inner: RasterMock {
                    times: union,
                    parameters,
                    ..RasterMock::default()
                },
                lagging,
            }),
        );
        tiles
            .collections
            .insert("sat".into(), config_with_window("sat", &["tiles"], "PT1H"));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let manifest = build_manifest(&state, 0, 100);
        let collection = &manifest["collections"][0];
        let params = collection["parameters"].as_array().unwrap();

        // The collection axis is the windowed union: 02:00–03:00.
        let collection_values = collection["temporal_extent"]["values"].as_array().unwrap();
        assert_eq!(collection_values.len(), 7);
        assert_eq!(collection_values[6], step(18).to_rfc3339());

        // Cloud top: its own latest (02:40) anchors its own window.
        let own = &params[0]["temporal_extent"];
        assert_eq!(params[0]["name"], "cloud_top");
        let values: Vec<&str> = own["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            values,
            (10..=16).map(|i| step(i).to_rfc3339()).collect::<Vec<_>>()
        );
        assert_eq!(own["start"], step(10).to_rfc3339());
        assert_eq!(own["end"], step(16).to_rfc3339());
        assert_eq!(own["total_values"], 7);
        assert!(own.get("default").is_none());

        // IR shares the collection axis: no per-parameter extent.
        assert_eq!(params[1]["name"], "ir");
        assert!(params[1].get("temporal_extent").is_none());
    }

    /// RGB composites (#819) join the parameter list, marked `composite`
    /// with no unit and their own time axis, so the SPA can select them.
    #[test]
    fn manifest_lists_composites_with_their_own_time_axis() {
        use ds_core::map_engine::{CompositeChannel, CompositeDef};
        struct WithComposite {
            inner: RasterMock,
            shared: Vec<DateTime<Utc>>,
            composites: Arc<[CompositeDef]>,
        }
        impl MapEngine for WithComposite {
            #[allow(clippy::too_many_arguments)]
            fn get_raster_tile(
                &self,
                _bbox: [f64; 4],
                _w: u32,
                _h: u32,
                _t: Option<DateTime<Utc>>,
                _crs: &OutputCrs,
                _param: Option<&str>,
                _z: Option<f64>,
                _reference_time: Option<DateTime<Utc>>,
            ) -> Result<RasterTile, DataServerError> {
                unimplemented!()
            }
            fn raster_info(&self) -> RasterInfo {
                self.inner.raster_info()
            }
            fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
                (parameter == "rgb").then(|| Arc::from(self.shared.clone()))
            }
            fn composites(&self) -> Arc<[CompositeDef]> {
                self.composites.clone()
            }
        }

        let channel = |parameter: &str| CompositeChannel {
            parameter: parameter.into(),
            minus: None,
            min: 300.0,
            max: 200.0,
            gamma: 1.0,
        };
        let shared = vec![t("2026-09-27T00:00:00Z"), t("2026-09-27T00:10:00Z")];
        let parameters = ["ir", "cloud_top"]
            .map(|name| ds_core::map_engine::ParameterInfo {
                name: name.into(),
                title: name.into(),
                unit: "K".into(),
            })
            .into();
        let mut tiles = empty_tiles();
        tiles.map_engines.insert(
            "sat".into(),
            Arc::new(WithComposite {
                inner: RasterMock {
                    parameters,
                    ..RasterMock::default()
                },
                shared: shared.clone(),
                composites: Arc::from([CompositeDef {
                    name: "rgb".into(),
                    title: "IR and cloud top".into(),
                    channels: [channel("ir"), channel("cloud_top"), channel("ir")],
                }]),
            }),
        );
        tiles
            .collections
            .insert("sat".into(), config("sat", &["tiles"]));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let manifest = build_manifest(&state, 0, 100);
        let params = manifest["collections"][0]["parameters"].as_array().unwrap();
        let names: Vec<&str> = params.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["cloud_top", "ir", "rgb"]);
        let rgb = &params[2];
        assert_eq!(rgb["title"], "IR and cloud top");
        assert_eq!(rgb["unit"], "");
        assert_eq!(rgb["composite"], true);
        let values: Vec<&str> = rgb["temporal_extent"]["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            values,
            shared.iter().map(|t| t.to_rfc3339()).collect::<Vec<_>>()
        );
        assert!(params[0].get("composite").is_none());
    }

    #[test]
    fn manifest_omits_parameters_when_raster_is_single_band_even_if_edr_multi_param() {
        // Reviewer scenario: single-band raster engine (empty
        // `raster_info().parameters`) shares a collection ID with a
        // multi-param EDR engine. The tile handler ignores `parameter-name=`
        // for single-band engines, so emitting EDR's multi-param list would
        // give the user a dropdown whose selections are silently ignored at
        // render time. The manifest must instead drop the `parameters` field
        // so the SPA shows no dropdown.
        use ds_core::model::ParameterDescription;

        struct MultiParamEdrShim;
        impl EdrEngine for MultiParamEdrShim {
            fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
                Ok(LocationSnapshot::empty())
            }
            fn query_location(
                &self,
                _: &str,
                _: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _: Option<&[String]>,
                _: Option<&[f64]>,
                _: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                unimplemented!()
            }
            fn get_parameters(&self) -> Vec<String> {
                vec!["a".into(), "b".into()]
            }
            fn get_parameter_descriptions(&self) -> Arc<ds_core::model::ParameterDescriptions> {
                let mut m = ds_core::model::ParameterDescriptions::new();
                for n in ["a", "b"] {
                    m.insert(
                        n.to_string(),
                        ParameterDescription {
                            label: n.to_string(),
                            unit: String::new(),
                            observed_property: n.into(),
                            standard_name: None,
                        },
                    );
                }
                Arc::new(m)
            }
            fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
                None
            }
            fn get_spatial_extent(&self) -> Option<[f64; 4]> {
                None
            }
        }

        let mut edr = empty_edr();
        edr.engines
            .insert("single-band".into(), Arc::new(MultiParamEdrShim));
        edr.collections.insert(
            "single-band".into(),
            config("single-band", &["edr", "tiles"]),
        );

        let mut tiles = empty_tiles();
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock::default());
        tiles.map_engines.insert("single-band".into(), raster);
        tiles.collections.insert(
            "single-band".into(),
            config("single-band", &["edr", "tiles"]),
        );

        let state = make_state(edr, empty_features(), empty_maps(), tiles, empty_wms());
        let m = build_manifest(&state, 0, 100);
        assert!(
            m["collections"][0].get("parameters").is_none(),
            "single-band raster + multi-param EDR must NOT emit a parameters \
             dropdown — the tile handler silently ignores parameter-name for \
             single-band engines"
        );
    }

    #[test]
    fn manifest_omits_parameters_for_vector_only_collection() {
        // FeatureEngine collections aren't parameterised; emitting the array
        // would just clutter the manifest and confuse the SPA dropdown.
        let mut tiles = empty_tiles();
        let feature: Arc<dyn FeatureEngine> = Arc::new(PointFeatureMock {
            extent: Some([0.0, 0.0, 1.0, 1.0]),
        });
        tiles.feature_engines.insert("stations".into(), feature);
        tiles
            .feature_collections
            .insert("stations".into(), config("stations", &["tiles"]));

        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let m = build_manifest(&state, 0, 100);
        assert!(m["collections"][0].get("parameters").is_none());
    }

    #[test]
    fn manifest_parameters_intersect_with_raster_renderable_set() {
        // Reviewer scenario: EDR advertises a param the raster engine can't
        // render (a derived/queryable-only field). The dropdown must be the
        // intersection so a user can never select a value that 400s at the
        // tile route.
        use ds_core::model::ParameterDescription;

        struct WideEdr;
        impl EdrEngine for WideEdr {
            fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
                Ok(LocationSnapshot::empty())
            }
            fn query_location(
                &self,
                _: &str,
                _: Option<(DateTime<Utc>, DateTime<Utc>)>,
                _: Option<&[String]>,
                _: Option<&[f64]>,
                _: Option<DateTime<Utc>>,
            ) -> Result<CoverageResponse, DataServerError> {
                unimplemented!()
            }
            fn get_parameters(&self) -> Vec<String> {
                vec!["2t".into(), "msl".into(), "derived_index".into()]
            }
            fn get_parameter_descriptions(&self) -> Arc<ds_core::model::ParameterDescriptions> {
                let mut m = ds_core::model::ParameterDescriptions::new();
                m.insert(
                    "2t".into(),
                    ParameterDescription {
                        label: "Temperature".into(),
                        unit: "K".into(),
                        observed_property: "2t".into(),
                        standard_name: None,
                    },
                );
                m.insert(
                    "msl".into(),
                    ParameterDescription {
                        label: "Mean SLP".into(),
                        unit: "Pa".into(),
                        observed_property: "msl".into(),
                        standard_name: None,
                    },
                );
                m.insert(
                    "derived_index".into(),
                    ParameterDescription {
                        label: "Derived index".into(),
                        unit: "1".into(),
                        observed_property: "derived_index".into(),
                        standard_name: None,
                    },
                );
                Arc::new(m)
            }
            fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
                None
            }
            fn get_spatial_extent(&self) -> Option<[f64; 4]> {
                None
            }
        }

        /// MapEngine that only exposes 2 of the EDR's 3 parameters.
        struct PartialRaster;
        impl MapEngine for PartialRaster {
            #[allow(clippy::too_many_arguments)]
            fn get_raster_tile(
                &self,
                _: [f64; 4],
                _: u32,
                _: u32,
                _: Option<DateTime<Utc>>,
                _: &OutputCrs,
                _: Option<&str>,
                _: Option<f64>,
                _: Option<DateTime<Utc>>,
            ) -> Result<RasterTile, DataServerError> {
                unimplemented!()
            }
            fn raster_info(&self) -> RasterInfo {
                RasterInfo {
                    native_crs: "EPSG:4326".into(),
                    spatial_extent: None,
                    times: vec![],
                    parameter: "2t".into(),
                    unit: "K".into(),
                    // Note: "derived_index" is intentionally absent.
                    parameters: vec![
                        ds_core::map_engine::ParameterInfo {
                            name: "2t".into(),
                            title: "Temperature".into(),
                            unit: "K".into(),
                        },
                        ds_core::map_engine::ParameterInfo {
                            name: "msl".into(),
                            title: "Mean SLP".into(),
                            unit: "hPa".into(),
                        },
                    ],
                    vertical: None,
                    grid_size: None,
                    layer_subtitle: None,
                    reference_times: Vec::new(),
                    native_grid: None,
                }
            }
        }

        let mut edr = empty_edr();
        let e: Arc<dyn EdrEngine> = Arc::new(WideEdr);
        edr.engines.insert("ecmwf-fc".into(), e);
        edr.collections
            .insert("ecmwf-fc".into(), config("ecmwf-fc", &["edr", "tiles"]));

        let mut tiles = empty_tiles();
        let r: Arc<dyn MapEngine> = Arc::new(PartialRaster);
        tiles.map_engines.insert("ecmwf-fc".into(), r);
        tiles
            .collections
            .insert("ecmwf-fc".into(), config("ecmwf-fc", &["edr", "tiles"]));

        let state = make_state(edr, empty_features(), empty_maps(), tiles, empty_wms());
        let m = build_manifest(&state, 0, 100);
        let params = m["collections"][0]["parameters"]
            .as_array()
            .expect("parameters array");
        // Only the renderable subset. EDR's rich "Temperature" label + "K"
        // unit should still propagate for the surviving "2t" entry.
        assert_eq!(params.len(), 2);
        let names: Vec<&str> = params.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["2t", "msl"]);
        assert!(!names.contains(&"derived_index"));
        assert_eq!(params[0]["unit"], "K");
        assert_eq!(params[0]["title"], "Temperature");
    }

    /// The engine's default parameter (`raster_info().parameter`, what Maps
    /// and WMS render without `parameter-name`) is marked, in a list that
    /// stays alphabetical (#1134): a radar volume's `CELLS` sorts first, but
    /// the SPA must open on `DBZH`.
    #[test]
    fn manifest_marks_the_engines_default_parameter() {
        let mut tiles = empty_tiles();
        tiles.map_engines.insert(
            "site".into(),
            Arc::new(RasterMock {
                parameter: "DBZH".into(),
                unit: "dBZ".into(),
                parameters: [("VRADH", "m/s"), ("CELLS", "dBZ"), ("DBZH", "dBZ")]
                    .map(|(name, unit)| ds_core::map_engine::ParameterInfo {
                        name: name.into(),
                        title: name.into(),
                        unit: unit.into(),
                    })
                    .into(),
                ..RasterMock::default()
            }),
        );
        tiles
            .collections
            .insert("site".into(), config("site", &["tiles"]));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let manifest = build_manifest(&state, 0, 100);
        let params = manifest["collections"][0]["parameters"].as_array().unwrap();
        let names: Vec<&str> = params.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["CELLS", "DBZH", "VRADH"],
            "the list stays alphabetical"
        );
        let defaults: Vec<&str> = params
            .iter()
            .filter(|p| p["default"] == json!(true))
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(defaults, ["DBZH"]);
        assert!(params[0].get("default").is_none());
        assert!(params[2].get("default").is_none());
    }

    /// A default the parameter list does not hold marks nothing: the SPA
    /// then falls back to the first entry.
    #[test]
    fn manifest_marks_no_default_outside_the_parameter_list() {
        let mut tiles = empty_tiles();
        tiles.map_engines.insert(
            "grid".into(),
            Arc::new(RasterMock {
                // A default the list does not name, as GRIB's hard-coded
                // fallback can be.
                parameter: "value".into(),
                parameters: ["msl", "t2m"]
                    .map(|name| ds_core::map_engine::ParameterInfo {
                        name: name.into(),
                        title: name.into(),
                        unit: String::new(),
                    })
                    .into(),
                ..RasterMock::default()
            }),
        );
        tiles
            .collections
            .insert("grid".into(), config("grid", &["tiles"]));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let manifest = build_manifest(&state, 0, 100);
        let params = manifest["collections"][0]["parameters"].as_array().unwrap();
        assert!(params.iter().all(|p| p.get("default").is_none()));
    }

    /// QueryData lists a descriptor with a short name in parentheses by the
    /// short name, and names its default by it too (#1215): the committed
    /// Kenya run, drawing `2 Metre Temperature (2t)`, marks `2t`.
    #[test]
    fn manifest_marks_querydatas_short_named_default() {
        let mut tiles = empty_tiles();
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/ecmwf-kenya");
        tiles.map_engines.insert(
            "sqd".into(),
            Arc::new(
                engine_querydata::QueryDataEngine::new(
                    &dir,
                    "sqd",
                    Some("2 Metre Temperature (2t)"),
                    3600,
                    1,
                )
                .unwrap(),
            ),
        );
        tiles
            .collections
            .insert("sqd".into(), config("sqd", &["tiles"]));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let manifest = build_manifest(&state, 0, 100);
        let params = manifest["collections"][0]["parameters"].as_array().unwrap();
        let names: Vec<&str> = params.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["2t", "msl", "rr1h"]);
        assert_eq!(params[0]["title"], "2 Metre Temperature (2t)");
        let defaults: Vec<&str> = params
            .iter()
            .filter(|p| p["default"] == json!(true))
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(defaults, ["2t"]);
    }

    struct VolumeMock;

    impl ds_core::volume::VolumeEngine for VolumeMock {
        fn read_point_cloud(
            &self,
            _quantity: Option<&str>,
            _time: Option<DateTime<Utc>>,
            _min_value: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<ds_core::volume::VolumePointCloud, DataServerError> {
            unimplemented!()
        }
        fn volume_info(&self) -> Arc<ds_core::volume::VolumeInfo> {
            unimplemented!()
        }
    }

    /// The badges list the APIs whose registries hold the collection, not
    /// its configured `apis` (#1134). A radar network's base id lists every
    /// API but only its Features site inventory is registered; each site
    /// inherits `features` but serves everything else.
    #[test]
    fn manifest_apis_are_the_registries_that_serve_the_collection() {
        let every_api = ["edr", "wms", "maps", "tiles", "3dtiles", "features"];
        let mut edr = empty_edr();
        let mut features = empty_features();
        let mut maps = empty_maps();
        let mut tiles = empty_tiles();
        tiles.base_url = "https://api.example.com".into();
        let mut wms = empty_wms();
        let mut tiles_3d = empty_tiles_3d();

        // The network's site inventory: Features only.
        features.engines.insert(
            "net".into(),
            Arc::new(PointFeatureMock {
                extent: Some([20.0, 60.0, 30.0, 70.0]),
            }),
        );
        features
            .collections
            .insert("net".into(), config("net", &every_api));

        // One site: everything but Features.
        let site = config("net-fivih", &every_api);
        let raster: Arc<dyn MapEngine> = Arc::new(RasterMock::default());
        edr.engines.insert(
            "net-fivih".into(),
            Arc::new(EdrMock {
                extent: None,
                times: Vec::new(),
            }),
        );
        edr.collections.insert("net-fivih".into(), site.clone());
        maps.engines.insert("net-fivih".into(), raster.clone());
        maps.collections.insert("net-fivih".into(), site.clone());
        tiles.map_engines.insert("net-fivih".into(), raster.clone());
        tiles.collections.insert("net-fivih".into(), site.clone());
        wms.engines.insert("net-fivih".into(), raster);
        wms.collections.insert("net-fivih".into(), site.clone());
        tiles_3d
            .volume_engines
            .insert("net-fivih".into(), Arc::new(VolumeMock));
        tiles_3d.collections.insert("net-fivih".into(), site);

        // An EDR-only collection configured for more.
        edr.engines.insert(
            "lightning".into(),
            Arc::new(EdrMock {
                extent: None,
                times: Vec::new(),
            }),
        );
        edr.collections.insert(
            "lightning".into(),
            config("lightning", &["edr", "wms", "maps", "tiles"]),
        );

        let state = make_state_with_3d(edr, features, maps, tiles, wms, tiles_3d);
        let m = build_manifest(&state, 0, 100);
        let by_id: HashMap<&str, &Value> = m["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["id"].as_str().unwrap(), c))
            .collect();

        let net = by_id["net"];
        assert_eq!(net["apis"], json!(["features"]));
        assert!(net.get("tiles").is_none(), "no map layer to switch on");
        assert_eq!(
            net["page_url"],
            "https://api.example.com/collections/net?f=html"
        );

        let site = by_id["net-fivih"];
        assert_eq!(
            site["apis"],
            json!(["edr", "maps", "tiles", "wms", "3dtiles"])
        );
        assert!(site["tiles"]["raster"].is_object());
        assert_eq!(
            site["page_url"],
            "https://api.example.com/collections/net-fivih?f=html"
        );

        let lightning = by_id["lightning"];
        assert_eq!(lightning["apis"], json!(["edr"]));
        assert!(lightning.get("tiles").is_none());
        assert_eq!(
            lightning["page_url"],
            "https://api.example.com/edr/collections/lightning?f=html"
        );
    }

    /// A WMS-only collection has no collection page to link to.
    #[test]
    fn manifest_omits_the_page_of_a_wms_only_collection() {
        let mut wms = empty_wms();
        wms.engines
            .insert("wms-only".into(), Arc::new(RasterMock::default()));
        wms.collections
            .insert("wms-only".into(), config("wms-only", &["wms"]));
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            empty_tiles(),
            wms,
        );
        let m = build_manifest(&state, 0, 100);
        let c = &m["collections"][0];
        assert_eq!(c["apis"], json!(["wms"]));
        assert!(c.get("page_url").is_none());
    }

    /// An EDR engine with named `(name, label, unit)` parameters, the query
    /// types it answers and, optionally, one parameter's own timesteps.
    struct ParamEdr {
        parameters: Vec<(&'static str, &'static str, &'static str)>,
        queries: Vec<&'static str>,
        own_times: Option<(&'static str, Vec<DateTime<Utc>>)>,
    }

    impl EdrEngine for ParamEdr {
        fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
            Ok(LocationSnapshot::empty())
        }
        fn query_location(
            &self,
            _: &str,
            _: Option<(DateTime<Utc>, DateTime<Utc>)>,
            _: Option<&[String]>,
            _: Option<&[f64]>,
            _: Option<DateTime<Utc>>,
        ) -> Result<CoverageResponse, DataServerError> {
            unimplemented!()
        }
        fn get_parameters(&self) -> Vec<String> {
            self.parameters.iter().map(|p| p.0.to_string()).collect()
        }
        fn get_parameter_descriptions(&self) -> Arc<ds_core::model::ParameterDescriptions> {
            Arc::new(
                self.parameters
                    .iter()
                    .map(|&(name, label, unit)| {
                        let description = ds_core::model::ParameterDescription {
                            label: label.into(),
                            unit: unit.into(),
                            observed_property: name.into(),
                            standard_name: None,
                        };
                        (name.to_string(), description)
                    })
                    .collect(),
            )
        }
        fn get_parameter_available_times(&self, parameter: &str) -> Option<Vec<DateTime<Utc>>> {
            self.own_times
                .as_ref()
                .filter(|(name, _)| *name == parameter)
                .map(|(_, times)| times.clone())
        }
        fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
            None
        }
        fn get_spatial_extent(&self) -> Option<[f64; 4]> {
            Some([20.0, 60.0, 30.0, 70.0])
        }
        fn supported_query_types(&self) -> Vec<String> {
            self.queries.iter().map(|q| q.to_string()).collect()
        }
    }

    /// A collection without map tiles that EDR serves lists EDR's
    /// parameters, in the shape of a map collection's, and the URL of its
    /// position query when EDR answers one (#414): the SPA reads a value
    /// there on a map click. A collection with raster tiles keeps the
    /// parameters its map engine renders, and no `edr` block.
    #[test]
    fn manifest_lists_edr_parameters_of_a_collection_without_map_tiles() {
        let mut edr = empty_edr();
        let mut tiles = empty_tiles();
        tiles.base_url = "https://api.example.com".into();

        // EDR only, answering position queries; `msl` has its own steps.
        edr.engines.insert(
            "obs".into(),
            Arc::new(ParamEdr {
                parameters: vec![("t2m", "Air temperature", "°C"), ("msl", "Pressure", "hPa")],
                queries: vec!["position", "area"],
                own_times: Some(("msl", vec![t("2026-06-01T06:00:00Z")])),
            }),
        );
        edr.collections
            .insert("obs".into(), config("obs", &["edr"]));

        // EDR only, answering only `locations`.
        edr.engines.insert(
            "stations".into(),
            Arc::new(ParamEdr {
                parameters: vec![("rain", "Rain", "mm")],
                queries: vec!["locations"],
                own_times: None,
            }),
        );
        edr.collections
            .insert("stations".into(), config("stations", &["edr"]));

        // EDR and raster tiles: the map engine's parameters, unchanged.
        edr.engines.insert(
            "fc".into(),
            Arc::new(ParamEdr {
                parameters: vec![
                    ("2t", "2 metre temperature", "K"),
                    ("tp", "Precipitation", "m"),
                ],
                queries: vec!["position"],
                own_times: None,
            }),
        );
        edr.collections
            .insert("fc".into(), config("fc", &["edr", "tiles"]));
        tiles.map_engines.insert(
            "fc".into(),
            Arc::new(RasterMock {
                parameters: vec![ds_core::map_engine::ParameterInfo {
                    name: "2t".into(),
                    title: "Temperature".into(),
                    unit: "K".into(),
                }],
                ..RasterMock::default()
            }),
        );
        tiles
            .collections
            .insert("fc".into(), config("fc", &["edr", "tiles"]));

        let state = make_state(edr, empty_features(), empty_maps(), tiles, empty_wms());
        let m = build_manifest(&state, 0, 100);
        let by_id: HashMap<&str, &Value> = m["collections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["id"].as_str().unwrap(), c))
            .collect();

        let obs = by_id["obs"];
        assert_eq!(obs["apis"], json!(["edr"]));
        assert!(obs.get("tiles").is_none(), "no map layer");
        let params = obs["parameters"].as_array().expect("EDR parameters");
        assert_eq!(
            params
                .iter()
                .map(|p| (&p["name"], &p["title"], &p["unit"]))
                .collect::<Vec<_>>(),
            [
                (&json!("msl"), &json!("Pressure"), &json!("hPa")),
                (&json!("t2m"), &json!("Air temperature"), &json!("°C")),
            ]
        );
        assert_eq!(
            params[0]["temporal_extent"]["values"],
            json!([t("2026-06-01T06:00:00Z").to_rfc3339()])
        );
        assert!(params[1].get("temporal_extent").is_none());
        assert_eq!(
            obs["edr"]["position_url"],
            "https://api.example.com/edr/collections/obs/position"
        );

        let stations = by_id["stations"];
        assert_eq!(
            stations["parameters"],
            json!([{ "name": "rain", "title": "Rain", "unit": "mm" }])
        );
        assert!(
            stations.get("edr").is_none(),
            "no position query to run on a click"
        );

        let fc = by_id["fc"];
        assert!(fc["tiles"]["raster"].is_object());
        assert_eq!(
            fc["parameters"],
            json!([{ "name": "2t", "title": "2 metre temperature", "unit": "K" }])
        );
        assert!(fc.get("edr").is_none());
    }

    // -----------------------------------------------------------------------
    // Static-asset handler tests
    // -----------------------------------------------------------------------

    /// A server with nothing loaded, as the static-asset handlers need only
    /// its base URL.
    fn asset_state() -> AdminState {
        make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        )
    }

    async fn body_text(resp: Response) -> String {
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    /// The shell's asset URLs: every `href=` / `src=` value.
    fn shell_urls(html: &str) -> Vec<&str> {
        ["href=\"", "src=\""]
            .iter()
            .flat_map(|attr| html.split(attr).skip(1))
            .filter_map(|rest| rest.split('"').next())
            .collect()
    }

    #[tokio::test]
    async fn index_urls_are_root_relative_without_a_prefix() {
        let html = body_text(index_handler(State(asset_state()), HeaderMap::new()).await).await;
        let urls = shell_urls(&html);
        assert_eq!(urls.len(), 4, "{html}");
        assert!(urls.iter().all(|u| u.starts_with("/preview/")), "{urls:?}");
    }

    /// Behind a gateway that strips `/open` (#1403), the shell loads its
    /// assets below `/open`, root-relative so the CSP's `'self'` holds, and
    /// `/preview/index.html` is the same shell. A forged prefix is ignored,
    /// and each prefix's shell has its own ETag.
    #[tokio::test]
    async fn index_urls_follow_the_forwarded_prefix() {
        let mut tiles = empty_tiles();
        tiles.base_url = "http://127.0.0.1:8000".into();
        tiles.trust_proxy_headers = ds_core::proxy::TrustedProxyHeaders::Any;
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            tiles,
            empty_wms(),
        );
        let request = |prefix: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
            headers.insert(
                "x-forwarded-host",
                HeaderValue::from_static("gw.example.org"),
            );
            headers.insert("x-forwarded-prefix", HeaderValue::from_static(prefix));
            headers
        };
        let open = index_handler(State(state.clone()), request("/open")).await;
        let open_etag = open.headers()[header::ETAG].clone();
        let html = body_text(open).await;
        let urls = shell_urls(&html);
        assert_eq!(urls.len(), 4, "{html}");
        assert!(
            urls.iter().all(|u| u.starts_with("/open/preview/")),
            "{urls:?}"
        );
        let named = asset_handler(
            State(state.clone()),
            Path("index.html".into()),
            request("/open"),
        )
        .await;
        assert_eq!(body_text(named).await, html);

        let local = index_handler(State(state.clone()), request("/local")).await;
        assert_ne!(local.headers()[header::ETAG], open_etag);
        // The other door's ETag does not revalidate this door's shell.
        let mut stale = request("/local");
        stale.insert(header::IF_NONE_MATCH, open_etag);
        let local = index_handler(State(state.clone()), stale).await;
        assert_eq!(local.status(), StatusCode::OK);

        for forged in ["/../evil", "/a b", "//evil.example.com", "/local, /open"] {
            let mut headers = request("/open");
            headers.insert("x-forwarded-prefix", HeaderValue::from_str(forged).unwrap());
            let html = body_text(index_handler(State(state.clone()), headers).await).await;
            let urls = shell_urls(&html);
            assert!(
                urls.iter().all(|u| u.starts_with("/preview/")),
                "{forged}: {urls:?}"
            );
        }
        // A client's line before the proxy's: no prefix.
        let mut two_lines = request("/local");
        two_lines.append("x-forwarded-prefix", HeaderValue::from_static("/open"));
        let html = body_text(index_handler(State(state.clone()), two_lines).await).await;
        assert!(shell_urls(&html).iter().all(|u| u.starts_with("/preview/")));
    }

    /// #1534: the manifest's URLs name a collection by its id percent-encoded
    /// as one path segment, whose braces the viewer cannot take for a
    /// template variable.
    #[test]
    fn manifest_urls_percent_encode_the_collection_id() {
        let styles = ds_render::StyleContext::with_builtins()
            .collection_styles(
                &serde_json::from_value(json!({"id": "c", "title": "C", "description": ""}))
                    .unwrap(),
                None,
            )
            .unwrap();
        let (id, base) = ("50% {z}", "http://localhost:8000");
        let collection = "http://localhost:8000/collections/50%25%20%7Bz%7D";
        let variables = "{tileMatrixSetId}/{tileMatrix}/{tileRow}/{tileCol}";
        let styles = HashMap::from([(id.to_string(), styles)]);
        let offers = ds_render::collection_style_offers(&styles, id, None);
        let raster = raster_tile_descriptor(id, base, &offers);
        assert_eq!(
            raster["url_template"],
            format!("{collection}/map/tiles/{variables}")
        );
        assert_eq!(
            raster["styled_url_template"],
            format!("{collection}/styles/{{styleId}}/map/tiles/{variables}")
        );
        assert_eq!(
            vector_tile_descriptor(id, base)["url_template"],
            format!("{collection}/tiles/{variables}")
        );
        assert_eq!(
            collection_page_url(id, base, &["maps"]).unwrap(),
            format!("{collection}?f=html")
        );
        assert_eq!(
            collection_page_url(id, base, &["edr"]).unwrap(),
            "http://localhost:8000/edr/collections/50%25%20%7Bz%7D?f=html"
        );
    }

    /// `app.js` finds the manifest beside its own script URL, so behind a
    /// stripped prefix it fetches `/open/preview/manifest.json` (#1403); a
    /// root-relative `/preview/…` would reach another door of the gateway.
    #[test]
    fn app_js_fetches_no_root_relative_url() {
        let js = PreviewAssets::get("app.js").unwrap();
        let js = std::str::from_utf8(&js.data).unwrap();
        assert!(!js.contains("'/preview/manifest.json'"));
        assert!(!js.contains("fetch('/") && !js.contains("fetch(\"/"));
        assert!(js.contains("new URL('manifest.json', document.currentScript.src)"));
        assert!(js.contains("fetch(manifestUrl)"));
    }

    #[tokio::test]
    async fn index_handler_returns_html() {
        let resp = index_handler(
            axum::extract::State(asset_state()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        assert!(body_str.contains("MeteoCore"));
        assert!(body_str.contains("maplibre-gl.js"));
    }

    #[tokio::test]
    async fn index_html_uses_no_cache_and_carries_csp() {
        // Stable URL → must revalidate every load so a binary upgrade ships
        // the new shell immediately. CSP is the SPA's only browser-side
        // safety net (defence in depth even though `app.js` only writes via
        // `textContent`).
        let resp = index_handler(
            axum::extract::State(asset_state()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let csp = resp
            .headers()
            .get("content-security-policy")
            .expect("CSP must be set on index.html")
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'self'"));
        assert!(
            csp.contains("worker-src blob:"),
            "MapLibre needs worker-src blob:"
        );
        assert!(csp.contains("frame-ancestors 'none'"));
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn vendored_maplibre_js_is_cacheable_but_not_immutable() {
        let resp = asset_handler(
            axum::extract::State(asset_state()),
            axum::extract::Path("vendor/maplibre-gl.js".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let (parts, body) = resp.into_parts();
        assert_eq!(
            parts.headers.get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        // Long `max-age` for cheap reuse, but **not** `immutable` —
        // `/preview/vendor/maplibre-gl.js` is a stable URL (no version
        // segment), so `immutable` would pin clients to the old bundle
        // after a vendor bump.
        assert_eq!(
            parts.headers.get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=86400"
        );
        // CSP is NOT applied to non-HTML assets — that header only matters
        // when the browser parses the response as a document.
        assert!(parts.headers.get("content-security-policy").is_none());
        // Sanity: the MapLibre UMD bundle is hundreds of KB; serving an
        // empty stub would mean the vendor script didn't run.
        let bytes = axum::body::to_bytes(body, 16 * 1024 * 1024).await.unwrap();
        assert!(
            bytes.len() > 100_000,
            "maplibre-gl.js should be hundreds of KB; got {} bytes",
            bytes.len()
        );
    }

    #[tokio::test]
    async fn app_js_uses_short_must_revalidate_cache() {
        // Non-fingerprinted JS bundled with the binary: short cache, must
        // revalidate. `immutable` would pin clients across deploys.
        let resp = asset_handler(
            axum::extract::State(asset_state()),
            axum::extract::Path("app.js".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=300, must-revalidate"
        );
    }

    #[tokio::test]
    async fn raster_url_template_carries_all_four_ogc_placeholders() {
        // Contract test for the server side of the manifest↔JS handshake:
        // `tileUrlFor()` in `app.js` rewrites four OGC placeholder names
        // into MapLibre's `{z}/{x}/{y}` form. If the server ever stops
        // emitting any one of them, the consumer breaks silently with
        // every tile 404'ing on a literal `{tileMatrix}` segment.
        //
        // This locks the four placeholder names at the contract layer —
        // brittle JS-source assertions are no longer needed to catch the
        // same regression.
        let mut styles = HashMap::new();
        styles.insert(
            "rainbow".to_string(),
            ds_render::StyleInfo {
                name: "rainbow".to_string(),
                title: "Rainbow".to_string(),
                palette: ds_render::builtin_palette_arc("viridis").unwrap(),
                colormap: Arc::new(ds_render::LutColorMap::from_builtin(
                    ds_render::BuiltinColormap::Viridis,
                    0.0,
                    1.0,
                )),
                min: 0.0,
                max: 1.0,
                parameter: None,
                contour: None,
            },
        );
        let styles = HashMap::from([("radar".to_string(), styles)]);
        let offers = ds_render::collection_style_offers(&styles, "radar", None);
        let desc = raster_tile_descriptor("radar", "http://localhost:8000", &offers);

        let raster_url = desc["url_template"].as_str().expect("url_template");
        for needle in [
            "{tileMatrixSetId}",
            "{tileMatrix}",
            "{tileRow}",
            "{tileCol}",
        ] {
            assert!(
                raster_url.contains(needle),
                "manifest url_template missing OGC placeholder {needle}: {raster_url}"
            );
        }

        let styled_url = desc["styled_url_template"]
            .as_str()
            .expect("styled_url_template");
        for needle in [
            "{styleId}",
            "{tileMatrixSetId}",
            "{tileMatrix}",
            "{tileRow}",
            "{tileCol}",
        ] {
            assert!(
                styled_url.contains(needle),
                "manifest styled_url_template missing placeholder {needle}: {styled_url}"
            );
        }
    }

    #[tokio::test]
    async fn app_js_rewrites_ogc_tile_placeholders_for_maplibre() {
        // Companion to `raster_url_template_carries_all_four_ogc_placeholders`:
        // that test pins the contract on the *server* side; this one
        // verifies the *client* still rewrites the same four placeholder
        // names into MapLibre's `{z}/{x}/{y}` form. Missing any one of
        // the four turns every tile request into a 404 because the path
        // is left with literal `{tile…}` segments that no route matches.
        //
        // **The assertions below match literal app.js source text.** This
        // is intentional and the tradeoff is known: a whitespace change,
        // quote-style flip, or refactor that hoists the substitutions
        // into a table/helper will break this test without indicating a
        // real regression. If you hit that, fix the test rather than the
        // strings — the contract being verified is "all four placeholder
        // names are mapped to their MapLibre equivalents," and the
        // server-side contract test already guards the placeholder
        // *names*. Do NOT "fix" a failure by deleting an expected
        // substitution unless the manifest stopped emitting it.
        let resp = asset_handler(
            axum::extract::State(asset_state()),
            axum::extract::Path("app.js".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        for needle in [
            "'{tileMatrixSetId}', 'WebMercatorQuad'",
            "'{tileMatrix}', '{z}'",
            "'{tileRow}', '{y}'",
            "'{tileCol}', '{x}'",
        ] {
            assert!(
                body_str.contains(needle),
                "app.js missing tile placeholder substitution: {needle}"
            );
        }
        // Negative guard: the legacy `{tms}` shortcut must NOT reappear
        // in the substitution targets — the manifest no longer uses it,
        // so any code referencing it is a stale-doc bug.
        assert!(
            !body_str.contains("'{tms}'"),
            "app.js still references legacy `{{tms}}` placeholder (manifest emits `{{tileMatrixSetId}}`)"
        );
    }

    #[tokio::test]
    async fn app_js_does_not_pass_collection_title_as_maplibre_attribution() {
        // Regression guard for #134 review: MapLibre's AttributionControl
        // injects the `attribution` field of raster sources via `innerHTML`.
        // Passing a server-controlled title — e.g.
        // `title = "<img src=x onerror=alert(1)>"` from a malicious
        // collection config — would execute script in the preview page.
        // The title already appears in the sidebar (escaped via
        // `textContent`), so the source attribution is redundant.
        let resp = asset_handler(
            axum::extract::State(asset_state()),
            axum::extract::Path("app.js".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        assert!(
            !body_str.contains("attribution:"),
            "app.js sets a raster-source `attribution:` — MapLibre renders \
             that via innerHTML and would execute script from a malicious \
             collection title. Drop the field or HTML-escape the value."
        );
    }

    /// Companion to the manifest tests of #1134: the SPA reads the fields
    /// they pin. Literal source text, with the tradeoff described in
    /// `app_js_rewrites_ogc_tile_placeholders_for_maplibre`.
    #[tokio::test]
    async fn app_js_reads_the_default_parameter_and_page_url() {
        let resp = asset_handler(
            axum::extract::State(asset_state()),
            axum::extract::Path("app.js".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        for needle in ["p.default === true", "collection.page_url"] {
            assert!(
                body_str.contains(needle),
                "app.js no longer reads the manifest field behind `{needle}`"
            );
        }
    }

    /// Companion to `manifest_lists_edr_parameters_of_a_collection_without_map_tiles`
    /// (#414): the SPA runs the manifest's position query, on this page's
    /// origin, at the clicked longitude wrapped into [-180, 180]. Literal
    /// source text, with the tradeoff described in
    /// `app_js_rewrites_ogc_tile_placeholders_for_maplibre`.
    #[test]
    fn app_js_runs_the_edr_position_query_on_a_map_click() {
        let js = PreviewAssets::get("app.js").unwrap();
        let js = std::str::from_utf8(&js.data).unwrap();
        for needle in [
            "samePageOriginPath(collection.edr.position_url)",
            "lngLat.wrap()",
            "'POINT('",
        ] {
            assert!(js.contains(needle), "app.js lost `{needle}`");
        }
    }

    #[tokio::test]
    async fn unknown_asset_returns_generic_404_body() {
        // User-supplied path must NOT be reflected (review feedback Phase 2).
        let resp = asset_handler(
            axum::extract::State(asset_state()),
            axum::extract::Path("does-not-exist.txt".into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        let body_str = std::str::from_utf8(&body).unwrap();
        assert_eq!(body_str, "Not Found");
        assert!(
            !body_str.contains("does-not-exist"),
            "404 body must not echo the requested path"
        );
    }

    #[tokio::test]
    async fn matching_if_none_match_yields_304_with_empty_body() {
        // First request — learn the ETag.
        let first = index_handler(
            axum::extract::State(asset_state()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let etag = first
            .headers()
            .get(header::ETAG)
            .expect("ETag must be set on 200 responses")
            .clone();
        // Replay with `If-None-Match`. The handler must short-circuit to
        // 304 and return no body — saves the full HTML payload on every
        // reload of the `no-cache` shell.
        let mut req_headers = axum::http::HeaderMap::new();
        req_headers.insert(header::IF_NONE_MATCH, etag.clone());
        let second = index_handler(axum::extract::State(asset_state()), req_headers).await;
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(second.headers().get(header::ETAG).unwrap(), &etag);
        // 304 must still carry Cache-Control so the browser refreshes its
        // freshness clock, and nosniff for parity with the 200 path so a
        // future refactor can't accidentally drop the header from one
        // branch only.
        assert_eq!(
            second.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(
            second.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        // The compression layer's `Vary`, which it gives the 200 only.
        assert_eq!(
            second.headers().get(header::VARY).unwrap(),
            "accept-encoding"
        );
        let body = axum::body::to_bytes(second.into_body(), 1024)
            .await
            .unwrap();
        assert!(
            body.is_empty(),
            "304 must have an empty body, got {} bytes",
            body.len()
        );
        // Weak, as the compression layer gzips the page after it was
        // tagged; the strong form of the tag revalidates too (#1500).
        let etag = etag.to_str().unwrap();
        assert!(etag.starts_with("W/\""), "{etag}");
        let mut req_headers = axum::http::HeaderMap::new();
        req_headers.insert(
            header::IF_NONE_MATCH,
            etag.trim_start_matches("W/").parse().unwrap(),
        );
        let third = index_handler(axum::extract::State(asset_state()), req_headers).await;
        assert_eq!(third.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn manifest_handler_emits_no_store_cache_control() {
        use api_common::JsonQuery;
        use axum::extract::State;
        // `manifest_handler` returns live `ArcSwap` state; caches must not
        // hold it across an `/admin/collections/reload`.
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let resp = manifest_handler(
            State(state),
            JsonQuery(ManifestParams::default()),
            axum::http::HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff",
            "manifest_handler must mirror nosniff applied by serve_asset"
        );
    }

    /// A paging parameter that does not parse, or one given twice, is the
    /// JSON 400 every API answers, not axum's plain-text one (#1123).
    #[tokio::test]
    async fn manifest_rejects_a_bad_query_with_the_json_400() {
        use tower::ServiceExt;
        let state = make_state(
            empty_edr(),
            empty_features(),
            empty_maps(),
            empty_tiles(),
            empty_wms(),
        );
        let app = axum::Router::new().route(
            "/preview/manifest.json",
            axum::routing::get(manifest_handler).with_state(state),
        );
        for (query, field) in [("limit=abc", "limit"), ("offset=1&offset=2", "offset")] {
            let request = axum::http::Request::builder()
                .uri(format!("/preview/manifest.json?{query}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/json",
                "{query}"
            );
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["code"], "BadRequest", "{query}");
            let description = body["description"].as_str().unwrap();
            assert!(description.contains(field), "{query}: {description}");
        }
    }

    #[tokio::test]
    async fn mismatched_if_none_match_returns_full_body() {
        // If the client's cached ETag doesn't match, the server must serve
        // the full body — otherwise a client with a stale ETag would be
        // stuck with stale content.
        let mut req_headers = axum::http::HeaderMap::new();
        req_headers.insert(
            header::IF_NONE_MATCH,
            axum::http::HeaderValue::from_static("\"deadbeef\""),
        );
        let resp = index_handler(axum::extract::State(asset_state()), req_headers).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        assert!(
            !body.is_empty(),
            "stale-ETag client must get full body back"
        );
    }

    #[test]
    fn mime_inference_covers_common_extensions() {
        assert_eq!(mime_for("a/b/index.html"), "text/html; charset=utf-8");
        assert_eq!(mime_for("app.js"), "application/javascript; charset=utf-8");
        assert_eq!(mime_for("app.css"), "text/css; charset=utf-8");
        assert_eq!(mime_for("data.json"), "application/json");
        assert_eq!(mime_for("icon.svg"), "image/svg+xml");
        assert_eq!(mime_for("README"), "application/octet-stream");
    }
}
