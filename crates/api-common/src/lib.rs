//! Shared OGC API Common HTTP plumbing and HTML representations. Pure search
//! and extent policy stays in ds-core; adapters supply metadata and engine facets.

pub mod caching;
pub mod csp;
pub mod errors;
pub mod map_frame;
pub mod shared;
pub mod subset;
pub mod workbench;

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequestParts, Query};
use axum::http::{header, request::Parts, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use ds_core::collection_search::{
    CollectionMatch, CollectionParameter, CollectionSortKey, CollectionSortProperty, SearchParams,
    SearchQueryParams, DEFAULT_LIMIT, MAX_LIMIT, MAX_SEARCH_TERMS,
};
use ds_core::config::CollectionConfig;
use ds_core::discovery::Discovery;
use ds_core::html::{self, LinkView, NegotiationError, Wanted};
use ds_core::map_engine::{CompositeDef, RasterInfo};
use serde_json::{json, Value};

/// Existing Common declarations, centralized to keep all API surfaces aligned.
/// Part 4 is intentionally absent: draft 25-046 retrieved 2026-09-17 requires
/// sd/resolution in addition to the supported search controls. See the
/// repository's docs/ogc-api-common-matrix.md for remaining class-level gaps.
pub const CONFORMANCE_CLASSES: &[&str] = &[
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/core",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/landing-page",
    "http://www.opengis.net/spec/ogcapi-common-1/1.0/conf/oas30",
    "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/collections",
    "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/json",
    "http://www.opengis.net/spec/ogcapi-common-2/1.0/conf/html",
];

/// Paths at which the per-API services are mounted below the external base URL.
/// The server nests each router here; cross-API links target these services.
/// OpenAPI tags. Swagger UI groups operations by tag, and an untagged
/// operation lands in a catch-all "default" group. Data-access operations
/// are tagged with their collection id; these name the rest.
pub mod openapi_tags {
    /// Landing page, conformance declaration and the collection catalog.
    pub const DISCOVERY: &str = "Discovery";
    pub const DISCOVERY_DESCRIPTION: &str =
        "Landing page, conformance declaration and collection catalog (OGC API - Common)";
    /// Tile matrix sets (Tiles `/tileMatrixSets`).
    pub const TILING_SCHEMES: &str = "Tiling schemes";
    pub const TILING_SCHEMES_DESCRIPTION: &str = "Tile matrix sets (OGC 2D TileMatrixSet 2.0)";
}

pub mod mounts {
    pub const EDR: &str = "/edr";
    pub const FEATURES: &str = "/features";
    pub const MAPS: &str = "/maps";
    pub const TILES: &str = "/tiles";
    /// WMS 1.3.0, outside the shared root: the collection page's WMS draw
    /// mode requests its GetMap here (#1220).
    pub const WMS: &str = "/wms";
    /// OGC 3D Tiles, outside the shared root: a radar volume's collection
    /// page links its tileset here (#1228).
    pub const TILES_3D: &str = "/3dtiles";
}

/// `{root}/collections/{id}`, the id percent-encoded as one path segment
/// ([`workbench::path_segment`]): the one home of a collection's URL and of
/// every path below it (#1534). `root` is an API's absolute root, or its
/// mount for an OpenAPI path key. Ids are free text, and one written into a
/// link as it is (`radar eu`, `50%25`, `a?b`) is no URL, or names another
/// resource. An id of unreserved characters is its own segment.
pub fn collection_url(root: &str, id: &str) -> String {
    format!("{root}/collections/{}", workbench::path_segment(id))
}

/// Registered OGC link relation types. Standards print some as `https://`
/// aliases; the register's canonical `http://` form is what their test suites
/// match. Features and EDR also require the short `conformance` and `data`
/// relations on the landing page, so those are emitted in both forms.
pub mod rel {
    pub const CONFORMANCE: &str = "http://www.opengis.net/def/rel/ogc/1.0/conformance";
    pub const DATA: &str = "http://www.opengis.net/def/rel/ogc/1.0/data";
    pub const MAP: &str = "http://www.opengis.net/def/rel/ogc/1.0/map";
    pub const STYLES: &str = "http://www.opengis.net/def/rel/ogc/1.0/styles";
    pub const LEGEND: &str = "http://www.opengis.net/def/rel/ogc/1.0/legend";
    pub const TILESETS_MAP: &str = "http://www.opengis.net/def/rel/ogc/1.0/tilesets-map";
    pub const TILESETS_VECTOR: &str = "http://www.opengis.net/def/rel/ogc/1.0/tilesets-vector";
    pub const TILING_SCHEME: &str = "http://www.opengis.net/def/rel/ogc/1.0/tiling-scheme";
    pub const TILING_SCHEMES: &str = "http://www.opengis.net/def/rel/ogc/1.0/tiling-schemes";
    pub const SORTABLES: &str = "http://www.opengis.net/def/rel/ogc/1.0/sortables";
    pub const GEODATA: &str = "http://www.opengis.net/def/rel/ogc/1.0/geodata";
}

/// Mount path of an API router below the external base URL, supplied to its
/// handlers as a request extension. Links are built from base URL + mount, so
/// one handler set can serve both a per-API service and a shared root (#789).
#[derive(Clone, Copy, Debug)]
pub struct Mount(pub &'static str);

impl Mount {
    /// Absolute URL of the API root (landing page), without a trailing slash.
    pub fn root(self, base: &str) -> String {
        format!("{base}{}", self.0)
    }
}

/// The API a response belongs to, recorded as a response extension for
/// request logs and metrics: routes of a shared root carry no API segment.
#[derive(Clone, Copy, Debug)]
pub struct ApiKind(pub &'static str);

/// Tag every response of `router` with `kind` (see [`ApiKind`]).
pub fn tag_api_kind(router: axum::Router, kind: &'static str) -> axum::Router {
    router.layer(axum::middleware::map_response(
        move |mut response: Response| async move {
            response.extensions_mut().insert(ApiKind(kind));
            response
        },
    ))
}

/// A JSON error response: a status and a `{"code", "description"}` body.
/// Converting it into a response also attaches `code: description` as a
/// [`ds_core::error::ErrorReason`], which the server's request-logging
/// middleware writes as the log line's `error` field (#119). The reason
/// mirrors the client-visible body, so a 5xx whose body carries only a
/// generic description (root CLAUDE.md Critical Rule 11) logs only that too.
/// A 503 `ServerBusy` also carries `Retry-After: 1`, as every API's busy
/// answer does, and a 503 [`SOURCE_UNAVAILABLE`] `Retry-After: 10`.
pub struct JsonError(pub StatusCode, pub Json<Value>);

/// The `code` of the 503 every API answers a data source that kept refusing
/// a read with ([`DataServerError::Unavailable`], #1355).
///
/// [`DataServerError::Unavailable`]: ds_core::error::DataServerError::Unavailable
pub const SOURCE_UNAVAILABLE: &str = "SourceUnavailable";

/// The JSON 503 for a [`DataServerError::Unavailable`] (#1355): code
/// [`SOURCE_UNAVAILABLE`], a description naming no upstream, and
/// `Retry-After: 10`, which [`JsonError`] adds. The caller logs the error
/// itself, at WARN: an upstream's throttling is no fault of the server.
///
/// [`DataServerError::Unavailable`]: ds_core::error::DataServerError::Unavailable
pub fn source_unavailable() -> JsonError {
    JsonError(
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "code": SOURCE_UNAVAILABLE,
            "description": ds_core::error::DataServerError::UNAVAILABLE_DESCRIPTION,
        })),
    )
}

