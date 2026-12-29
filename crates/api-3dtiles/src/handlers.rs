//! HTTP handlers for the 3D Tiles API.
//!
//! Serves OGC 3D Tiles from any collection implementing `VolumeEngine`, in three
//! representations (selected by `?representation=`):
//! - `GET /collections/{id}/tileset.json` — the tileset (bounding region from
//!   `VolumeInfo`; content points at `.pnts` for `points`, or `.glb` plus an
//!   antenna-ECEF `transform` for the `isosurface`/`echotop` mesh products).
//! - `GET /collections/{id}/content.pnts` — the point-cloud tile.
//! - `GET /collections/{id}/content.glb` — a mesh tile (`isosurface` shell, the
//!   default, or `echotop` columns). The mesh products take a `resolution`
//!   (`low`/`med`/`high`) detail tier; the point cloud is native-resolution.
//!
//! All content types are sampled on a blocking thread (bounded by the 3D Tiles
//! content pool, not the raster render slots) and encoded by `ds-3dtiles`.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use api_common::csp::Policy;
use arc_swap::ArcSwap;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use ds_core::config::CollectionConfig;
use ds_core::geo::geodetic_to_ecef;
// Weak content-derived ETag, as every gzipped response's (#1500); shared
// with api-edr/api-features so the implementations cannot drift (#499).
use ds_core::http_cache::weak_etag_of;
use ds_core::volume::VolumeEngine;
use ds_render::{ColorMap, ColorStop, LutColorMap};
use serde::Deserialize;
use serde_json::json;

use crate::cache::{ContentKey, ContentKind, CONTENT_CACHE};
use crate::error::{JsonQuery, Tiles3dError};
use crate::quantity::{self, QuantityStyles};

/// Default isosurface threshold (dBZ) when a request names none — a light-rain
/// reflectivity shell.
const ISOSURFACE_DEFAULT_THRESHOLD: f64 = 20.0;
/// Default echo-top reflectivity (dBZ) — the standard echo-top value. Like the
/// isosurface threshold and the no-echo-floor guard below, this is
/// reflectivity-specific: an echo-top request for a non-reflectivity quantity
/// (e.g. `VRADH`) still validates against the −32 dBZ floor, which is meaningless
/// for velocity. Per-quantity floors are a follow-up (#350); until then the
/// bundled viewer offers the grid products for reflectivity only (#1137).
const ECHO_TOP_DEFAULT_THRESHOLD: f64 = 18.0;
/// Cap on nested isosurface shells per request (#363). Each extra shell is
/// another full marching pass over the voxel grid (the blur + resample are
/// shared), so an unbounded list would let one request buy unbounded CPU.
const MAX_ISOSURFACE_SHELLS: usize = 5;

/// Parse a `threshold` query value: a single number, or a comma-separated list
/// for nested translucent isosurface shells (#363), e.g. `20,35,50`. Returns
/// the values sorted ascending and de-duplicated (a duplicate would just mesh
/// the same shell twice). Non-numeric, non-finite, empty, and over-long lists
/// are a 400 — the shell cap applies to the **deduped** count (what's actually
/// meshed), so a list of repeats that collapses under the cap is fine. Parse
/// work on the raw list is bounded by the HTTP stack's URL-length limit.
fn parse_thresholds(s: &str) -> Result<Vec<f64>, Tiles3dError> {
    let mut vals = Vec::new();
    for part in s.split(',') {
        let t: f64 = part.trim().parse().map_err(|_| {
            Tiles3dError::BadRequest(format!("invalid threshold {part:?} (expected a number)"))
        })?;
        // `str::parse` accepts "NaN"/"inf"; a non-finite iso-value is meaningless.
        if !t.is_finite() {
            return Err(Tiles3dError::BadRequest("threshold must be finite".into()));
        }
        vals.push(t);
    }
    vals.sort_by(f64::total_cmp);
    vals.dedup();
    if vals.len() > MAX_ISOSURFACE_SHELLS {
        return Err(Tiles3dError::BadRequest(format!(
            "too many thresholds ({}; at most {MAX_ISOSURFACE_SHELLS})",
            vals.len()
        )));
    }
    Ok(vals)
}