impl From<(StatusCode, Json<Value>)> for JsonError {
    fn from((status, body): (StatusCode, Json<Value>)) -> Self {
        Self(status, body)
    }
}

impl IntoResponse for JsonError {
    fn into_response(self) -> Response {
        let Self(status, body) = self;
        let field = |name| body.get(name).and_then(Value::as_str).unwrap_or_default();
        let reason =
            ds_core::error::ErrorReason(format!("{}: {}", field("code"), field("description")));
        let retry_after = match field("code") {
            _ if status != StatusCode::SERVICE_UNAVAILABLE => None,
            "ServerBusy" => Some(HeaderValue::from_static("1")),
            SOURCE_UNAVAILABLE => Some(HeaderValue::from(
                ds_core::error::DataServerError::UNAVAILABLE_RETRY_AFTER_SECS,
            )),
            _ => None,
        };
        let mut response = (status, body).into_response();
        if let Some(retry_after) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after);
        }
        response.extensions_mut().insert(reason);
        response
    }
}

/// The representation `f` and the `Accept` header ask for
/// ([`ds_core::html::negotiate`]), or why `f` names none: a 400, which each
/// API answers in its own error type (#306). The response chosen carries
/// [`with_vary`].
pub fn negotiate(f: Option<&str>, headers: &HeaderMap) -> Result<Wanted, NegotiationError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    html::negotiate(f, accept)
}

/// Tag a content-negotiated response with `Vary: Accept` so shared caches
/// don't serve the JSON body to a client that asked for HTML (or vice versa).
/// Appended, so a `Vary` set by another layer, such as compression's
/// `Vary: Accept-Encoding`, is kept.
pub fn with_vary(mut response: Response) -> Response {
    response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static("accept"));
    response
}

pub fn conformance_classes(api_classes: &[&'static str]) -> Vec<&'static str> {
    CONFORMANCE_CLASSES
        .iter()
        .chain(api_classes)
        .copied()
        .collect()
}

/// Validated collection request. Reject unsupported/duplicate parameters before
/// accessing engines and return the same structured 400 on every API surface.
///
/// The representation is negotiated first, from the raw `f` and `Accept`
/// (#1132): a JSON request with a bad parameter is that 400, while an HTML
/// one is extracted with the rejection, and [`collections_response`]
/// answers it with the catalog form marking the field at fault. A request
/// with a bad `f` is not HTML: its 400 names the first fault in the order it
/// always has, the other parameters before the format.
pub struct CollectionRequest {
    wanted: Wanted,
    parsed: Result<(SearchQueryParams, SearchParams), RejectedSearch>,
}

/// An HTML catalog search whose parameters failed validation.
struct RejectedSearch {
    pairs: Vec<(String, String)>,
    error: ds_core::collection_search::SearchError,
}

impl<S: Send + Sync> FromRequestParts<S> for CollectionRequest {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(pairs) = Query::<Vec<(String, String)>>::from_request_parts(parts, state)
            .await
            .map_err(|_| bad_request("Invalid collection query string"))?;
        let f = pairs
            .iter()
            .find(|(k, _)| k == "f")
            .map(|(_, v)| v.as_str());
        let wanted = negotiate(f, &parts.headers);
        let parsed = SearchQueryParams::from_pairs(pairs.clone()).and_then(|query| {
            let search = query.parse()?;
            Ok((query, search))
        });
        match (parsed, wanted) {
            (Err(error), Ok(Wanted::Json) | Err(_)) => Err(bad_request(&error.to_string())),
            (_, Err(error)) => Err(bad_request(&error.to_string())),
            (Ok(parsed), Ok(wanted)) => Ok(Self {
                wanted,
                parsed: Ok(parsed),
            }),
            (Err(error), Ok(Wanted::Html)) => Ok(Self {
                wanted: Wanted::Html,
                parsed: Err(RejectedSearch { pairs, error }),
            }),
        }
    }
}

/// axum's [`Query`] whose rejection is the JSON 400 every other invalid
/// parameter gets, not axum's plain-text one. A struct-shaped query fails
/// before the handler runs on a parameter given twice (`width=1&width=2`);
/// the description is axum's, which names it (#1073). Every struct-shaped
/// query of the Maps, Tiles, EDR and Features routes, of the shared root's
/// Common routes and of the server's `/preview` manifest extracts with it,
/// so none answers in plain text (#1121, #1123).
pub struct JsonQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for JsonQuery<T>
where
    Query<T>: FromRequestParts<S, Rejection = QueryRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(query_rejection)
    }
}

/// The JSON 400 of a query string axum's [`Query`] rejects, in axum's
/// wording. An HTML error page names the parameter (#1132); the JSON body
/// is unchanged.
fn query_rejection(rejection: QueryRejection) -> Response {
    let message = rejection.body_text();
    let detail = errors::ErrorDetail {
        parameter: errors::rejected_field(&message).map(str::to_owned),
        ..Default::default()
    };
    detail.attach(bad_request(&message))
}

fn bad_request(description: &str) -> Response {
    bad_request_msg(description).into_response()
}

/// The JSON 400 of a plain message, such as a [`negotiate`] error (#306).
pub fn bad_request_msg(description: &str) -> JsonError {
    JsonError(
        StatusCode::BAD_REQUEST,
        Json(json!({"code": "BadRequest", "description": description})),
    )
}

/// The OpenAPI response of a JSON 400 whose cause `description` names: the
/// `{"code", "description"}` body, or the error as a page for a request
/// that asked for HTML (#1132).
pub fn bad_request_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": {
            "application/json": {"schema": {"type": "object", "required": ["code", "description"], "properties": {
                "code": {"type": "string"}, "description": {"type": "string"}
            }}},
            "text/html": {"schema": {"type": "string"}}
        }
    })
}

/// The OpenAPI 400 of a content-negotiated metadata resource (a landing
/// page, conformance, a collection): an unsupported or repeated `f`, as
/// EDR documents it (#1123).
pub fn format_error_response() -> Value {
    bad_request_response(
        "Unsupported or repeated `f`. A request that asked for HTML gets the error as a page.",
    )
}

/// One API adapter's view of a collection. Metadata retains API-specific fields;
/// extents must describe the same data as that metadata. Unknown extents remain
/// searchable, per the draft. A single registry snapshot supplies all entries.
pub struct CollectionEntry<'a> {
    pub config: &'a CollectionConfig,
    pub metadata: Value,
    pub bbox: Option<[f64; 4]>,
    pub time: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

/// The order of a JSON collection list without `sortby`: by id.
pub const JSON_DEFAULT_SORT: CollectionSortKey =
    CollectionSortKey::ascending(CollectionSortProperty::Id);

/// Filter, sort, page and represent a collection list at
/// `{surface.root}/collections`. The root is the externally resolved absolute
/// API root (including any proxy prefix and the API mount).
///
/// Without `limit` and `sortby`, JSON lists [`DEFAULT_LIMIT`] collections by
/// id and an HTML page [`workbench::HTML_PAGE_SIZE`] by title (#1141). Links
/// to the same representation leave them out, as the request did; a link to
/// the other representation spells out the page size and order used, so it
/// names the same page.
pub fn collections_response(
    surface: workbench::Surface<'_>,
    request: CollectionRequest,
    entries: Vec<CollectionEntry<'_>>,
) -> Response {
    let url = &format!("{}/collections", surface.root);
    let (query, mut search) = match request.parsed {
        Ok(parsed) => parsed,
        Err(rejected) => return rejected_search(surface, rejected),
    };
    let html = request.wanted == Wanted::Html;
    // An empty `limit`, as a cleared form field sends it, is no limit.
    if html && query.limit.as_deref().is_none_or(|l| l.trim().is_empty()) {
        search.limit = workbench::HTML_PAGE_SIZE;
    }
    if search.sortby.is_empty() {
        search.sortby = vec![if html {
            workbench::HTML_DEFAULT_SORT
        } else {
            JSON_DEFAULT_SORT
        }];
    }
    let facets: Vec<_> = entries
        .iter()
        .map(|entry| CollectionMatch {
            id: &entry.config.id,
            title: &entry.config.title,
            description: &entry.config.description,
            keywords: &entry.config.keywords,
            themes: theme_ids(&entry.metadata),
            // Search the extent a description may advertise: CRS84-normalized,
            // none for a box that describes no area.
            bbox: entry.bbox.and_then(ds_core::geo::crs84_extent),
            time: entry.time,
        })
        .collect();
    let result = ds_core::collection_search::search(&facets, &search);
    // Explicit formats make both Accept-negotiated HTML and JSON links usable
    // without reproducing the original request headers.
    let (format, alternate, media_type, alternate_type) = match request.wanted {
        Wanted::Json => ("json", "html", "application/json", "text/html"),
        Wanted::Html => ("html", "json", "text/html", "application/json"),
    };
    let href = |offset, f| {
        format!(
            "{url}{}",
            query.query_string_with_format(search.limit, offset, f)
        )
    };
    let explicit = query.explicit_page(search.limit, &search.sortby);
    let mut nav = vec![LinkView::new(
        href(search.offset, format),
        "self",
        Some("This page"),
    )];
    if result.has_next {
        nav.push(LinkView::new(
            href(result.next_offset, format),
            "next",
            Some("Next page"),
        ));
    }
    if result.has_prev {
        nav.push(LinkView::new(
            href(result.prev_offset, format),
            "prev",
            Some("Previous page"),
        ));
    }
    nav.push(LinkView::new(
        format!(
            "{url}{}",
            explicit.query_string_with_format(search.limit, search.offset, alternate)
        ),
        "alternate",
        Some(&format!("This page as {}", alternate.to_uppercase())),
    ));

    // One link list for both representations: the HTML page lists it too
    // (OGC API - EDR `/req/html/content` A).
    let links: Vec<_> = nav
        .iter()
        .map(|link| {
            let media_type = if link.rel == "alternate" {
                alternate_type
            } else {
                media_type
            };
            json!({
                "href": link.href, "rel": link.rel, "title": link.title,
                "type": media_type
            })
        })
        .collect();
    let response = match request.wanted {
        Wanted::Json => {
            let collections: Vec<_> = result.page.iter().map(|&i| &entries[i].metadata).collect();
            Json(json!({
                "collections": collections, "numberMatched": result.number_matched,
                "numberReturned": collections.len(), "links": links
            }))
            .into_response()
        }
        Wanted::Html => {
            let metadata: Vec<_> = result
                .page
                .iter()
                .map(|&i| workbench::CollectionView {
                    metadata: &entries[i].metadata,
                    credits: workbench::Credits::of(entries[i].config),
                })
                .collect();
            Html(workbench::collections_html(
                surface,
                &query,
                &search,
                result.number_matched,
                &metadata,
                &nav,
                &Value::Array(links),
            ))
            .into_response()
        }
    };
    with_vary(response)
}

/// The 400 of an HTML catalog search whose parameters failed: the catalog
/// form holding what the request gave, the field at fault marked (#1132).
fn rejected_search(surface: workbench::Surface<'_>, rejected: RejectedSearch) -> Response {
    let message = rejected.error.to_string();
    let html = workbench::rejected_collections_html(
        surface,
        &rejected.pairs,
        rejected.error.parameter(),
        &message,
    );
    let mut response = (StatusCode::BAD_REQUEST, Html(html)).into_response();
    response
        .extensions_mut()
        .insert(ds_core::error::ErrorReason(format!(
            "BadRequest: {message}"
        )));
    with_vary(response)
}

/// Assemble shared collection fields and representation/license links. Explicit
/// API fields override defaults (EDR instances have their own id/title). The
/// caller supplies the self link and API-specific access links, plus fields such
/// as extent, crs, data_queries or styles. All callers pass a JSON object.
///
/// The collection's WIS2 topics become its `themes`, and each WCMP2 record
/// describing it a `describedby` link into `discovery`'s catalogue (#1356).
/// Its data provider is `attribution` with `attributionMediaType` (#325).
pub fn collection_metadata(
    config: &CollectionConfig,
    discovery: &Discovery,
    fields: Value,
    mut links: Vec<Value>,
) -> Value {
    if let Some(href) = links
        .iter()
        .find(|l| l["rel"] == "self")
        .and_then(|l| l["href"].as_str())
        .map(str::to_owned)
    {
        links.push(
            json!({"href": format!("{href}?f=html"), "rel": "alternate", "type": "text/html", "title": "This collection as HTML"}),
        );
    }
    if let Some(license) = &config.license {
        // Every link carries a `type` (EDR 1.2 `/req/core/rc-collection-info-
        // links` B): `text/html` unless the operator says what the URL serves.
        if let Some((title, url)) = license.card_link() {
            links.push(
                json!({"href": url, "rel": "license", "type": license.link_type(), "title": title}),
            );
        }
    }
    for record in discovery.records(config).iter() {
        links.push(json!({
            "href": discovery.catalogue().record_url(record),
            "rel": "describedby",
            "type": "application/geo+json",
            "title": format!("{RECORD_LINK_TITLE}{record}")
        }));
    }
    let mut metadata = json!({
        "id": config.id, "title": config.title, "description": config.description,
        "links": links
    });
    if !config.keywords.is_empty() {
        metadata["keywords"] = json!(config.keywords);
    }
    if let Some(attribution) = &config.attribution {
        let (text, media_type) = attribution.markup();
        metadata["attribution"] = json!(text);
        metadata["attributionMediaType"] = json!(media_type);
    }
    let themes = ds_core::discovery::themes(&ds_core::discovery::topics(config));
    if !themes.is_empty() {
        metadata["themes"] = serde_json::to_value(themes).expect("themes serialize to JSON");
    }
    if let (Some(target), Value::Object(fields)) = (metadata.as_object_mut(), fields) {
        target.extend(fields);
    }
    metadata
}

/// The title of a `describedby` link to a WCMP2 record, before the record id.
pub const RECORD_LINK_TITLE: &str = "WIS2 discovery metadata (WCMP2): ";