/// The canonical query-string form of an applied threshold list (ascending,
/// comma-joined — `,` is a legal query sub-delim, and finite f64 `Display` is
/// URL-safe), used in `content.uri` so the content fetch is deterministic.
fn thresholds_token(thresholds: &[f64]) -> String {
    thresholds
        .iter()
        .map(f64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Fold the applied thresholds into [`ContentKey::param_bits`]: FNV-1a over the
/// sorted bit patterns. A defaulted and an explicit-default request share one
/// entry; every distinct shell list keys distinctly.
fn thresholds_bits(thresholds: &[f64]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for t in thresholds {
        for b in t.to_bits().to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Voxel-grid resolution tier for the glTF mesh products (isosurface, echo-top):
/// `[radius, azimuth, height]`. Azimuth stays 360 (the native 1° ray spacing) at
/// every tier; radius/height trade detail for compute. The cell count drives both
/// the resample and the mesher, so the first-request cost scales with it (repeats
/// are ETag-cached). `High` ≈ the native 500 m range bins; `Low` is the engine's
/// historical default. All tiers stay under the engine's `MAX_VOXELS` cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    /// `[128, 360, 48]` ≈ 2.2 M cells — fast, coarse radial (~2 km bins). Equals
    /// the engine's historical `read_voxel_grid(None)` default.
    Low,
    /// `[256, 360, 56]` ≈ 5.2 M cells — the balanced default for an *absent*
    /// `?resolution=`. NOTE: this is intentionally higher than the engine's old
    /// `None` default (`Low` above) — adding the tiers deliberately bumped the
    /// no-tier-specified isosurface/echo-top quality from coarse to balanced, so
    /// a pre-tier bookmarked content URI without `?resolution=` now renders one
    /// step sharper (and a touch slower), not differently-wrong.
    Med,
    /// `[512, 360, 64]` ≈ 11.8 M cells — full radial detail; ~12 s first compute.
    High,
}

impl Resolution {
    /// Parse the `resolution` query value (`None`/empty → `Med`).
    fn parse(s: Option<&str>) -> Result<Self, Tiles3dError> {
        match s.map(str::trim) {
            None | Some("") | Some("med") => Ok(Self::Med),
            Some("low") => Ok(Self::Low),
            Some("high") => Ok(Self::High),
            Some(other) => Err(Tiles3dError::BadRequest(format!(
                "unknown resolution '{other}' (expected 'low', 'med', or 'high')"
            ))),
        }
    }

    /// The voxel-grid dimensions `[radius, azimuth, height]` for this tier.
    fn dims(self) -> [usize; 3] {
        match self {
            Self::Low => [128, 360, 48],
            Self::Med => [256, 360, 56],
            Self::High => [512, 360, 64],
        }
    }

    /// The canonical query-string token (round-trips through `parse`).
    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Med => "med",
            Self::High => "high",
        }
    }
}

/// The 3D Tiles **content pool**: bounds every cold content compute (`.pnts`,
/// the `.glb` meshes and voxels) — separate from the raster render slots
/// (`ds_executor::RENDER_SLOTS`) that WMS/Maps/Tiles share (#380). A mesh or
/// voxel is seconds of single-threaded CPU (`high` ≈ 12 s), and a viewer
/// preload asks for many frames; on the raster pool each would hold a
/// WMS/Maps/Tiles render slot for that whole window. On this small pool, 3D
/// loads serialise among themselves and never touch raster capacity. One pool
/// for all three products bounds total 3D CPU whatever the product mix. Sized
/// to ¼ of the cores, min 2 so one slow encode can't stall every other 3D
/// load. Process lifetime (like `RENDER_SLOTS`) so a reload can't double it;
/// the server passes it in as [`TilesState3d::content_semaphore`].
pub static CONTENT_SLOTS: LazyLock<Arc<tokio::sync::Semaphore>> = LazyLock::new(|| {
    Arc::new(tokio::sync::Semaphore::new(
        ds_executor::content_concurrency(),
    ))
});

/// The blue→red **height** colour ramp for the echo-top product (stops at height
/// values, 0–15 km) — a builtin colormap's stops are in its own units, so they
/// collapse over a height range; build it explicitly. Fixed ramp, so build it
/// once rather than per echo-top GLB request (mirrors the `colormap` pattern).
static ECHO_TOP_COLORMAP: LazyLock<LutColorMap> = LazyLock::new(|| {
    let stops = ECHO_TOP_STOPS.map(|(value, color)| ColorStop { value, color });
    LutColorMap::from_stops(&stops, 0.0, ECHO_TOP_MAX_M)
});
/// Top of the echo-top ramp, metres above the antenna.
const ECHO_TOP_MAX_M: f64 = 15_000.0;
/// `(metres above the antenna, colour)`.
const ECHO_TOP_STOPS: [(f64, [u8; 4]); 6] = [
    (0.0, [40, 70, 200, 255]),
    (3_000.0, [0, 200, 220, 255]),
    (6_000.0, [40, 200, 80, 255]),
    (9_000.0, [240, 230, 60, 255]),
    (12_000.0, [240, 140, 40, 255]),
    (ECHO_TOP_MAX_M, [220, 40, 40, 255]),
];

/// What the colours of each representation encode (#385), for the collection
/// document's `color_axes`: the quantity (its own `legend` explains them), or
/// for echo tops the height, with the legend of [`ECHO_TOP_COLORMAP`] in the
/// shape of the quantities' ones. Its stops are the ramp's own, in km.
static COLOR_AXES: LazyLock<serde_json::Map<String, serde_json::Value>> = LazyLock::new(|| {
    let stops: Vec<_> = ECHO_TOP_STOPS
        .iter()
        .map(|(m, c)| json!({ "value": m / 1000.0, "color": quantity::hex_rgb(*c) }))
        .collect();
    let axes = json!({
        "points": {
            "axis": "quantity",
            "description": "Each point has the colour of its value on the quantity's legend.",
        },
        "isosurface": {
            "axis": "quantity",
            "description": "Each shell has the colour of its threshold on the quantity's legend.",
        },
        "echotop": {
            "axis": "height",
            "description": "Columns are coloured by height above the antenna, not by the quantity.",
            "legend": {
                "title": "Echo-top height",
                "unit": "km",
                "min": 0.0,
                "max": ECHO_TOP_MAX_M / 1000.0,
                "stops": stops,
            },
        },
        "voxels": {
            "axis": "quantity",
            "description": "Voxels carry values without colours; the client colours them on the quantity's legend.",
        },
    });
    match axes {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    }
});

/// Shared state for the 3D Tiles API. Wrapped in `ArcSwap` for lock-free reads
/// and atomic swap on config reload.
#[derive(Clone)]
pub struct TilesState3d {
    /// Collections that can produce volumetric point clouds, keyed by id.
    pub volume_engines: HashMap<String, Arc<dyn VolumeEngine>>,
    /// Per-collection config (title/description/etc.), keyed by id.
    pub collections: HashMap<String, CollectionConfig>,
    /// Fallback colour ramp for a quantity with no entry in
    /// [`Self::quantity_styles`] (one a poll brought in after load). The
    /// server passes [`crate::default_point_colormap`].
    pub colormap: Arc<dyn ColorMap>,
    /// How each quantity is drawn, by collection id then quantity id: the
    /// default style of its WMS/Maps/Tiles parameter layer, resolved by the
    /// server at load (#1137). Built with [`crate::quantity_styles`].
    pub quantity_styles: HashMap<String, QuantityStyles>,
    /// The HTML page of each collection another API serves, keyed by
    /// collection id, as a path below the base URL: `/collections/{id}` on
    /// the shared OGC API root, `/edr/collections/{id}`. The server resolves
    /// it from the registries the collection entered (#1137); the collection
    /// document links it (`rel=related`, `text/html`) as the way to the data
    /// when the 3D view cannot start. No entry, no link.
    pub collection_pages: HashMap<String, String>,
    /// Bounds concurrent content sampling/encoding. The server passes
    /// [`CONTENT_SLOTS`] — never the raster render slots (#380).
    pub content_semaphore: Arc<tokio::sync::Semaphore>,
    /// Static fallback base URL for absolute links. Used as-is unless
    /// `trust_proxy_headers` resolves a per-request value.
    pub base_url: String,
    /// Honour reverse-proxy forwarding headers when generating self-links (#12).
    pub trust_proxy_headers: ds_core::proxy::TrustedProxyHeaders,
}

pub type AppState = Arc<ArcSwap<TilesState3d>>;

/// Resolve the absolute base URL for the current request, honouring reverse-proxy
/// forwarding headers when `trust_proxy_headers` is enabled (#12).
fn request_base_url(state: &TilesState3d, headers: &HeaderMap) -> String {
    api_common::request_base_url(&state.base_url, state.trust_proxy_headers, headers)
}

/// Look up a collection's volume engine + config, 404 if absent.
fn lookup<'a>(
    state: &'a TilesState3d,
    id: &str,
) -> Result<(&'a Arc<dyn VolumeEngine>, &'a CollectionConfig), Tiles3dError> {
    let engine = state
        .volume_engines
        .get(id)
        .ok_or_else(|| Tiles3dError::NotFound(format!("Collection '{id}' not found")))?;
    let config = state
        .collections
        .get(id)
        .ok_or_else(|| Tiles3dError::Internal(format!("config missing for '{id}'")))?;
    Ok((engine, config))
}

/// The query parameters of the landing document, the collection list and a
/// collection document.
pub const FORMAT_PARAMETERS: &[&str] = &["f"];

/// The query parameters of `tileset.json`, and of the `content.pnts` and
/// `content.glb` it names. The content routes read only those their product
/// uses, but accept them all: CesiumJS adds the tileset URL's own query to
/// every content request (`Resource.getDerivedResource`; the content URI's
/// value wins), so a point cloud's content arrives with the
/// `representation` or `resolution` its tileset was asked with.
pub const TILESET_PARAMETERS: &[&str] = &[
    "representation",
    "quantity",
    "datetime",
    "min_value",
    "threshold",
    "resolution",
];

/// The query parameters of the voxel tileset, its content and its subtree.
/// The subtree is constant and reads none, but CesiumJS sends it the
/// tileset's, as it does with [`TILESET_PARAMETERS`].
pub const VOXEL_PARAMETERS: &[&str] = &["quantity", "datetime", "resolution"];