/// The concept ids of a collection description's `themes`, which `q` and
/// `query` search: what the description advertises, nothing else.
pub fn theme_ids(metadata: &Value) -> Vec<&str> {
    metadata["themes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|theme| theme["concepts"].as_array())
        .flatten()
        .filter_map(|concept| concept["id"].as_str())
        .collect()
}

/// Collection member listing the parameters a multi-parameter raster renders:
/// the valid `parameter-name` values of the Maps and Tiles render routes
/// (#279). Neither standard has a parameter concept, so the member and its
/// entries are EDR's, which the selector already borrows: the same data
/// described the same way on every surface.
pub const PARAMETER_NAMES: &str = "parameter_names";

/// The [`PARAMETER_NAMES`] object of a multi-parameter raster, or `None` when
/// `info.parameters` is empty: a single-parameter collection, whose renders
/// ignore `parameter-name`.
///
/// Entries are EDR `Parameter` objects keyed by name, in name order so equal
/// snapshots serialize to equal bytes (ETags, #499). A parameter on its own
/// time axis (`MapEngine::parameter_times`, #819) adds its `extent.temporal`
/// in the collection extent's Common shape; the collection's is the union.
///
/// The collection's RGB composites (`MapEngine::composites`, #819) are
/// `parameter-name` values too. Their entries have no unit, since a
/// composite has no numeric values, and a `description` naming what each
/// channel reads; their `extent.temporal` is the scans every band has.
pub fn parameter_names(
    info: &RasterInfo,
    composites: &[CompositeDef],
    parameter_times: impl Fn(&str) -> Option<Arc<[DateTime<Utc>]>>,
) -> Option<Value> {
    if info.parameters.is_empty() {
        return None;
    }
    let label = |name: &'_ str, title: &'_ str| -> String {
        if title.trim().is_empty() {
            name.to_string()
        } else {
            title.to_string()
        }
    };
    let extent = |name: &str| {
        parameter_times(name)
            .and_then(|times| ds_core::ogc_extent::build_extent(None, None, "", None, &times, None))
            .map(|extent| serde_json::to_value(extent).expect("Extent serializes to JSON"))
    };
    let mut entries: Vec<(String, Value)> = Vec::new();
    for p in &info.parameters {
        let mut entry = json!({
            "type": "Parameter",
            "observedProperty": {"label": {"en": label(&p.name, &p.title)}}
        });
        if let Some(unit) = unit_json(&p.unit) {
            entry["unit"] = unit;
        }
        if let Some(extent) = extent(&p.name) {
            entry["extent"] = extent;
        }
        entries.push((p.name.clone(), entry));
    }
    for c in composites {
        let channels: Vec<String> = ["red", "green", "blue"]
            .iter()
            .zip(&c.channels)
            .map(|(name, channel)| {
                let bands: Vec<&str> = channel.parameters().collect();
                format!("{name} {}", bands.join(" - "))
            })
            .collect();
        let mut entry = json!({
            "type": "Parameter",
            "description": format!("RGB composite: {}", channels.join(", ")),
            "observedProperty": {"label": {"en": label(&c.name, &c.title)}}
        });
        if let Some(extent) = extent(&c.name) {
            entry["extent"] = extent;
        }
        entries.push((c.name.clone(), entry));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Some(Value::Object(entries.into_iter().collect()))
}

/// The `alternate` link of a JSON landing page at `href` to its HTML form,
/// as [`collection_metadata`] adds to a collection's JSON (#307).
pub fn html_landing_link(href: &str) -> Value {
    json!({"href": format!("{href}?f=html"), "rel": "alternate", "type": "text/html", "title": "This document as HTML"})
}

/// The EDR `unit` object of a parameter served in `unit`, or `None` when
/// the engine knows no unit: one rule for EDR's `parameter_names` and
/// CoverageJSON and the Maps/Tiles [`parameter_names`]. A unit QUDT has an
/// entry for carries its QUDT identifier and `qudt:symbol` (Metocean
/// Requirement 7E, a custom `type` EDR 1.2 `/req/edr/rc-parameters` G
/// allows). Any other keeps the engine's string: typed
/// `https://www.opengis.net/def/uom/UCUM/` when it is UCUM (`deg/km`, `1`),
/// else a plain-string symbol with no scheme (`dBZ`, `gpm`, BUFR code
/// tables), since G reserves the UCUM type for UCUM. Valid in both EDR 1.1
/// and CoverageJSON, whose `symbol` is a string or a `{value, type}` object.
pub fn unit_json(unit: &str) -> Option<Value> {
    let unit = unit.trim();
    if unit.is_empty() {
        return None;
    }
    let symbol = match ds_core::units::qudt_unit(unit) {
        Some(q) => json!({"value": q.symbol, "type": q.uri()}),
        None if ds_core::units::is_ucum(unit) => {
            json!({"value": unit, "type": ds_core::units::UCUM_TYPE})
        }
        None => Value::String(unit.into()),
    };
    Some(json!({"label": {"en": unit}, "symbol": symbol}))
}

/// The `parameter-name` query parameter of the Maps and Tiles render routes,
/// one definition so the blocks of the shared root declare one component.
pub fn parameter_name_parameter() -> Value {
    json!({
        "name": "parameter-name", "in": "query", "required": false,
        "schema": {"type": "string"},
        "description": "Parameter of a multi-parameter collection to render: one of the keys of the collection's `parameter_names`; an unknown name returns 400. Without it, the style's parameter or else the collection's default is rendered. An RGB composite listed there renders with the `default` style only. A collection that advertises no `parameter_names` has one parameter and ignores this."
    })
}

/// The `quality` query parameter of the Maps and Tiles image routes, a
/// MeteoCore extension; one definition so the blocks of the shared root
/// declare one component. `jpeg_default` is `ds_render::DEFAULT_JPEG_QUALITY`
/// (api-common does not depend on ds-render).
pub fn quality_parameter(jpeg_default: u8) -> Value {
    json!({
        "name": "quality", "in": "query", "required": false,
        "schema": {"type": "integer", "minimum": 1, "maximum": 100},
        "description": format!("Encoder quality for `image/webp` and `image/jpeg`, an integer from 1 to 100 (MeteoCore extension). For WebP, 1–99 is lossy encoding at that quality and 100 is lossless; without it WebP uses the collection's default quality when the server configures one, else lossless. JPEG defaults to {jpeg_default}. Not accepted with `image/png`: 400.")
    })
}

/// The names of the OGC API - Maps Background parameters, in the order the
/// image routes list them ([`background_parameters`]).
pub const BACKGROUND_PARAMETERS: [&str; 4] =
    ["bgcolor", "transparent", "void-color", "void-transparent"];

/// The OGC API - Maps Background parameters of the Maps and Tiles image
/// routes, keyed by name ([`BACKGROUND_PARAMETERS`]). Each is the
/// standard's OpenAPI fragment (OGC 20-058 `/req/background/*-definition`
/// A) verbatim, its description followed by this server's rules. The colour
/// defaults are quoted strings, as in the published schemas
/// (`schemas.opengis.net/ogcapi/maps/part1/1.0`): an unquoted YAML
/// `0xFFFFFF` is a number. One definition so the blocks of the shared root
/// declare one component per name. `ds_render::parse_background` reads them
/// (#894).
pub fn background_parameters() -> serde_json::Map<String, Value> {
    const FORMS: &str = "This server takes `0xRRGGBB` or `#RRGGBB` (`%23RRGGBB` in a URL), hexadecimal digits of either case, or one of the 148 named colours of CSS Color Module Level 4, in any case; anything else is a 400.";
    const BOOLEAN: &str = "`true` or `false`, in any case; anything else is a 400.";
    let parameter = |name: &str, description: String, schema: Value| {
        json!({
            "name": name,
            "in": "query",
            "description": description,
            "required": false,
            "style": "form",
            "explode": false,
            "schema": schema
        })
    };
    let color = json!({"type": "string", "default": "0xFFFFFF"});
    let boolean = json!({"type": "boolean", "default": true});
    [
        parameter(
            "bgcolor",
            format!(
                "Hexadecimal red-green-blue color value (0-255) or case-insensitive W3C web color name for the\nbackground color (default=0xFFFFFF). For a six digit hexadecimal value, the first and second\ndigits specify the intensity of red. The third and fourth digits specify the intensity of\ngreen. The fifth and sixth digits specify the intensity of blue.\n\n{FORMS} An opaque map, with `transparent=false` or in `image/jpeg`, which has no alpha, is composited onto this colour: areas with no data take it, and semi-transparent colours blend onto it. A transparent map gives its areas with no data this colour at opacity 0 when `bgcolor` is given, and leaves them as rendered, fully transparent, otherwise."
            ),
            color.clone(),
        ),
        parameter(
            "transparent",
            format!(
                "(defaults to `true` without a `bgcolor` specified, but to `false` when a `bgcolor` is used).\n\n{BOOLEAN} `true` keeps the map's alpha: areas with no data are fully transparent. `false` composites the map onto `bgcolor`. An `image/jpeg` map, which has no alpha, is always opaque."
            ),
            boolean.clone(),
        ),
        parameter(
            "void-color",
            format!(
                "Hexadecimal red-green-blue color value (0-255) or case-insensitive W3C web color name for the\ncolor of parts of the map outside of the valid CRS / projection areas (default=0xFFFFFF). For a six digit hexadecimal value, the first and second\ndigits specify the intensity of red. The third and fourth digits specify the intensity of\ngreen. The fifth and sixth digits specify the intensity of blue.\n\n{FORMS} Those parts are the rows of a CRS84 or EPSG:4326 map past a pole, and the parts of an EPSG:3067 or EPSG:3035 map past its projection's valid area; Web Mercator maps and map tiles have none. They are painted as areas with no data are, in this colour and as `void-transparent` says. Without it, the `bgcolor`, specified or default, is used."
            ),
            color,
        ),
        parameter(
            "void-transparent",
            format!(
                "(defaults to the same value, specified or default, as `transparent`).\n\n{BOOLEAN} Whether the parts of the map outside the valid area of its CRS, those `void-color` describes, are transparent, as `transparent` says of areas with no data."
            ),
            boolean,
        ),
    ]
    .into_iter()
    .zip(BACKGROUND_PARAMETERS)
    .map(|(parameter, name)| (name.to_owned(), parameter))
    .collect()
}

/// The `legend` schema of the Maps and Tiles legend routes: a parameter
/// style's palette legend (`ds_render::legend_json`), or an RGB composite's
/// channel list (`ds_render::composite_legend_json`, #819). One definition
/// so the blocks of the shared root declare one identical component.
pub fn legend_schema() -> Value {
    // A contour style's lines (#1378), as `ds_render::ContourStyle::legend_json`
    // writes them.
    let contour = json!({
        "type": "object",
        "description": "Contour lines the style draws",
        "required": ["interval", "base", "color", "width", "fill", "description"],
        "properties": {
            "interval": {"type": "number", "description": "Spacing between lines, in the parameter's unit"},
            "base": {"type": "number", "description": "A value a line passes through"},
            "color": {"type": "string", "description": "#RRGGBB, or #RRGGBBAA when not fully opaque"},
            "width": {"type": "number", "description": "Line width in output pixels"},
            "fill": {"type": "boolean", "description": "Whether the lines are drawn over the style's colour fill, whose stops the legend then lists"},
            "description": {"type": "string", "description": "What the lines mark, e.g. `every 4 hPa`"}
        }
    });
    json!({
        "oneOf": [
            {
                "type": "object",
                "description": "Palette legend of a parameter style",
                "required": ["style", "title", "min", "max", "interpolation", "stops"],
                "properties": {
                    "style": {"type": "string", "description": "Style identifier"},
                    "title": {"type": "string", "description": "Human-readable style title"},
                    "parameter": {"type": "string", "description": "Data parameter the style renders. Omitted when unknown."},
                    "unit": {"type": "string", "description": "Unit of the rendered values. Omitted when unknown."},
                    "min": {"type": "number", "description": "Low end of the value range the colours span"},
                    "max": {"type": "number", "description": "High end of the value range the colours span"},
                    "interpolation": {"type": "string", "enum": ["linear", "step"],
                                      "description": "How colours are produced between stops"},
                    "nodataColor": {"type": "string", "description": "Colour for no-data pixels, when the palette defines one."},
                    "contour": contour,
                    "stops": {
                        "type": "array",
                        "description": "Palette colour stops, ascending by value",
                        "items": {
                            "type": "object",
                            "required": ["value", "color"],
                            "properties": {
                                "value": {"type": "number"},
                                "color": {"type": "string", "description": "#RRGGBB, or #RRGGBBAA when not fully opaque"}
                            }
                        }
                    }
                }
            },
            {
                "type": "object",
                "description": "Channel list of an RGB composite, which has no colour bar",
                "required": ["style", "parameter", "title", "channels"],
                "properties": {
                    "style": {"type": "string", "description": "Style identifier, always `default`"},
                    "parameter": {"type": "string", "description": "The composite's `parameter-name`"},
                    "title": {"type": "string", "description": "Human-readable composite title"},
                    "channels": {
                        "type": "array",
                        "description": "Red, green and blue, in that order",
                        "minItems": 3,
                        "maxItems": 3,
                        "items": {
                            "type": "object",
                            "required": ["channel", "label", "parameters", "min", "max", "gamma"],
                            "properties": {
                                "channel": {"type": "string", "enum": ["red", "green", "blue"]},
                                "label": {"type": "string", "description": "What the channel reads: a parameter, or `a - b` for a difference"},
                                "parameters": {"type": "array", "minItems": 1, "maxItems": 2, "items": {"type": "string"},
                                               "description": "The parameters read; two for a difference, first minus second"},
                                "min": {"type": "number", "description": "Value that gives intensity 0"},
                                "max": {"type": "number", "description": "Value that gives full intensity; below `min` inverts the channel"},
                                "gamma": {"type": "number", "description": "Intensity is ((v - min) / (max - min)) ^ (1 / gamma), clamped to 0..1"},
                                "unit": {"type": "string", "description": "Unit of min and max, when every parameter read shares a known one"}
                            }
                        }
                    }
                }
            },
            {
                "type": "object",
                "description": "Contour lines alone, which have no colour bar",
                "required": ["style", "title", "contour"],
                "not": {"required": ["stops"]},
                "properties": {
                    "style": {"type": "string", "description": "Style identifier"},
                    "title": {"type": "string", "description": "Human-readable style title"},
                    "parameter": {"type": "string", "description": "Data parameter the style renders. Omitted when unknown."},
                    "unit": {"type": "string", "description": "Unit of the interval. Omitted when unknown."},
                    "contour": contour
                }
            }
        ]
    })
}

/// OpenAPI descriptions draw names from the same inventory used by validation.
/// Pure bounds/defaults come from ds-core, not copies in each API crate.
pub fn collection_parameters() -> Value {
    Value::Array(CollectionParameter::ALL.iter().map(|p| {
        let (schema, description): (Value, String) = match p {
            CollectionParameter::Bbox => (json!({"type": "array", "minItems": 4, "maxItems": 6, "items": {"type": "number"}}),
                "Filter collections by horizontal CRS84 extent intersection. Four or six comma-separated numbers; vertical bounds are ignored.".into()),
            CollectionParameter::BboxCrs => (json!({"type": "string", "default": "http://www.opengis.net/def/crs/OGC/1.3/CRS84"}),
                "CRS of bbox. Only CRS84 is supported.".into()),
            CollectionParameter::Datetime => (json!({"type": "string"}),
                "Filter by temporal extent overlap with an RFC 3339 instant or interval (start/end, ../end, start/..; the double dots may be left out: /end, start/). Unknown extents remain eligible.".into()),
            CollectionParameter::Q => (json!({"type": "array", "minItems": 1, "items": {"type": "string"}}),
                format!("Case-insensitive text search over title, description, keywords and theme concept ids (WIS2 topics such as weather/prediction, where / separates words, so a topic also finds the collections classified below it). Comma-separated terms are OR; phrases match whole words with normalized whitespace within one property. At most {MAX_SEARCH_TERMS} terms; more return 400.")),
            CollectionParameter::Query => (json!({"type": "array", "minItems": 1, "items": {"type": "string"}}),
                format!("Text search with comma-separated OR alternatives. Within each alternative, + requires and - excludes the following term or phrase; required terms may match different properties. Phrases match within one property with normalized whitespace. Operators only apply at the start or after whitespace; internal signs are literal. Encode + as %2B. Empty alternatives or operators without an attached term return 400, and so do more than {MAX_SEARCH_TERMS} terms and phrases over all alternatives. Combined with q and other filters using AND.")),
            // OGC API - Common - Part 4 `sortby`, schema verbatim from the
            // pinned bundle (schemas/ogcapi-common-4.bundled.json).
            CollectionParameter::Sortby => (json!({"type": "array", "minItems": 1, "items": {"type": "string", "pattern": "[+|-]?[A-Za-z_].*", "example": "title"}}),
                "Sort the collections by `title` or `id`: comma-separated property names, each ascending unless prefixed with `-` (an unescaped `+` decodes as a space, which is also ascending). Titles compare case-insensitively; ties are ordered by id. Any other property returns 400. Without sortby, JSON lists collections by id and an HTML page by title.".into()),
            CollectionParameter::Limit => (json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT}),
                format!("Maximum collections per page. Values above the maximum are clamped. The default is for JSON; an HTML page without limit shows {}.", workbench::HTML_PAGE_SIZE)),
            CollectionParameter::Offset => (json!({"type": "integer", "minimum": 0, "default": 0}),
                "Number of matching collections to skip (offset pagination extension).".into()),
            CollectionParameter::Format => (json!({"type": "string", "enum": ["json", "html"]}),
                "Output representation; overrides Accept. Without f, Accept is used, defaulting to JSON.".into()),
        };
        let mut definition = json!({"name": p.name(), "in": "query", "required": false, "schema": schema, "description": description});
        if matches!(p, CollectionParameter::Bbox | CollectionParameter::Q | CollectionParameter::Query | CollectionParameter::Sortby) {
            definition["style"] = json!("form");
            definition["explode"] = json!(false);
        }
        definition
    }).collect())
}