#[derive(Debug, Deserialize)]
pub struct TilesetParams {
    /// Quantity to render (`None` → the collection default).
    pub quantity: Option<String>,
    /// Valid time (RFC 3339). `None` → latest.
    pub datetime: Option<String>,
    /// Which 3D Tiles representation: `points` (the `.pnts` point cloud,
    /// default) or `isosurface` (a glTF `.glb` reflectivity-shell mesh).
    pub representation: Option<String>,
    /// `points` only: drop points below this physical value (e.g. a dBZ floor);
    /// carried into the tileset's `content.uri` so the `.pnts` fetch applies it.
    pub min_value: Option<f64>,
    /// Mesh products only: the iso-value(s) (e.g. dBZ). For `isosurface`, a
    /// comma-separated list (e.g. `20,35,50`) yields nested translucent shells
    /// (#363); `echotop` takes exactly one. Carried into the `.glb`
    /// `content.uri`. `None` → the product default.
    pub threshold: Option<String>,
    /// Mesh products only (`isosurface`/`echotop`): voxel-grid detail tier
    /// (`low`/`med`/`high`); carried into the `.glb` `content.uri`. `None` →
    /// `med`. Ignored for `points` (the cloud is native-resolution).
    pub resolution: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ContentParams {
    pub quantity: Option<String>,
    pub datetime: Option<String>,
    /// Drop points below this physical value (e.g. a dBZ floor).
    pub min_value: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct GlbContentParams {
    pub quantity: Option<String>,
    pub datetime: Option<String>,
    /// `isosurface`: iso-value(s) of the shell(s) — a comma-separated list
    /// yields nested translucent shells (#363); `echotop`: the (single)
    /// reflectivity floor for the echo top. `None` →
    /// [`ISOSURFACE_DEFAULT_THRESHOLD`] / [`ECHO_TOP_DEFAULT_THRESHOLD`].
    pub threshold: Option<String>,
    /// Which glTF product: `isosurface` (default) or `echotop`.
    pub representation: Option<String>,
    /// Voxel-grid detail tier (`low`/`med`/`high`). `None` → `med`.
    pub resolution: Option<String>,
}

/// The 3D Tiles representations of a volume — all valid OGC 3D Tiles tilesets,
/// differing in content (`.pnts` point cloud vs glTF `.glb` mesh) and, for the
/// two mesh products, in what the mesh *is*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Representation {
    /// `.pnts` point cloud — one point per echo cell.
    Points,
    /// `.glb` closed reflectivity shell at a threshold.
    Isosurface,
    /// `.glb` extruded echo-top columns (ground → echo-top height, by column).
    EchoTop,
}

impl Representation {
    /// Parse the `representation` query value (`None`/empty → `Points`).
    fn parse(s: Option<&str>) -> Result<Self, Tiles3dError> {
        match s.map(str::trim) {
            None | Some("") | Some("points") => Ok(Self::Points),
            Some("isosurface") => Ok(Self::Isosurface),
            Some("echotop") => Ok(Self::EchoTop),
            Some(other) => Err(Tiles3dError::BadRequest(format!(
                "unknown representation '{other}' (expected 'points', 'isosurface', or 'echotop')"
            ))),
        }
    }
}

/// Percent-encode a query-string value (RFC 3986 unreserved set passes
/// through). The `VolumeEngine` trait places no charset constraint on quantity
/// names, so a name containing `&`/`+`/`#`/`%`/… must not break the tileset's
/// `content.uri` — the same class of bug as the `+hh:mm` datetime offset.
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn parse_datetime(s: &str) -> Result<DateTime<Utc>, Tiles3dError> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| Tiles3dError::BadRequest(format!("invalid datetime: {s:?}")))
}

/// The `Cache-Control` for a response: content pinned to an **exactly
/// advertised** volume time is an archived volume that never changes, so let
/// browsers hold it for a day without revalidating (`immutable`) — exactly the
/// WMS explicit-`TIME` policy. The bundled viewer pins every animation frame
/// from the `times` manifest, so a reload re-uses all of them from the browser
/// cache instead of issuing one revalidation per frame.
///
/// `pinned` must be computed via [`exact_volume_time`], NOT from the mere
/// presence of `?datetime=`: the engine selects the *nearest* retained volume,
/// so a datetime **between** volumes can start resolving to different bytes
/// when a closer volume arrives — `immutable` would let browsers and shared
/// caches (CDN/reverse proxy) serve that stale for a day (PR #378 review).
/// Non-exact pinned times and "latest" both keep the short window.
fn cache_control(pinned: bool) -> &'static str {
    if pinned {
        "public, max-age=86400, immutable"
    } else {
        "public, max-age=60"
    }
}

/// Whether `time` names an **exactly advertised** volume time — the only case
/// where a response is truly immutable (see [`cache_control`]). `VolumeInfo.
/// times` is sorted ascending per the engine contract, so binary search.
/// `false` for a volume replaced in place (`VolumeInfo::revisions`, #294): it
/// may be replaced again, and its [`ContentKey`] needs its [`data_version`].
fn exact_volume_time(info: &ds_core::volume::VolumeInfo, time: Option<DateTime<Utc>>) -> bool {
    time.is_some_and(|t| {
        info.times.binary_search(&t).is_ok() && !info.revisions.iter().any(|(at, _)| *at == t)
    })
}

/// Build a content response with conditional handling: a matching
/// `If-None-Match` (or `*`) yields 304, otherwise 200 with the bytes.
///
/// The ETag is weak (`ds_core::http_cache::weak_etag_of`): the server's
/// `CompressionLayer` gzips JSON and binary content after it was tagged, so
/// one tag names both forms (#1500), and `If-None-Match` compares weakly
/// (RFC 9110 §13.1.2). The bytes/ETag normally come from
/// [`crate::cache::CONTENT_CACHE`], so a revalidation that hits the cache is
/// two lookups — not a recompute. `pinned` selects the [`cache_control`]
/// policy. `If-None-Match` may be `*` or a comma-separated list.
fn binary_response(
    headers: &HeaderMap,
    content_type: &'static str,
    etag: &str,
    bytes: Bytes,
    pinned: bool,
) -> Response {
    if api_common::caching::if_none_match(headers, etag) {
        let mut response = (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache_control(pinned)),
            ],
        )
            .into_response();
        // The `Vary` the compression layer gives the 200 (RFC 9110 §15.4.5).
        if api_common::caching::compressed_by_server(Some(content_type), Some(bytes.len() as u64)) {
            api_common::caching::vary_as_compressed(response.headers_mut());
        }
        return response;
    }
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache_control(pinned)),
        ],
        bytes,
    )
        .into_response()
}

/// Data version of a collection for [`ContentKey`]: an FNV-1a hash of the
/// volume time axis. Ingesting or dropping a volume changes it, which
/// invalidates every cached "latest" entry *and* any pinned-time entry whose
/// nearest-volume selection could have changed — without re-implementing the
/// engine's selection rule at the API layer. `VolumeInfo::revisions` counts
/// too: a volume replaced in place (#294) keeps its time.
fn data_version(info: &ds_core::volume::VolumeInfo) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut fold = |value: u64| {
        for b in value.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for t in &info.times {
        fold(t.timestamp_millis() as u64);
    }
    for (t, revision) in &info.revisions {
        fold(t.timestamp_millis() as u64);
        fold(*revision);
    }
    h
}

/// [`ContentKey::version`] for a request: an **exact advertised volume time**
/// pins an immutable volume (nearest-selection of a zero-distance match is
/// that volume, and one replaced in place is not exact), so its key gets a
/// constant version — new volume arrivals must NOT evict the whole preloaded
/// animation window every poll cycle (PR #378 review r2). Everything else
/// ("latest", between-volume datetimes) takes the full [`data_version`].
/// Retirement is covered: once the volume drops from `VolumeInfo.times` the
/// exactness check flips false and the same request maps to a fresh
/// `data_version`-keyed entry, so a retired time can't serve stale bytes.
fn content_version(info: &ds_core::volume::VolumeInfo, exact: bool) -> u64 {
    if exact {
        0
    } else {
        data_version(info)
    }
}

/// The bundled CesiumJS viewer page (collection + quantity + representation
/// picker), baked into the binary and served at `GET /3dtiles/viewer`.
const VIEWER_HTML: &str = include_str!("../viewer/index.html");
/// The viewer's script, served beside the page so the CSP needs no inline
/// script.
const VIEWER_JS: &str = include_str!("../viewer/viewer.js");

/// The viewer page's Content-Security-Policy (#1137). Scripts run only from
/// this origin and the pinned CesiumJS release, whose script, stylesheet,
/// workers and assets all sit under one CDN prefix: a version bump in
/// `viewer.js`, which inserts CesiumJS, MUST change it here too (a test pins
/// the two together). No inline script. `'unsafe-eval'` is CesiumJS's requirement, not the page's:
/// its bundle evaluates a string while loading (without it `Cesium` is never
/// defined) and its decoders compile WebAssembly. CesiumJS starts its workers
/// from `blob:` URLs that import the CDN scripts; a module worker's imports
/// are checked against `worker-src`, so the prefix is listed there too
/// (without it no globe tile is meshed). The basemap tiles come from Esri's
/// ArcGIS Online.
/// Styles allow `'unsafe-inline'` for the page's own `<style>` block. API
/// requests stay on this origin (`?base=` is same-origin only).
static VIEWER_CSP: LazyLock<HeaderValue> = LazyLock::new(|| {
    Policy::new()
        .allow("script-src", &["'self'", "'unsafe-eval'", CESIUM_RELEASE])
        .allow("style-src", &["'self'", "'unsafe-inline'", CESIUM_RELEASE])
        .allow(
            "img-src",
            &["'self'", "data:", "blob:", CESIUM_RELEASE, BASEMAP_TILES],
        )
        .allow("connect-src", &["'self'", CESIUM_RELEASE, BASEMAP_TILES])
        .allow("worker-src", &["blob:", CESIUM_RELEASE])
        .header_value()
});

/// The pinned CesiumJS release's CDN prefix, as `viewer.js` names it.
const CESIUM_RELEASE: &str = "https://cesium.com/downloads/cesiumjs/releases/1.142/Build/Cesium/";
/// The viewer's basemap tiles.
const BASEMAP_TILES: &str = "https://services.arcgisonline.com";

/// The media type of [`VIEWER_JS`].
const VIEWER_JS_CONTENT_TYPE: &str = "text/javascript; charset=utf-8";

/// Weak ETag of [`VIEWER_JS`] (compressed like any script), computed once.
static VIEWER_JS_ETAG: LazyLock<String> = LazyLock::new(|| weak_etag_of(VIEWER_JS.as_bytes()));

/// `GET /viewer` — interactive CesiumJS viewer. It calls this same API
/// (same-origin by default), so it works on any deployment. `no-cache`: the
/// page and its script change together with the binary.
pub async fn get_viewer() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            (header::CONTENT_SECURITY_POLICY, VIEWER_CSP.clone()),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        VIEWER_HTML,
    )
        .into_response()
}

/// `GET /viewer.js` (and `/viewer/viewer.js`, where a trailing-slash page URL
/// resolves the page's relative `viewer.js`) — the viewer's script.
pub async fn get_viewer_js(headers: HeaderMap) -> Response {
    let etag = VIEWER_JS_ETAG.as_str();
    if api_common::caching::if_none_match(&headers, etag) {
        let mut response = (
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, etag), (header::CACHE_CONTROL, "no-cache")],
        )
            .into_response();
        // The `Vary` the compression layer gives the 200 (RFC 9110 §15.4.5).
        if api_common::caching::compressed_by_server(
            Some(VIEWER_JS_CONTENT_TYPE),
            Some(VIEWER_JS.len() as u64),
        ) {
            api_common::caching::vary_as_compressed(response.headers_mut());
        }
        return response;
    }
    (
        [
            (header::CONTENT_TYPE, VIEWER_JS_CONTENT_TYPE),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        VIEWER_JS,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Tileset
// ---------------------------------------------------------------------------

/// `GET /collections/{id}/tileset.json`
pub async fn get_tileset(
    Path(id): Path<String>,
    JsonQuery(params): JsonQuery<TilesetParams>,
    State(state): State<AppState>,
) -> Result<Response, Tiles3dError> {
    let state = state.load_full();
    let (engine, _config) = lookup(&state, &id)?;
    let info = engine.volume_info();
    let representation = Representation::parse(params.representation.as_deref())?;
    // Validate the detail tier up front so a bad `resolution=` is a 400 for *any*
    // representation, not silently ignored on a `points` request (which doesn't
    // use it). Only the mesh arm below consumes the parsed value.
    let resolution = Resolution::parse(params.resolution.as_deref())?;

    // Resolve + validate the quantity against what the collection advertises.
    check_quantity(&info, params.quantity.as_deref(), &id)?;
    let quantity = params
        .quantity
        .clone()
        .unwrap_or_else(|| info.default_quantity.clone());
    if quantity.is_empty() {
        return Err(Tiles3dError::NotFound(format!(
            "collection '{id}' has no quantities"
        )));
    }
    let region = info.region.ok_or_else(|| {
        Tiles3dError::NotFound(format!("collection '{id}' has no spatial coverage yet"))
    })?;

    // Carry the resolved quantity (and pinned time, if any) into the content
    // URI so the content fetch is deterministic. Re-format the parsed time as
    // UTC `…Z` — a raw `+hh:mm` offset would be decoded as a space by the
    // client's URL parser and 400 on the fetch.
    let time = params.datetime.as_deref().map(parse_datetime).transpose()?;
    let mut query = format!("quantity={}", pct_encode(&quantity));
    if let Some(dt) = time {
        query.push_str(&format!("&datetime={}", dt.format("%Y-%m-%dT%H:%M:%SZ")));
    }

    let tileset = match representation {
        Representation::Points => {
            if let Some(min) = params.min_value {
                // `serde_urlencoded` parses "NaN"/"inf" as a valid f64; a
                // non-finite threshold filters every point → a silently-empty
                // tile. Reject → 400. (f64 Display is URL-safe for a finite
                // value: digits, `.`, `-`.)
                if !min.is_finite() {
                    return Err(Tiles3dError::BadRequest("min_value must be finite".into()));
                }
                query.push_str(&format!("&min_value={min}"));
            }
            let content_uri = format!("content.pnts?{query}");
            ds_3dtiles::tileset_json_for_region(region, &content_uri)
                .map_err(|e| Tiles3dError::Internal(format!("tileset build failed: {e}")))?
        }
        Representation::Isosurface | Representation::EchoTop => {
            // Both glTF products need the voxel grid. `voxel_grid` couples the
            // capability with the origin, so such a collection always has the
            // origin — no separate `None` → 500 path.
            let caps = info.voxel_grid.as_ref().ok_or_else(|| {
                let name = if representation == Representation::EchoTop {
                    "echo-top"
                } else {
                    "isosurface"
                };
                Tiles3dError::BadRequest(format!(
                    "collection '{id}' does not support the {name} representation"
                ))
            })?;
            // The glTF `.glb` content has no embedded origin (unlike `.pnts`
            // `RTC_CENTER`), so the tileset places it via a `transform` = the
            // volume origin (antenna) in ECEF — taken from `VolumeInfo` so we
            // don't sample the grid just to emit the tileset.
            let [olon, olat, oh] = caps.origin;
            let rtc = geodetic_to_ecef(olon, olat, oh);
            if let Some(raw) = &params.threshold {
                let thresholds = parse_thresholds(raw)?;
                // Nested shells are an isosurface feature; an echo top is one
                // surface per column and has exactly one threshold.
                if representation == Representation::EchoTop && thresholds.len() > 1 {
                    return Err(Tiles3dError::BadRequest(
                        "echotop takes a single threshold (nested shells are isosurface-only)"
                            .into(),
                    ));
                }
                // Same no-echo-floor gate as the content handler, so a bad
                // threshold is a 400 HERE, not a surprise on the content fetch
                // the tileset points at. (The lowest covers the whole ascending
                // list; the `None` defaults are above the floor by construction.)
                let floor = f64::from(ds_core::volume::NO_ECHO_FLOOR_DBZ);
                if thresholds[0] <= floor {
                    return Err(Tiles3dError::BadRequest(format!(
                        "threshold must be above the no-echo floor ({floor})"
                    )));
                }
                query.push_str(&format!("&threshold={}", thresholds_token(&thresholds)));
            }
            // Carry the detail tier so the content fetch matches the tileset;
            // emit the canonical token even when the request omitted it, so the
            // `content.uri` is self-describing. (Parsed/validated above.)
            query.push_str(&format!("&resolution={}", resolution.as_str()));
            // Tag the mesh product explicitly for *both* (not just echo-top), so
            // the `content.uri` is unambiguous and doesn't depend on the
            // content.glb handler's absent→isosurface default — a future default
            // change there can't then silently repoint old isosurface tilesets.
            query.push_str(match representation {
                Representation::EchoTop => "&representation=echotop",
                _ => "&representation=isosurface",
            });
            let content_uri = format!("content.glb?{query}");
            ds_3dtiles::tileset_json_glb(region, &content_uri, rtc)
                .map_err(|e| Tiles3dError::Internal(format!("tileset build failed: {e}")))?
        }
    };

    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            // Tilesets pinned to an exact advertised volume time are stable
            // like their content (the region is the site's static coverage),
            // so let browsers keep them too — the viewer fetches one tileset
            // per preloaded animation frame.
            (
                header::CACHE_CONTROL,
                cache_control(exact_volume_time(&info, time)),
            ),
        ],
        tileset,
    )
        .into_response())
}