/// The external base URL of a request (#12, #1403):
/// [`ds_core::proxy::resolve_base_url`] over **every** line of each
/// forwarding header. Every HTTP caller goes through here: which line counts
/// differs by header, and a caller passing only the first (`headers.get`)
/// would let a client's own `Forwarded` line, sent before the proxy's,
/// decide the links. A line that is not text is passed as `""`, an invalid
/// value.
pub fn request_base_url(
    fallback: &str,
    trust: ds_core::proxy::TrustedProxyHeaders,
    headers: &axum::http::HeaderMap,
) -> String {
    ds_core::proxy::resolve_base_url(fallback, trust, |name| {
        headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap_or(""))
            .collect()
    })
}

/// Give an OpenAPI document a `servers` member when the request's base URL
/// has a path (#1403): a stripped `X-Forwarded-Prefix` or a `base_url` path,
/// which its path keys continue. Without the member the server defaults to
/// `/`, resolved against the document's own URL to the origin's root, which
/// drops that path. A base without one leaves the document alone: `/` is then
/// right, and resolves against the address the client actually used, where
/// the static base can be an unreachable bind address (`http://0.0.0.0:8000`).
pub fn set_openapi_servers(document: &mut Value, base: &str) {
    if !ds_core::proxy::path_of(base).is_empty() {
        document["servers"] = json!([{"url": base}]);
    }
}