/// A requested `quantity` must be one the collection advertises: a 400
/// here, before any cache lookup, render slot or blocking read. `None`
/// (the default quantity) always passes.
fn check_quantity(
    info: &ds_core::volume::VolumeInfo,
    quantity: Option<&str>,
    id: &str,
) -> Result<(), Tiles3dError> {
    match quantity {
        Some(q) if !info.quantities.iter().any(|(qid, _)| qid == q) => Err(
            Tiles3dError::BadRequest(format!("unknown quantity '{q}' for collection '{id}'")),
        ),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Content (.pnts)
// ---------------------------------------------------------------------------

/// `GET /collections/{id}/content.pnts`
pub async fn get_content(
    headers: HeaderMap,
    Path(id): Path<String>,
    JsonQuery(params): JsonQuery<ContentParams>,
    State(state): State<AppState>,
) -> Result<Response, Tiles3dError> {
    let state = state.load_full();
    let (engine, _config) = lookup(&state, &id)?;

    let time = params.datetime.as_deref().map(parse_datetime).transpose()?;
    let quantity = params.quantity.clone();
    let min_value = params.min_value;
    // A non-finite threshold (parsed from "NaN"/"inf") would drop every point.
    if min_value.is_some_and(|m| !m.is_finite()) {
        return Err(Tiles3dError::BadRequest("min_value must be finite".into()));
    }

    let info = engine.volume_info();
    // Before the cache key and the content pool: distinct bogus names would
    // each miss the cache and hold a scarce content slot only for the engine
    // to reject them (#536).
    check_quantity(&info, quantity.as_deref(), &id)?;
    let exact = exact_volume_time(&info, time);
    // Resolve an absent quantity to the default so both forms share one entry
    // (the engine resolves `None` to the same default).
    let resolved = quantity
        .clone()
        .unwrap_or_else(|| info.default_quantity.clone());
    // Points are painted with the quantity's own ramp (#1137).
    let (colormap, style) = quantity::ramp(&state, &id, &resolved);
    let key = ContentKey {
        collection: id,
        kind: ContentKind::Pnts,
        quantity: resolved,
        datetime: time,
        param_bits: min_value.map(f64::to_bits),
        dims: [0; 3],
        style,
        version: content_version(&info, exact),
    };
    let pinned = exact;

    let engine = engine.clone();
    let semaphore = state.content_semaphore.clone();
    let content = CONTENT_CACHE
        .get_or_compute(key, move |admitted| async move {
            // Sample + encode off the request worker: `read_point_cloud` does
            // blocking HDF5 I/O and a long CPU loop (CLAUDE.md concurrency
            // rules), so bound it with the 3D content pool (never a raster
            // render slot, #380) and run it on a blocking thread. Only the
            // computing (cache-missing) request pays this — hits and
            // coalesced waiters never queue on the pool.
            let job = ds_executor::RenderJob::acquire_volume(semaphore)
                .await
                .map_err(Tiles3dError::from)?;
            admitted.mark();

            // Sample, encode, and hash all on the blocking thread (the ETag
            // hash over a multi-MB tile is real CPU — keep it off the async
            // worker too).
            job.run(move || -> Result<(Vec<u8>, String), Tiles3dError> {
                let cloud = engine.read_point_cloud(quantity.as_deref(), time, min_value, None)?;
                let bytes = ds_3dtiles::encode_pnts(&cloud, colormap.as_ref())
                    .map_err(|e| Tiles3dError::Internal(format!("pnts encode failed: {e}")))?;
                let etag = weak_etag_of(&bytes);
                Ok((bytes, etag))
            })
            .await
            .map_err(Tiles3dError::from)?
        })
        .await?;

    Ok(binary_response(
        &headers,
        "application/octet-stream",
        &content.etag,
        content.bytes,
        pinned,
    ))
}

// ---------------------------------------------------------------------------
// Content (.glb isosurface)
// ---------------------------------------------------------------------------

/// `GET /collections/{id}/content.glb` — a glTF `.glb` mesh of the volume:
/// `representation=isosurface` (default) is a reflectivity shell (marching
/// tetrahedra); `representation=echotop` is extruded echo-top columns. Resampled
/// to a voxel grid and meshed on a blocking thread (bounded by the 3D content
/// pool), encoded by `ds-3dtiles`.
pub async fn get_content_glb(
    headers: HeaderMap,
    Path(id): Path<String>,
    JsonQuery(params): JsonQuery<GlbContentParams>,
    State(state): State<AppState>,
) -> Result<Response, Tiles3dError> {
    let state = state.load_full();
    // `.glb` serves the mesh products. An *absent* representation defaults to
    // the isosurface (the isosurface tileset's `content.uri` omits the param),
    // but an *explicit* `points` is rejected below — the point cloud has its own
    // `content.pnts` route, and a tileset-following client never asks `.glb` for
    // it. (Distinguishing absent from explicit-points is why we don't lean on
    // `Representation::parse`'s `None → Points` default here.)
    let representation = match params.representation.as_deref().map(str::trim) {
        None | Some("") => Representation::Isosurface,
        other => Representation::parse(other)?,
    };
    let product = match representation {
        Representation::Points => {
            return Err(Tiles3dError::BadRequest(
                "use content.pnts for the point-cloud representation".into(),
            ))
        }
        Representation::EchoTop => "echo-top",
        Representation::Isosurface => "isosurface",
    };
    let (engine, _config) = lookup(&state, &id)?;
    let info = engine.volume_info();
    // Reject early if the engine can't produce a voxel grid (avoids a blocking
    // task just to return the trait's "unsupported" → 404).
    if info.voxel_grid.is_none() {
        return Err(Tiles3dError::BadRequest(format!(
            "collection '{id}' does not support the {product} representation"
        )));
    }
    // Validate the quantity against the advertised set *before* the blocking
    // task, like the `.pnts` handler — an unknown name shouldn't trigger a full
    // `read_voxel_grid` (HDF5 open + polar scan) just to be rejected.
    check_quantity(&info, params.quantity.as_deref(), &id)?;

    let time = params.datetime.as_deref().map(parse_datetime).transpose()?;
    let quantity = params.quantity.clone();
    // Detail tier (`low`/`med`/`high`, default `med`) → voxel-grid dims, applied
    // to both mesh products. A bad value is a 400 before the blocking task.
    let dims = Resolution::parse(params.resolution.as_deref())?.dims();
    // The applied threshold list (ascending, deduped): one value for echo-top,
    // one or more nested shells for the isosurface (#363).
    let thresholds = match params.threshold.as_deref() {
        None => vec![match representation {
            Representation::EchoTop => ECHO_TOP_DEFAULT_THRESHOLD,
            _ => ISOSURFACE_DEFAULT_THRESHOLD,
        }],
        Some(raw) => parse_thresholds(raw)?,
    };
    if representation == Representation::EchoTop && thresholds.len() > 1 {
        return Err(Tiles3dError::BadRequest(
            "echotop takes a single threshold (nested shells are isosurface-only)".into(),
        ));
    }
    // Both products lean on the engine's no-echo floor: the isosurface seals NaN
    // at it; an echo-top column needs its threshold above it (else clear air
    // would count as echo). (v1: the floor is dBZ for every quantity — #350.)
    // Checking the lowest covers the whole ascending list.
    let floor = f64::from(ds_core::volume::NO_ECHO_FLOOR_DBZ);
    if thresholds[0] <= floor {
        return Err(Tiles3dError::BadRequest(format!(
            "threshold must be above the no-echo floor ({floor})"
        )));
    }
    // For error messages (e.g. "no isosurface at threshold 20, 35, 50").
    let threshold_label = thresholds
        .iter()
        .map(f64::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    let exact = exact_volume_time(&info, time);
    let resolved = quantity
        .clone()
        .unwrap_or_else(|| info.default_quantity.clone());
    // Isosurface shells take their colours from the quantity's ramp (#1137);
    // echo-top columns are coloured by height, whatever the quantity.
    let (colormap, style) = quantity::ramp(&state, &id, &resolved);
    let key = ContentKey {
        collection: id,
        kind: match representation {
            Representation::EchoTop => ContentKind::EchoTop,
            _ => ContentKind::Isosurface,
        },
        quantity: resolved,
        datetime: time,
        // The *applied* thresholds (default already folded in above, sorted +
        // deduped), so a defaulted and an explicit-default request share one
        // entry whatever the spelling.
        param_bits: Some(thresholds_bits(&thresholds)),
        dims,
        style: match representation {
            Representation::EchoTop => 0,
            _ => style,
        },
        version: content_version(&info, exact),
    };
    let pinned = exact;

    let engine = engine.clone();
    let semaphore = state.content_semaphore.clone();
    let id_for_err = key.collection.clone();
    let content = CONTENT_CACHE
        .get_or_compute(key, move |admitted| async move {
            // read_voxel_grid + meshing do blocking HDF5 I/O + a long CPU
            // loop, so bound them with the 3D content pool and run on a
            // blocking thread (same rule as the `.pnts` path). Only the
            // computing request pays this.
            let job = ds_executor::RenderJob::acquire_volume(semaphore)
                .await
                .map_err(Tiles3dError::from)?;
            admitted.mark();

            job.run(move || -> Result<(Vec<u8>, String), Tiles3dError> {
                let result = match representation {
                    Representation::EchoTop => {
                        let grid =
                            engine.read_voxel_grid(quantity.as_deref(), time, Some(dims), None)?;
                        ds_3dtiles::encode_echo_top_columns_glb(
                            &grid,
                            thresholds[0],
                            &*ECHO_TOP_COLORMAP,
                        )
                    }
                    Representation::Isosurface => {
                        let grid =
                            engine.read_voxel_grid(quantity.as_deref(), time, Some(dims), None)?;
                        // Colour each shell at its threshold, alpha ramped outer-
                        // translucent → inner-opaque (#363; one threshold = one
                        // opaque shell, the classic look); seal NaN at the no-echo floor
                        // so shells close into solid blobs (`floor <
                        // thresholds[0]` guaranteed above).
                        let shells = ds_3dtiles::nested_shells(&thresholds, colormap.as_ref());
                        ds_3dtiles::encode_isosurfaces_glb(&grid, &shells, Some(floor))
                    }
                    // Rejected before the blocking task (see the `product` match).
                    Representation::Points => unreachable!("points rejected above"),
                };
                let bytes = result.map_err(|e| match e {
                    // No surface / no columns (threshold above all echo) — 404.
                    ds_3dtiles::Tiles3dError::Empty => Tiles3dError::NotFound(format!(
                        "no {product} at threshold {threshold_label} for collection '{id_for_err}'"
                    )),
                    // Client-driven (threshold too low for this grid) — 400.
                    ds_3dtiles::Tiles3dError::TooLarge(_) => Tiles3dError::BadRequest(format!(
                        "threshold {threshold_label} produces too large a {product}; raise it"
                    )),
                    // Unreachable (floor < threshold above) — defensive 400. Only
                    // the isosurface encoder emits this today, but this `map_err`
                    // covers both products, so use `{product}` for consistency.
                    ds_3dtiles::Tiles3dError::BackgroundNotBelowThreshold { .. } => {
                        Tiles3dError::BadRequest(format!(
                            "{product} sealing floor is not below the threshold"
                        ))
                    }
                    other => Tiles3dError::Internal(format!("{product} encode failed: {other}")),
                })?;
                let etag = weak_etag_of(&bytes);
                Ok((bytes, etag))
            })
            .await
            .map_err(Tiles3dError::from)?
        })
        .await?;

    // glTF binary media type (CesiumJS also keys off the `.glb` magic).
    Ok(binary_response(
        &headers,
        "model/gltf-binary",
        &content.etag,
        content.bytes,
        pinned,
    ))
}

// ---------------------------------------------------------------------------
// True voxels (#351): EXT_primitive_voxels cylinder tileset + subtree + content
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct VoxelParams {
    pub quantity: Option<String>,
    pub datetime: Option<String>,
    /// Voxel-grid detail tier (`low`/`med`/`high`). `None` → `med`.
    pub resolution: Option<String>,
}

/// `GET /collections/{id}/voxel/tileset.json` — the implicit-tiling cylinder
/// voxel tileset. O(1): the cylinder extent + origin come from `VolumeInfo`'s
/// `VoxelGridCaps` (no grid sample). Relative content/subtree URIs resolve under
/// `…/voxel/`; the content URI carries the resolved quantity/time/resolution.
pub async fn get_voxel_tileset(
    Path(id): Path<String>,
    JsonQuery(params): JsonQuery<VoxelParams>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<Response, Tiles3dError> {
    let state = state.load_full();
    let (engine, _config) = lookup(&state, &id)?;
    let info = engine.volume_info();
    let caps = info.voxel_grid.as_ref().ok_or_else(|| {
        Tiles3dError::BadRequest(format!(
            "collection '{id}' does not support the voxels representation"
        ))
    })?;
    if !(caps.radius_m > 0.0 && caps.height_m > 0.0) {
        return Err(Tiles3dError::NotFound(format!(
            "collection '{id}' has no voxel coverage yet"
        )));
    }
    check_quantity(&info, params.quantity.as_deref(), &id)?;
    let quantity = params
        .quantity
        .clone()
        .unwrap_or_else(|| info.default_quantity.clone());
    if quantity.is_empty() {
        return Err(Tiles3dError::NotFound(format!(
            "collection '{id}' has no quantities"
        )));
    }
    let resolution = Resolution::parse(params.resolution.as_deref())?;
    let [n_r, n_a, n_h] = resolution.dims();

    // The content fetch must render the same selection — bake it into the
    // (relative) content URI's query, alongside the implicit-tiling placeholders.
    let time = params.datetime.as_deref().map(parse_datetime).transpose()?;
    let mut q = format!("quantity={}", pct_encode(&quantity));
    if let Some(dt) = time {
        q.push_str(&format!("&datetime={}", dt.format("%Y-%m-%dT%H:%M:%SZ")));
    }
    q.push_str(&format!("&resolution={}", resolution.as_str()));
    let content_uri = format!("content/{{level}}/{{x}}/{{y}}/{{z}}.glb?{q}");

    let [olon, olat, oh] = caps.origin;
    let tileset = ds_3dtiles::tileset_json_voxels(
        olon,
        olat,
        oh,
        caps.radius_m,
        caps.height_m,
        [n_r, n_a, n_h],
        &quantity,
        // Property statistics: the reflectivity display range (the viewer
        // offers voxels for reflectivity only, #1137).
        quantity::REFLECTIVITY_RANGE.0,
        quantity::REFLECTIVITY_RANGE.1,
        &content_uri,
        "subtrees/{level}/{x}/{y}/{z}.json",
    )
    .map_err(|e| Tiles3dError::Internal(format!("voxel tileset build failed: {e}")))?;

    // Deterministic bytes for a given (quantity, datetime, resolution, caps) —
    // route through the shared ETag/conditional-GET helper so a CesiumJS poll
    // with a matching `If-None-Match` short-circuits to 304 (matches the
    // `content.pnts`/`content.glb` handlers).
    let pinned = exact_volume_time(&info, time);
    let bytes = Bytes::from(tileset.into_bytes());
    let etag = weak_etag_of(&bytes);
    Ok(binary_response(
        &headers,
        "application/json",
        &etag,
        bytes,
        pinned,
    ))
}

/// `GET /collections/{id}/voxel/subtrees/{*tile}` — the implicit-tiling
/// availability subtree. One tile is available (the root), so every requested
/// slot returns the same constant subtree.
pub async fn get_voxel_subtree(
    Path((id, tile)): Path<(String, String)>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<Response, Tiles3dError> {
    let state = state.load_full();
    let (engine, _config) = lookup(&state, &id)?;
    // Same support/coverage gate (and status codes) as the tileset/content
    // handlers, so the three voxel routes agree on whether a collection serves
    // voxels: no voxel grid → 400, no coverage yet → 404.
    let caps = engine.volume_info().voxel_grid.ok_or_else(|| {
        Tiles3dError::BadRequest(format!("collection '{id}' does not support voxels"))
    })?;
    if !(caps.radius_m > 0.0 && caps.height_m > 0.0) {
        return Err(Tiles3dError::NotFound(format!(
            "collection '{id}' has no voxel coverage yet"
        )));
    }
    if !is_root_voxel_tile(&tile) {
        return Err(Tiles3dError::NotFound(format!(
            "voxel subtree '{tile}' is out of range (single-tile set)"
        )));
    }
    // Constant body ⇒ constant ETag; route through `binary_response` so a
    // CesiumJS subtree re-poll with a matching `If-None-Match` short-circuits to
    // 304 (the subtree is fetched during voxel traversal). The body never
    // changes (single-tile set), so it gets the long-lived policy.
    let bytes = Bytes::from(
        ds_3dtiles::voxel_subtree_json()
            .map_err(|e| Tiles3dError::Internal(format!("voxel subtree build failed: {e}")))?
            .into_bytes(),
    );
    let etag = weak_etag_of(&bytes);
    Ok(binary_response(
        &headers,
        "application/json",
        &etag,
        bytes,
        true,
    ))
}

/// The implicit voxel tiling is a single tile (`subtreeLevels`/`availableLevels`
/// = 1), so only the root `0/0/0/0` slot exists. The `{*tile}` capture is the
/// `{level}/{x}/{y}/{z}.{ext}` path; accept only the root and 404 anything else,
/// rather than serving the root's constant subtree/content for an out-of-range
/// coordinate a strict client (or a fuzzer) might request.
fn is_root_voxel_tile(tile: &str) -> bool {
    let path = tile.rsplit_once('.').map_or(tile, |(stem, _)| stem);
    let mut parts = path.split('/');
    [
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ] == [Some("0"), Some("0"), Some("0"), Some("0"), None]
}

/// `GET /collections/{id}/voxel/content/{*tile}` — the `EXT_primitive_voxels`
/// glTF `.glb`. Samples the grid (blocking) under the same admission as the
/// point and mesh content paths, keyed on the volume the engine selects;
/// content-derived ETag.
pub async fn get_voxel_content(
    headers: HeaderMap,
    Path((id, tile)): Path<(String, String)>,
    JsonQuery(params): JsonQuery<VoxelParams>,
    State(state): State<AppState>,
) -> Result<Response, Tiles3dError> {
    let state = state.load_full();
    let (engine, _config) = lookup(&state, &id)?;
    let info = engine.volume_info();
    // Same support/coverage gate as `get_voxel_tileset`/`get_voxel_subtree` (no
    // grid → 400, no coverage yet → 404). Crucially this 404s a no-coverage site
    // CHEAPLY — before acquiring a content-pool slot and a `spawn_blocking`
    // task that would otherwise sample, encode, and only then 404 via `Empty`.
    let caps = info.voxel_grid.as_ref().ok_or_else(|| {
        Tiles3dError::BadRequest(format!("collection '{id}' does not support voxels"))
    })?;
    if !(caps.radius_m > 0.0 && caps.height_m > 0.0) {
        return Err(Tiles3dError::NotFound(format!(
            "collection '{id}' has no voxel coverage yet"
        )));
    }
    if !is_root_voxel_tile(&tile) {
        return Err(Tiles3dError::NotFound(format!(
            "voxel content '{tile}' is out of range (single-tile set)"
        )));
    }
    check_quantity(&info, params.quantity.as_deref(), &id)?;
    let time = params.datetime.as_deref().map(parse_datetime).transpose()?;
    let quantity = params.quantity.clone();
    let dims = Resolution::parse(params.resolution.as_deref())?.dims();

    let exact = exact_volume_time(&info, time);
    // The volume the engine reads for `time`, by its own selection rule:
    // every instant nearest one volume keys one entry and one computation,
    // which reads at that volume's time, so its bytes are that volume's.
    let volume_time = engine.resolve_volume_time(time, None);
    let key = ContentKey {
        collection: id,
        kind: ContentKind::Voxels,
        quantity: quantity
            .clone()
            .unwrap_or_else(|| info.default_quantity.clone()),
        datetime: volume_time,
        param_bits: None,
        dims,
        // Voxel content is values only; the viewer colours it.
        style: 0,
        version: content_version(&info, exact),
    };
    let pinned = exact;

    let engine = engine.clone();
    let semaphore = state.content_semaphore.clone();
    let id_for_err = key.collection.clone();
    let content = CONTENT_CACHE
        .get_or_compute(key, move |admitted| async move {
            // Admitted as points and meshes are: a slot of the 3D content
            // pool (never a raster render slot, see `CONTENT_SLOTS`), a
            // place in the bounded 3D content queue while it waits for
            // one, and the 30 s volume deadline over the wait, the resample
            // and the encode. The flight outlives its HTTP waiters, so the
            // queue bound and the deadline are what end work nobody reads.
            // Only the computing request pays.
            let job = ds_executor::RenderJob::acquire_volume(semaphore)
                .await
                .map_err(Tiles3dError::from)?;
            admitted.mark();
            job.run(move || -> Result<(Vec<u8>, String), Tiles3dError> {
                let grid =
                    engine.read_voxel_grid(quantity.as_deref(), volume_time, Some(dims), None)?;
                let bytes = ds_3dtiles::encode_voxels_glb(&grid).map_err(|e| match e {
                    ds_3dtiles::Tiles3dError::Empty => Tiles3dError::NotFound(format!(
                        "no voxel data for collection '{id_for_err}'"
                    )),
                    other => Tiles3dError::Internal(format!("voxel encode failed: {other}")),
                })?;
                let etag = weak_etag_of(&bytes);
                Ok((bytes, etag))
            })
            .await
            .map_err(Tiles3dError::from)?
        })
        .await?;

    Ok(binary_response(
        &headers,
        "model/gltf-binary",
        &content.etag,
        content.bytes,
        pinned,
    ))
}

// ---------------------------------------------------------------------------
// Landing / collections
// ---------------------------------------------------------------------------

/// The 400 of a JSON-only document whose `f` names another format, `html`
/// included (#1132): the wording other APIs' JSON-only resources use,
/// naming the one format served. `what` names the document.
fn json_only(pairs: &[(String, String)], what: &str) -> Result<(), Tiles3dError> {
    let f = pairs
        .iter()
        .find(|(key, _)| key == "f")
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty());
    match f {
        None => Ok(()),
        Some(f) if f.eq_ignore_ascii_case("json") || f.eq_ignore_ascii_case("application/json") => {
            Ok(())
        }
        Some(other) => Err(Tiles3dError::BadRequest(format!(
            "Format '{other}' is not supported for {what}. Supported: json"
        ))),
    }
}

/// `GET /` — API landing document.
pub async fn landing_page(
    State(state): State<AppState>,
    JsonQuery(pairs): JsonQuery<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Tiles3dError> {
    json_only(&pairs, "the 3D Tiles landing document")?;
    let state = state.load_full();
    let base = &request_base_url(&state, &headers);
    Ok(Json(json!({
        "title": "MeteoCore — 3D Tiles",
        "description": "Volumetric weather data as OGC 3D Tiles (radar polar volumes)",
        "links": [
            { "href": format!("{base}/3dtiles/"), "rel": "self", "type": "application/json", "title": "This document" },
            { "href": format!("{base}/3dtiles/collections"), "rel": "data", "type": "application/json", "title": "Collections" },
            { "href": format!("{base}/3dtiles/viewer"), "rel": "alternate", "type": "text/html", "title": "Interactive 3D Tiles viewer" },
        ]
    })))
}

/// `GET /collections` — list 3D-Tiles-capable collections.
pub async fn collections(
    State(state): State<AppState>,
    JsonQuery(pairs): JsonQuery<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Tiles3dError> {
    json_only(&pairs, "the 3D Tiles collection list")?;
    let state = state.load_full();
    let base = &request_base_url(&state, &headers);
    let mut ids: Vec<&String> = state.volume_engines.keys().collect();
    ids.sort();
    let items: Vec<_> = ids
        .iter()
        .map(|id| collection_doc(&state, id, base, false))
        .collect();
    Ok(Json(json!({ "collections": items })))
}

/// `GET /collections/{id}` — one collection document.
pub async fn collection(
    Path(id): Path<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Tiles3dError> {
    let state = state.load_full();
    // 404 if not a volume collection.
    lookup(&state, &id)?;
    Ok(Json(collection_doc(
        &state,
        &id,
        &request_base_url(&state, &headers),
        true,
    )))
}

/// One collection's document. `detail` adds each quantity's `legend` and the
/// `color_axes`: the collection list leaves them out (a legend is ~24 stops, ten-odd quantities a
/// radar site), since a client draws a legend for one collection at a time.
fn collection_doc(state: &TilesState3d, id: &str, base: &str, detail: bool) -> serde_json::Value {
    let cfg = state.collections.get(id);
    let title = cfg
        .map(|c| c.title.clone())
        .unwrap_or_else(|| id.to_string());
    let description = cfg.map(|c| c.description.clone()).unwrap_or_default();
    let info = state.volume_engines.get(id).map(|e| e.volume_info());
    // Each quantity with how it is drawn (#1137): its unit, the suggested
    // point/voxel floor (`null` when the quantity has no weak end to drop)
    // and, in the collection's own document, the legend of the ramp its
    // points are painted with. Precomputed per load, so this only clones.
    let mut default_legend = serde_json::Value::Null;
    let quantities: Vec<_> = info
        .as_ref()
        .map(|i| {
            i.quantities
                .iter()
                .map(|(qid, label)| {
                    let style = quantity::resolve(state, id, i, qid, label);
                    if *qid == i.default_quantity {
                        default_legend = style.legend().clone();
                    }
                    let mut entry = json!({
                        "id": qid,
                        "label": label,
                        "unit": style.unit(),
                        "min_value": style.min_value(),
                    });
                    if detail {
                        entry["legend"] = style.legend().clone();
                    }
                    entry
                })
                .collect()
        })
        .unwrap_or_default();
    // Available volume timestamps (RFC 3339 `…Z`) — the time axis a client scrubs
    // for animation. Each value round-trips straight back as the `?datetime=` on
    // tileset.json/content.*. `VolumeInfo.times` is already sorted ascending +
    // deduped by the engine, so emit directly (no per-request sort — this is a
    // metadata accessor, #211).
    let times: Vec<String> = info
        .as_ref()
        .map(|i| {
            i.times
                .iter()
                .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
                .collect()
        })
        .unwrap_or_default();
    // Every volume collection serves a point cloud; those whose engine can also
    // produce a voxel grid additionally serve the two glTF mesh products
    // (isosurface, echo-top). The viewer reads this to populate its toggle.
    let supports_mesh = info.as_ref().is_some_and(|i| i.voxel_grid.is_some());
    // Voxels need a non-degenerate cylinder: the `voxel/tileset.json` route
    // 404s unless `radius_m > 0 && height_m > 0` (a healthy site that has
    // ingested no volumes yet has `radius_m = 0`). Gate the advertisement on the
    // SAME condition so we never advertise a representation whose tileset is a
    // 404 — the failure a `Cesium3DTilesVoxelProvider` can't tell apart from
    // "voxels unsupported". The mesh products degrade differently (404 on the
    // *content* endpoint, not the tileset), so they stay on `supports_mesh`.
    let supports_voxels = info
        .as_ref()
        .and_then(|i| i.voxel_grid.as_ref())
        .is_some_and(|c| c.radius_m > 0.0 && c.height_m > 0.0);
    let mut representations = vec!["points"];
    if supports_mesh {
        representations.push("isosurface");
        representations.push("echotop");
    }
    if supports_voxels {
        // True cylindrical voxels (#351) — its own implicit-tiling tileset under
        // `…/voxel/`, not a `?representation=` variant of the shared tileset.
        representations.push("voxels");
    }
    // A link per representation so a link-following client (not just one that
    // reads `representations` and builds URLs itself) can discover them.
    let collection =
        api_common::collection_url(&format!("{base}{}", api_common::mounts::TILES_3D), id);
    let mut links = vec![
        json!({ "href": collection.as_str(), "rel": "self", "type": "application/json", "title": "This document" }),
        json!({ "href": format!("{collection}/tileset.json"), "rel": "3dtiles", "type": "application/json", "title": "3D Tiles tileset (point cloud)" }),
    ];
    if supports_mesh {
        links.push(json!({ "href": format!("{collection}/tileset.json?representation=isosurface"), "rel": "3dtiles", "type": "application/json", "title": "3D Tiles tileset (isosurface mesh)" }));
        links.push(json!({ "href": format!("{collection}/tileset.json?representation=echotop"), "rel": "3dtiles", "type": "application/json", "title": "3D Tiles tileset (echo-top columns)" }));
    }
    if supports_voxels {
        links.push(json!({ "href": format!("{collection}/voxel/tileset.json"), "rel": "3dtiles", "type": "application/json", "title": "3D Tiles tileset (cylindrical voxels)" }));
    }
    // The bundled viewer opened on this collection, and the collection's HTML
    // page where another API serves it: the way forward when the 3D view
    // cannot start (#1137).
    links.push(json!({ "href": format!("{base}/3dtiles/viewer?collection={}", pct_encode(id)), "rel": "alternate", "type": "text/html", "title": "3D viewer" }));
    if let Some(page) = state.collection_pages.get(id) {
        links.push(json!({ "href": format!("{base}{page}?f=html"), "rel": "related", "type": "text/html", "title": "Collection page" }));
    }
    let mut doc = json!({
        "id": id,
        "title": title,
        "description": description,
        "quantities": quantities,
        "times": times,
        "representations": representations,
        // The default quantity's legend, kept for clients that predate the
        // per-quantity ones.
        "legend": default_legend,
        "links": links,
    });
    if detail {
        doc["color_axes"] = representations
            .iter()
            .filter_map(|r| Some((r.to_string(), COLOR_AXES.get(*r)?.clone())))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::{is_root_voxel_tile, pct_encode};

    #[test]
    fn pct_encode_passes_unreserved_and_escapes_specials() {
        assert_eq!(pct_encode("DBZH"), "DBZH");
        assert_eq!(pct_encode("a-b_c.d~e"), "a-b_c.d~e");
        // Chars that would break a query value are escaped.
        assert_eq!(pct_encode("a&b+c#d%e"), "a%26b%2Bc%23d%25e");
        assert_eq!(pct_encode("x y"), "x%20y");
    }

    #[test]
    fn only_the_root_voxel_tile_is_accepted() {
        // Root, with either content extension (or none).
        assert!(is_root_voxel_tile("0/0/0/0.json"));
        assert!(is_root_voxel_tile("0/0/0/0.glb"));
        assert!(is_root_voxel_tile("0/0/0/0"));
        // Any non-root coordinate, wrong arity, or non-numeric is rejected
        // (single-tile implicit set → only 0/0/0/0 exists).
        for bad in [
            "1/0/0/0.json",
            "0/0/0/1.json",
            "0/1/0/0.glb",
            "0/0/0.json",     // too few
            "0/0/0/0/0.json", // too many
            "a/0/0/0.json",
            "",
        ] {
            assert!(!is_root_voxel_tile(bad), "{bad:?} should be rejected");
        }
    }
}