/// Shared collection operation, including representations and validation errors.
pub fn collection_operation() -> Value {
    json!({
        "summary": "List collections",
        "operationId": "getCollections",
        "tags": [openapi_tags::DISCOVERY],
        "description": "Search and page the collections exposed by this API. Unsupported or duplicate query parameters return 400. Supports a subset of OGC API Common Part 4 draft 25-046 (2026-09-17); full Searchable Collections conformance is not claimed.",
        "parameters": collection_parameters(),
        "responses": {
            "200": {
                "description": "Matching collections and representation/pagination links",
                "content": {
                    "application/json": {"schema": {"type": "object", "required": ["collections", "links", "numberMatched", "numberReturned"], "properties": {
                        "collections": {"type": "array", "items": {"type": "object"}},
                        "links": {"type": "array", "items": {"type": "object"}},
                        "numberMatched": {"type": "integer", "minimum": 0},
                        "numberReturned": {"type": "integer", "minimum": 0}
                    }}},
                    "text/html": {"schema": {"type": "string"}}
                }
            },
            "400": bad_request_response("Unsupported, duplicate or invalid collection query parameter. An HTML request gets the catalog form again, with the field at fault marked.")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ds_core::error::ErrorReason;
    use ds_core::map_engine::ParameterInfo;
    use ds_core::proxy::TrustedProxyHeaders;

    fn lines(pairs: &[(&'static str, &'static str)]) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    /// The resolver sees every line (#1403): `Forwarded`'s last element
    /// across lines is the proxy's, and a prefix on two lines is none.
    #[test]
    fn request_base_url_passes_every_header_line() {
        let fallback = "http://127.0.0.1:8000";
        let forwarded = lines(&[
            ("forwarded", "host=evil.example.com;proto=https"),
            ("forwarded", "host=gw.example.org;proto=https"),
        ]);
        assert_eq!(
            request_base_url(fallback, TrustedProxyHeaders::Any, &forwarded),
            "https://gw.example.org"
        );
        let prefixes = lines(&[
            ("x-forwarded-host", "gw.example.org"),
            ("x-forwarded-prefix", "/local"),
            ("x-forwarded-prefix", "/open"),
        ]);
        assert_eq!(
            request_base_url(fallback, TrustedProxyHeaders::Any, &prefixes),
            "http://gw.example.org"
        );
        let prefix = lines(&[
            ("x-forwarded-host", "gw.example.org"),
            ("x-forwarded-prefix", "/open"),
        ]);
        assert_eq!(
            request_base_url(fallback, TrustedProxyHeaders::Any, &prefix),
            "http://gw.example.org/open"
        );
        assert_eq!(
            request_base_url(fallback, TrustedProxyHeaders::Off, &prefix),
            fallback
        );
        // A line that is not text is a line, and an invalid one.
        let mut binary = prefix.clone();
        binary.append(
            "x-forwarded-prefix",
            HeaderValue::from_bytes(b"/\xff").unwrap(),
        );
        assert_eq!(
            request_base_url(fallback, TrustedProxyHeaders::Any, &binary),
            "http://gw.example.org"
        );
    }

    #[test]
    fn openapi_servers_only_for_a_base_with_a_path() {
        let mut document = json!({"openapi": "3.0.3"});
        set_openapi_servers(&mut document, "http://0.0.0.0:8000");
        assert!(document.get("servers").is_none());
        set_openapi_servers(&mut document, "https://gw.example.org/open");
        assert_eq!(
            document["servers"],
            json!([{"url": "https://gw.example.org/open"}])
        );
    }

    fn raster(parameters: &[(&str, &str, &str)]) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: None,
            times: vec![],
            parameter: "t".into(),
            unit: "K".into(),
            parameters: parameters
                .iter()
                .map(|&(name, title, unit)| ParameterInfo {
                    name: name.into(),
                    title: title.into(),
                    unit: unit.into(),
                })
                .collect(),
            vertical: None,
            grid_size: None,
            layer_subtitle: None,
            reference_times: vec![],
            native_grid: None,
        }
    }

    /// Every link of a collection document carries `rel` and `type` (EDR 1.2
    /// `/req/core/rc-collection-info-links` B), the license link included:
    /// `text/html` unless the license configures the `type` of its `url`.
    #[test]
    fn license_link_carries_a_type() {
        let links = |license: Value| {
            let config: CollectionConfig = serde_json::from_value(
                json!({"id": "c", "title": "C", "description": "", "license": license}),
            )
            .unwrap();
            let self_link =
                json!({"href": "https://x/c", "rel": "self", "type": "application/json"});
            collection_metadata(&config, &Discovery::default(), json!({}), vec![self_link])["links"]
                .clone()
        };
        let license = |links: &Value| {
            let links = links.as_array().unwrap();
            for link in links {
                assert!(
                    link["rel"].is_string() && link["type"].is_string(),
                    "{link}"
                );
            }
            links
                .iter()
                .find(|l| l["rel"] == "license")
                .unwrap()
                .clone()
        };
        let spdx = license(&links(json!({"title": "CC-BY-4.0"})));
        assert_eq!(spdx["href"], "https://spdx.org/licenses/CC-BY-4.0.html");
        assert_eq!(spdx["type"], "text/html");
        let page = license(&links(json!({"title": "Terms", "url": "https://x/terms"})));
        assert_eq!(page["type"], "text/html");
        let pdf = license(&links(
            json!({"title": "Terms", "url": "https://x/terms.pdf", "type": "application/pdf"}),
        ));
        assert_eq!(pdf["href"], "https://x/terms.pdf");
        assert_eq!(pdf["type"], "application/pdf");
    }

    /// The data provider (#325) is Common Part 2's `attribution`, typed as
    /// HTML when it links to the provider's page and plain text otherwise;
    /// a collection without one, licensed or not, has neither member.
    #[test]
    fn a_data_provider_is_the_attribution_member() {
        let metadata = |attribution: Value| {
            let config = serde_json::from_value(json!({
                "id": "c", "title": "C", "description": "",
                "license": {"title": "CC-BY-4.0"}, "attribution": attribution
            }))
            .unwrap();
            collection_metadata(&config, &Discovery::default(), json!({}), vec![])
        };
        let linked = metadata(json!({"title": "Met & Co", "url": "https://met.example/"}));
        assert_eq!(
            linked["attribution"],
            "<a href=\"https://met.example/\">Met &amp; Co</a>"
        );
        assert_eq!(linked["attributionMediaType"], "text/html");
        let plain = metadata(json!({"title": "Met & Co"}));
        assert_eq!(plain["attribution"], "Met & Co");
        assert_eq!(plain["attributionMediaType"], "text/plain");
        let none = metadata(Value::Null);
        assert!(none.get("attribution").is_none() && none.get("attributionMediaType").is_none());
        assert_eq!(none["links"], linked["links"]);
    }

    /// A collection's WIS2 topic is one `themes` concept (#1356), and its
    /// WCMP2 record a typed `describedby` link into the catalogue; a
    /// collection with neither has no `themes` member.
    #[test]
    fn discovery_is_described_as_themes_and_a_record_link() {
        let config: CollectionConfig = serde_json::from_value(json!({
            "id": "nwp", "title": "NWP", "description": "",
            "discovery": {
                "wis2_topic": "weather/prediction/forecast/medium-range/deterministic/global",
                "wcmp2_record": "urn:wmo:md:int-ecmwf:aifs:oper:forecast"
            }
        }))
        .unwrap();
        let metadata = collection_metadata(&config, &Discovery::default(), json!({}), vec![]);
        assert_eq!(
            metadata["themes"],
            json!([{
                "scheme": "https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline",
                "concepts": [{
                    "id": "weather/prediction/forecast/medium-range/deterministic/global",
                    "title": "A prediction system that covers the entire globe",
                    "url": "https://codes.wmo.int/wis/topic-hierarchy/earth-system-discipline/weather/prediction/forecast/medium-range/deterministic/global"
                }]
            }])
        );
        assert_eq!(
            metadata["links"],
            json!([{
                "rel": "describedby", "type": "application/geo+json",
                "title": "WIS2 discovery metadata (WCMP2): urn:wmo:md:int-ecmwf:aifs:oper:forecast",
                "href": "https://wis2-gdc.weather.gc.ca/collections/wis2-discovery-metadata/items/urn:wmo:md:int-ecmwf:aifs:oper:forecast"
            }])
        );
        assert!(metadata.get("keywords").is_none());

        let plain: CollectionConfig =
            serde_json::from_value(json!({"id": "c", "title": "C", "description": ""})).unwrap();
        let metadata = collection_metadata(&plain, &Discovery::default(), json!({}), vec![]);
        assert!(metadata.get("themes").is_none());
        assert_eq!(metadata["links"], json!([]));
    }

    #[test]
    fn single_parameter_rasters_list_no_parameter_names() {
        assert_eq!(parameter_names(&raster(&[]), &[], |_| None), None);
    }

    #[test]
    fn parameter_names_label_untitled_parameters_by_name_and_omit_blank_units() {
        let names = parameter_names(
            &raster(&[("t", "Temperature", " K "), ("x", " ", " ")]),
            &[],
            |_| None,
        )
        .unwrap();
        assert_eq!(names["t"]["observedProperty"]["label"]["en"], "Temperature");
        assert_eq!(names["t"]["unit"]["symbol"]["value"], "K");
        assert_eq!(names["x"]["observedProperty"]["label"]["en"], "x");
        assert!(names["x"].get("unit").is_none());
    }

    /// The Maps/Tiles units follow EDR's rule (#948): QUDT where QUDT has
    /// the unit, UCUM-typed only for UCUM, else a plain string. `gpm` and
    /// `dBZ` are no UCUM codes, so they are never typed as one.
    #[test]
    fn parameter_names_type_units_as_edr_does() {
        let names = parameter_names(
            &raster(&[
                ("z", "Geopotential", "m2 s-2"),
                ("gh", "Geopotential height", "gpm"),
                ("t", "Temperature", "°C"),
                ("lapse", "Lapse rate", "deg/km"),
                ("dbz", "Reflectivity", "dBZ"),
            ]),
            &[],
            |_| None,
        )
        .unwrap();
        assert_eq!(
            names["z"]["unit"],
            json!({"label": {"en": "m2 s-2"}, "symbol": {"value": "m²/s²",
                "type": "https://qudt.org/vocab/unit/M2-PER-SEC2"}})
        );
        assert_eq!(
            names["gh"]["unit"],
            json!({"label": {"en": "gpm"}, "symbol": "gpm"})
        );
        assert_eq!(names["dbz"]["unit"]["symbol"], "dBZ");
        assert_eq!(
            names["t"]["unit"]["symbol"]["type"],
            "https://qudt.org/vocab/unit/DEG_C"
        );
        assert_eq!(
            names["lapse"]["unit"]["symbol"],
            json!({"value": "deg/km", "type": "https://www.opengis.net/def/uom/UCUM/"})
        );
        for name in ["z", "gh", "t", "lapse", "dbz"] {
            assert_ne!(
                names[name]["unit"]["symbol"]["type"], "http://www.opengis.net/def/uom/UCUM/",
                "{name}"
            );
        }
    }

    /// RGB composites (#819) are listed with the parameters, in name order:
    /// no unit, a description of the channels and their own time axis.
    #[test]
    fn parameter_names_list_composites_without_a_unit() {
        use ds_core::map_engine::CompositeChannel;
        let channel = |parameter: &str, minus: Option<&str>| CompositeChannel {
            parameter: parameter.into(),
            minus: minus.map(String::from),
            min: 0.0,
            max: 1.0,
            gamma: 1.0,
        };
        let composite = CompositeDef {
            name: "m".into(),
            title: "Mix".into(),
            channels: [
                channel("t", Some("x")),
                channel("x", None),
                channel("t", None),
            ],
        };
        let t0: DateTime<Utc> = "2026-09-25T19:00:00Z".parse().unwrap();
        let names = parameter_names(
            &raster(&[("t", "Temperature", "K"), ("x", "X", "K")]),
            std::slice::from_ref(&composite),
            |name| (name == "m").then(|| Arc::from([t0])),
        )
        .unwrap();
        let keys: Vec<&str> = names
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["m", "t", "x"]);
        let m = &names["m"];
        assert_eq!(m["type"], "Parameter");
        assert_eq!(m["observedProperty"]["label"]["en"], "Mix");
        assert_eq!(
            m["description"],
            "RGB composite: red t - x, green x, blue t"
        );
        assert!(m.get("unit").is_none());
        assert_eq!(
            m["extent"]["temporal"]["interval"],
            json!([[t0.to_rfc3339(), t0.to_rfc3339()]])
        );
        assert!(names["t"].get("description").is_none());
    }

    /// Locks in the contract the request-logging middleware depends on:
    /// every `JsonError` → response carries an `ErrorReason` extension. EDR
    /// and Features route every handler error through this type, so dropping
    /// the `extensions_mut().insert(...)` call would silently re-empty the
    /// `error` field of their log lines (#119).
    #[test]
    fn into_response_attaches_error_reason_extension() {
        let err = JsonError::from((
            StatusCode::NOT_FOUND,
            Json(json!({"code": "NotFound", "description": "Collection 'foo' not found"})),
        ));
        let response = err.into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let reason = response
            .extensions()
            .get::<ErrorReason>()
            .expect("ErrorReason must be attached so request_logging_middleware can pick it up");
        assert_eq!(reason.0, "NotFound: Collection 'foo' not found");
    }

    /// A busy 503 says when to retry (EDR's query capacity and response
    /// budget, #1041), and so does a data source's (#1355), ten times
    /// later; a 503 that retrying cannot fix does not.
    #[test]
    fn server_busy_carries_retry_after() {
        let busy = JsonError(
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"code": "ServerBusy", "description": "retry later"})),
        )
        .into_response();
        assert_eq!(busy.headers()[header::RETRY_AFTER], "1");
        let unavailable = source_unavailable().into_response();
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unavailable.headers()[header::RETRY_AFTER], "10");
        let too_large = JsonError(
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"code": "ResponseLimit", "description": "page it"})),
        )
        .into_response();
        assert!(too_large.headers().get(header::RETRY_AFTER).is_none());
    }

    #[test]
    fn server_error_reason_is_the_redacted_body_text() {
        // Handlers log the underlying error themselves and send a generic
        // 500 body; the reason carries that same text and nothing more.
        let response = JsonError(
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"code": "ServerError", "description": "Internal server error"})),
        )
        .into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let reason = response
            .extensions()
            .get::<ErrorReason>()
            .expect("5xx must also attach ErrorReason");
        assert_eq!(reason.0, "ServerError: Internal server error");
    }

    /// The output of an extractor future that is ready at once, as
    /// [`JsonQuery`]'s is: it does no I/O.
    fn ready<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = std::task::Waker::noop();
        match future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker))
        {
            std::task::Poll::Ready(output) => output,
            std::task::Poll::Pending => panic!("the extractor did not complete"),
        }
    }

    /// A query the target type cannot hold is the JSON 400 with axum's
    /// description, not axum's plain text (#1073).
    #[test]
    fn json_query_rejection_is_the_json_400() {
        type Values = std::collections::BTreeMap<String, u32>;
        let extract = |uri: &str| {
            let (mut parts, ()) = axum::http::Request::builder()
                .uri(uri)
                .body(())
                .unwrap()
                .into_parts();
            ready(JsonQuery::<Values>::from_request_parts(&mut parts, &())).map_err(Box::new)
        };

        let Ok(JsonQuery(values)) = extract("/?width=8") else {
            panic!("a well-formed query is extracted")
        };
        assert_eq!(values["width"], 8);

        let Err(response) = extract("/?width=eight") else {
            panic!("a malformed query is rejected")
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let reason = response
            .extensions()
            .get::<ErrorReason>()
            .expect("attached");
        assert!(
            reason
                .0
                .starts_with("BadRequest: Failed to deserialize query string: "),
            "{}",
            reason.0
        );
    }

    #[test]
    fn collection_request_rejection_attaches_error_reason() {
        let response = bad_request("Unsupported collection query parameter 'x'");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let reason = response
            .extensions()
            .get::<ErrorReason>()
            .expect("attached");
        assert_eq!(
            reason.0,
            "BadRequest: Unsupported collection query parameter 'x'"
        );
    }
}
