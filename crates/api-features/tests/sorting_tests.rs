//! `sortby` on `/items` — OGC API - Features Part 8: Sorting (draft 24-030).
//!
//! The behaviour these tests exist to lock down is not "sorting works" but
//! "sorting cannot silently not work": before this, `?sortby=` returned 200
//! with untouched order, which is indistinguishable from success at the call
//! site.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use api_features::handlers::FeaturesState;
use api_features::params::{items_query_pairs, parse_sortby};
use ds_core::config::CollectionConfig;
use ds_core::error::DataServerError;
use ds_core::feature::*;
use ds_core::feature_engine::FeatureEngine;

#[path = "../../api-common/tests/support/openapi_schema.rs"]
mod openapi_schema;

// ---------------------------------------------------------------------------
// Engines: one that advertises sortables, one that does not.
// ---------------------------------------------------------------------------

fn feature(id: &str, score: Option<f64>, size: i64) -> Feature {
    let mut m = HashMap::new();
    m.insert(
        "score".to_string(),
        match score {
            Some(v) => PropertyValue::Float(v),
            None => PropertyValue::Null,
        },
    );
    m.insert("size".to_string(), PropertyValue::Integer(size));
    m.insert("bbox".into(), PropertyValue::String("source field".into()));
    m.insert(
        "filter".into(),
        PropertyValue::String("source field".into()),
    );
    m.insert(
        "awareness_type".into(),
        PropertyValue::String(
            if size == 20 {
                "other"
            } else {
                "1; Wind + rain & snow=雪#?%"
            }
            .into(),
        ),
    );
    m.insert(
        "impacts".into(),
        PropertyValue::List(vec![
            PropertyValue::String("roads".into()),
            PropertyValue::String("homes".into()),
        ]),
    );
    m.insert("producer:key &=".into(), PropertyValue::String("".into()));
    Feature {
        id: id.into(),
        geometry: Arc::new(Geometry::Point { x: 24.0, y: 60.0 }),
        properties: Arc::new(m),
        related: Vec::new(),
    }
}

struct SortableEngine {
    features: Vec<Feature>,
    filterables: FilterableProperties,
}

impl SortableEngine {
    fn new() -> Self {
        let features = vec![
            feature("mid", Some(0.5), 30),
            feature("top", Some(0.9), 10),
            feature("nul", None, 20),
            feature("low", Some(0.1), 40),
        ];
        let filterables = property_names(features.iter().map(|f| f.properties.as_ref()));
        Self {
            features,
            filterables,
        }
    }
}

impl FeatureEngine for SortableEngine {
    fn filterables(&self) -> FilterableProperties {
        self.filterables.clone()
    }

    fn sortables(&self) -> &[Sortable] {
        SORTABLES
    }

    fn get_features(&self, query: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        let mut all: Vec<Feature> = self.features.clone();
        let filters = PropertyFilters::new(&query.property_filters);
        all.retain(|f| filters.matches_feature(f));
        // Before paging — the contract sortables() opts into.
        sort_features(&mut all, &query.sortby);
        let number_matched = all.len();
        let offset = query.offset.min(number_matched);
        let end = offset.saturating_add(query.limit).min(number_matched);
        let page = all[offset..end].to_vec();
        let number_returned = page.len();
        Ok(FeaturePage {
            features: page,
            number_matched: Some(number_matched),
            number_returned,
            next_offset: (end < number_matched).then_some(end),
            next_cursor: None,
        })
    }

    fn get_feature(&self, id: &str) -> Result<Feature, DataServerError> {
        self.features
            .iter()
            .find(|f| f.id == id)
            .cloned()
            .ok_or_else(|| DataServerError::FeatureNotFound(id.into()))
    }
}

/// Advertises no sortables — the default for every engine that has not opted
/// in. Must reject `sortby` rather than ignore it.
struct PlainEngine;

impl FeatureEngine for PlainEngine {
    fn get_features(&self, _q: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
        Ok(FeaturePage {
            features: vec![],
            number_matched: Some(0),
            number_returned: 0,
            next_offset: None,
            next_cursor: None,
        })
    }
    fn get_feature(&self, id: &str) -> Result<Feature, DataServerError> {
        Err(DataServerError::FeatureNotFound(id.into()))
    }
}

fn collection(id: &str) -> CollectionConfig {
    CollectionConfig {
        id: id.to_string(),
        title: id.to_string(),
        description: String::new(),
        data_path: None,
        apis: vec!["features".to_string()],
        engine_type: "geojson".to_string(),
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

fn build_router() -> axum::Router {
    let mut engines: HashMap<String, Arc<dyn FeatureEngine>> = HashMap::new();
    engines.insert("sortable".into(), Arc::new(SortableEngine::new()));
    engines.insert("plain".into(), Arc::new(PlainEngine));
    let mut collections = HashMap::new();
    collections.insert("sortable".to_string(), collection("sortable"));
    collections.insert("plain".to_string(), collection("plain"));
    api_features::router(Arc::new(ArcSwap::from_pointee(FeaturesState {
        engines,
        collections,
        base_url: "http://test".into(),
        trust_proxy_headers: Default::default(),
        vector_tileset_ids: Default::default(),
        collection_pages: Default::default(),
        discovery: Default::default(),
    })))
}

async fn get(uri: &str) -> (StatusCode, Value) {
    let res = build_router()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn ids(v: &Value) -> Vec<String> {
    v["features"]
        .as_array()
        .expect("features array")
        .iter()
        .map(|f| f["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

const SORTABLES: &[Sortable] = &[
    Sortable::new("score", "Score", SortableType::Number),
    Sortable::new("size", "Size", SortableType::Integer),
];

#[test]
fn parses_directions() {
    for (value, expected) in [
        ("score", SortKey::ascending("score")),
        ("+score", SortKey::ascending("score")),
        ("-score", SortKey::descending("score")),
    ] {
        assert_eq!(parse_sortby(value, SORTABLES).unwrap(), [expected]);
    }
}

/// Outside Part 8's `^[+-]?[^+\-\s,][^\s,]*$`: whitespace of any kind and
/// anywhere, and a second sign. The message names the item and the form.
#[test]
fn rejects_spaces_and_second_signs() {
    for (value, item, problem) in [
        (" score", " score", "contains a space"),
        ("score ", "score ", "contains a space"),
        ("sc ore", "sc ore", "contains a space"),
        ("- score", "- score", "contains a space"),
        ("score, -size", " -size", "contains a space"),
        ("score\t", "score\t", "contains a space"),
        ("\u{a0}score", "\u{a0}score", "contains a space"),
        ("++score", "++score", "more than one sign"),
        ("+-score", "+-score", "more than one sign"),
        ("size,-+score", "-+score", "more than one sign"),
    ] {
        let err = parse_sortby(value, SORTABLES).unwrap_err().to_string();
        assert!(err.contains(&format!("'{item}'")), "{value:?}: {err}");
        assert!(err.contains(problem), "{value:?}: {err}");
        assert!(err.contains("without spaces"), "{value:?}: {err}");
    }
}

/// `sortby` keeps the `+` of the wire apart from `%20`; every other
/// parameter is decoded as a web form's.
#[test]
fn query_pairs_keep_the_plus_of_sortby_alone() {
    let decoded = |raw: &str| items_query_pairs(Some(raw));
    let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
    for (raw, value) in [
        ("sortby=+score", "+score"),
        ("sortby=%2Bscore", "+score"),
        ("sortby=%2bscore%2c-size", "+score,-size"),
        ("sortby=%20score", " score"),
        ("sort%62y=+score", "+score"),
        ("sortby", ""),
    ] {
        assert_eq!(decoded(raw), [pair("sortby", value)], "{raw}");
    }
    assert_eq!(
        decoded("name=a+b%2Bc&&sortby=+x&name=%C3%A4&q=1=2"),
        [
            pair("name", "a b+c"),
            pair("sortby", "+x"),
            pair("name", "ä"),
            pair("q", "1=2"),
        ]
    );
    assert!(items_query_pairs(None).is_empty());
    assert!(decoded("").is_empty());
}

#[tokio::test]
async fn pagination_links_keep_sub_second_datetime_precision() {
    // Truncating `.500Z` would make the next link apply a different window
    // than page 1 and return a different row set — the same
    // pagination-drops-your-query bug, at sub-second scale. Collections with
    // sub-second timestamps (the PostGIS events shape) hit this.
    let (status, body) = get(
        "/collections/sortable/items?datetime=2024-01-01T00:00:00.500Z/2024-01-01T00:00:01.500Z&limit=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let self_href = body["links"]
        .as_array()
        .expect("links")
        .iter()
        .find(|l| l["rel"] == "self")
        .expect("self link")["href"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        self_href.contains("00:00:00.500Z") && self_href.contains("00:00:01.500Z"),
        "sub-second precision must survive the round trip: {self_href}"
    );
}

#[test]
fn parses_multiple_terms_in_precedence_order() {
    assert_eq!(
        parse_sortby("-score,size", SORTABLES).unwrap(),
        vec![SortKey::descending("score"), SortKey::ascending("size")]
    );
}

#[test]
fn rejects_unknown_and_empty_terms() {
    let err = parse_sortby("nope", SORTABLES).unwrap_err().to_string();
    assert!(err.contains("nope"), "must name the bad key: {err}");
    assert!(err.contains("score"), "must list valid keys: {err}");

    assert!(parse_sortby("", SORTABLES).is_err());
    assert!(parse_sortby("score,", SORTABLES).is_err());
    assert!(parse_sortby("score,,score", SORTABLES).is_err());
    // These fit Part 8's pattern; no sortable has the name.
    for name in ["1score", "sc+ore", "score+", "sc-ore"] {
        let err = parse_sortby(name, SORTABLES).unwrap_err().to_string();
        assert!(err.contains(&format!("property '{name}'")), "{err}");
    }
}

/// Part 8's schema allows a property twice, so it is no 400: the first
/// occurrence orders the features, and a later one has nothing left to order.
#[test]
fn a_property_listed_again_changes_nothing() {
    for (value, expected) in [
        ("score,score", vec![SortKey::ascending("score")]),
        ("-score,score", vec![SortKey::descending("score")]),
        (
            "score,-size,-score",
            vec![SortKey::ascending("score"), SortKey::descending("size")],
        ),
    ] {
        assert_eq!(parse_sortby(value, SORTABLES).unwrap(), expected, "{value}");
    }
}

#[test]
fn a_collection_with_no_sortables_says_so() {
    let err = parse_sortby("score", &[]).unwrap_err().to_string();
    assert!(
        err.contains("does not support sorting"),
        "message should explain the collection can't sort, not blame the key: {err}"
    );
}

// ---------------------------------------------------------------------------
// End to end
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sorts_ascending_and_descending_with_nulls_last() {
    let (status, body) = get("/collections/sortable/items?sortby=-score").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ids(&body),
        ["top", "mid", "low", "nul"],
        "descending must not hoist the null score to the top"
    );

    let (_, body) = get("/collections/sortable/items?sortby=score").await;
    assert_eq!(ids(&body), ["low", "mid", "top", "nul"]);
}

#[tokio::test]
async fn sorting_is_applied_before_pagination() {
    // The bug this parameter exists to prevent: a page sorted after slicing
    // returns the wrong rows entirely.
    let (_, body) = get("/collections/sortable/items?sortby=-score&limit=2").await;
    assert_eq!(
        ids(&body),
        ["top", "mid"],
        "limit must cut the SORTED set, not the natural order"
    );
    assert_eq!(body["numberMatched"], 4, "numberMatched counts all matches");

    // And the second page continues the same ordering.
    let (_, body) = get("/collections/sortable/items?sortby=-score&limit=2&offset=2").await;
    assert_eq!(ids(&body), ["low", "nul"]);
}

/// Reconstructing page 2's URL by hand is not the test that matters: real
/// clients follow `rel="next"`, which is the pattern OGC recommends. A next
/// link that drops `sortby` serves page 2 in natural order while looking
/// entirely successful — the same failure this parameter exists to remove,
/// moved one hop later.
#[tokio::test]
async fn following_the_next_link_preserves_the_sort() {
    let (_, page1) = get("/collections/sortable/items?sortby=-score&limit=2").await;
    assert_eq!(ids(&page1), ["top", "mid"]);

    let next = page1["links"]
        .as_array()
        .expect("links")
        .iter()
        .find(|l| l["rel"] == "next")
        .expect("a next link on a truncated page")["href"]
        .as_str()
        .expect("href string")
        .to_string();
    assert!(
        next.contains("sortby=-score"),
        "next link must carry the sort: {next}"
    );

    // Follow it exactly as a client would, path and query verbatim.
    let path = next
        .split_once("/features")
        .map(|(_, p)| p)
        .unwrap_or(&next);
    let (status, page2) = get(path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ids(&page2),
        ["low", "nul"],
        "page 2 must continue the sorted order, not restart in natural order"
    );
}

/// bbox and datetime had the same gap; a next link that drops them serves an
/// unfiltered page 2, which is worse than sorting because the row set changes.
#[tokio::test]
async fn pagination_links_preserve_every_query_axis() {
    let (_, body) = get(
        "/collections/sortable/items?sortby=-score,size&bbox=20,50,30,70&datetime=2026-08-21T14:00:00Z&limit=1",
    )
    .await;
    let hrefs: Vec<String> = body["links"]
        .as_array()
        .expect("links")
        .iter()
        .map(|l| l["href"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(!hrefs.is_empty());
    for href in &hrefs {
        assert!(
            href.contains("sortby=-score,size"),
            "sortby missing: {href}"
        );
        assert!(href.contains("bbox=20,50,30,70"), "bbox missing: {href}");
        assert!(
            href.contains("datetime=2026-08-21T14:00:00Z"),
            "datetime missing: {href}"
        );
        // An ascending term is emitted bare, not as a `+` a form decoder on
        // the way would turn into a space.
        assert!(!href.contains("sortby=+"), "{href}");
        assert!(!href.contains(' '), "raw space in a URL: {href}");
    }
}

#[tokio::test]
async fn multi_key_sort_end_to_end() {
    let (_, body) = get("/collections/sortable/items?sortby=-score,size").await;
    assert_eq!(ids(&body), ["top", "mid", "low", "nul"]);
}

/// Every form of the ascending sign Part 8 allows, on the wire (#683).
#[tokio::test]
async fn a_plus_sorts_ascending_encoded_or_not() {
    for (sent, bare) in [
        ("+score", "score"),
        ("%2Bscore", "score"),
        ("%2bscore", "score"),
        ("-score,+size", "-score,size"),
        ("+size,-score", "size,-score"),
        ("%2Bsize%2C%2Dscore", "size,-score"),
    ] {
        let (status, body) = get(&format!("/collections/sortable/items?sortby={sent}")).await;
        assert_eq!(status, StatusCode::OK, "{sent}: {body}");
        let (_, expected) = get(&format!("/collections/sortable/items?sortby={bare}")).await;
        assert_eq!(ids(&body), ids(&expected), "{sent}");
    }
    let (_, body) = get("/collections/sortable/items?sortby=+score").await;
    assert_eq!(ids(&body), ["low", "mid", "top", "nul"]);
}

/// `/req/sorting/sortby-response` B: a value outside the schema is a 400,
/// a real space included, and the message says what is wrong (#683).
#[tokio::test]
async fn a_sortby_with_a_space_or_a_second_sign_is_a_400() {
    for (value, problem) in [
        ("score,%20-size", "contains a space"),
        ("%20score", "contains a space"),
        ("score%20", "contains a space"),
        ("+%20score", "contains a space"),
        ("-%20score", "contains a space"),
        ("sc%20ore", "contains a space"),
        ("score%09", "contains a space"),
        ("++score", "more than one sign"),
        // A form encoder's `score, -size`.
        ("score,+-size", "more than one sign"),
        ("-%2Bscore", "more than one sign"),
        ("sc+ore", "unknown sort property 'sc+ore'"),
        ("score+", "unknown sort property 'score+'"),
    ] {
        let (status, body) = get(&format!("/collections/sortable/items?sortby={value}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}: {body}");
        let description = body["description"].as_str().unwrap();
        assert!(description.contains(problem), "{value}: {description}");
    }
}

/// `next` and `prev` of a request that sent a `+` lead on in the same order.
#[tokio::test]
async fn paging_links_round_trip_a_plus() {
    let href = |page: &Value, rel: &str| {
        let links = page["links"].as_array().unwrap();
        let link = links.iter().find(|l| l["rel"] == rel).unwrap();
        let href = link["href"].as_str().unwrap();
        href.split_once("/features").unwrap().1.to_owned()
    };
    for (sent, first, second) in [
        ("+score", ["low", "mid"], ["top", "nul"]),
        ("%2Bscore,-size", ["low", "mid"], ["top", "nul"]),
        ("-score,+size", ["top", "mid"], ["low", "nul"]),
    ] {
        let url = format!("/collections/sortable/items?sortby={sent}&limit=2");
        let (_, page) = get(&url).await;
        assert_eq!(ids(&page), first, "{sent}");
        let (status, next) = get(&href(&page, "next")).await;
        assert_eq!(status, StatusCode::OK, "{sent}: {next}");
        assert_eq!(ids(&next), second, "{sent}");
        let (status, prev) = get(&href(&next, "prev")).await;
        assert_eq!(status, StatusCode::OK, "{sent}: {prev}");
        assert_eq!(ids(&prev), first, "{sent}");
        let (status, this) = get(&href(&page, "self")).await;
        assert_eq!(status, StatusCode::OK, "{sent}: {this}");
        assert_eq!(ids(&this), first, "{sent}");
    }
}

/// The HTML page of a rejected `sortby` marks the field, and its links ask
/// for the rejected value again: a space must not become a `+`, a sign.
#[tokio::test]
async fn the_html_page_of_a_rejected_space_does_not_link_to_a_plus() {
    let uri = "/collections/sortable/items?sortby=%20score&f=html";
    let res = build_router()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(html.contains("aria-errormessage=\"sortby-error\""));
    assert!(html.contains("sortby=%20score"), "{html}");
    assert!(!html.contains("sortby=+score"), "{html}");
}

/// The invalid values of Part 8's abstract test `sortby-invalid`.
#[tokio::test]
async fn the_abstract_tests_invalid_values_are_400s() {
    for value in [
        "THIS%20IS%20NOT%20A%20SORTBY%20EXPRESSION",
        "",
        "score,,score",
    ] {
        let (status, _) = get(&format!("/collections/sortable/items?sortby={value}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value:?}");
    }
}

#[tokio::test]
async fn unknown_sort_property_is_a_400_not_a_silent_pass() {
    let (status, body) = get("/collections/sortable/items?sortby=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let desc = body["description"].as_str().unwrap_or_default();
    assert!(desc.contains("bogus"), "{desc}");
    assert!(desc.contains("score"), "should list valid keys: {desc}");
}

#[tokio::test]
async fn sortby_on_a_non_sortable_collection_is_a_400() {
    let (status, body) = get("/collections/plain/items?sortby=score").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["description"]
        .as_str()
        .unwrap_or_default()
        .contains("does not support sorting"));
}

#[tokio::test]
async fn no_sortby_preserves_the_engines_natural_order() {
    let (status, body) = get("/collections/sortable/items").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ids(&body),
        ["mid", "top", "nul", "low"],
        "absent sortby must change nothing"
    );
}

// ---------------------------------------------------------------------------
// OpenAPI conformance
// ---------------------------------------------------------------------------

/// The Features API declares `.../ogcapi-features-1/1.0/conf/oas30`, which is
/// a claim that `/api` is a valid OpenAPI 3.0 document — but that document is
/// hand-built with `serde_json::json!` and nothing checked it until now. A
/// typo in any future hand-written addition fails here instead of shipping.
#[tokio::test]
async fn api_definition_validates_against_the_openapi_30_metaschema() {
    let (status, doc) = get("/api").await;
    assert_eq!(status, StatusCode::OK);
    openapi_schema::assert_valid(&doc, "Features");
}

/// The `sortby` parameter must be declared exactly as OGC 24-030 specifies.
/// A plain `type: string` would validate as OpenAPI but lose the normative
/// array/form/explode semantics that make the comma-separated form correct.
#[tokio::test]
async fn sortby_is_declared_with_the_schema_the_standard_requires() {
    let (_, doc) = get("/api").await;
    let p = &doc["components"]["parameters"]["sortby"];
    assert_eq!(p["name"], "sortby");
    assert_eq!(p["in"], "query");
    assert_eq!(p["schema"]["type"], "array");
    assert_eq!(p["schema"]["minItems"], 1);
    assert_eq!(p["schema"]["items"]["type"], "string");
    assert_eq!(p["schema"]["items"]["pattern"], r"^[+-]?[^+\-\s,][^\s,]*$");
    assert_eq!(p["style"], "form");
    assert_eq!(p["explode"], false);

    // Paths are generated per collection, so assert on EVERY items path —
    // a future path builder that adds a collection and forgets the parameter
    // fails here rather than shipping an inconsistent definition.
    let paths = doc["paths"].as_object().expect("paths object");
    let items_paths: Vec<&String> = paths.keys().filter(|k| k.ends_with("/items")).collect();
    assert!(!items_paths.is_empty(), "expected at least one items path");
    for path in items_paths {
        let params = doc["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("{path} has no parameters array"));
        assert!(
            params
                .iter()
                .any(|r| r["$ref"] == "#/components/parameters/sortby"),
            "{path} must reference the sortby parameter"
        );
    }
}

#[tokio::test]
async fn property_filters_reject_unknown_and_unsupported_parameters() {
    for name in ["typo", "filter", "filter-lang", "filter-crs", "properties"] {
        let (status, doc) = get(&format!("/collections/sortable/items?{name}=value")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        let message = doc["description"].as_str().unwrap();
        assert!(message.contains(name) && message.contains("awareness_type"));
    }
    // `crs` and `bbox-crs` are Part 2 controls: an unsupported value is a 400
    // naming the supported CRSs, never a property filter.
    for name in ["crs", "bbox-crs"] {
        let (status, doc) = get(&format!("/collections/sortable/items?{name}=value")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        let message = doc["description"].as_str().unwrap();
        assert!(
            message.contains(name) && message.contains("EPSG/0/3067"),
            "{message}"
        );
    }
    let (status, doc) = get("/collections/plain/items?name=Helsinki").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(doc["description"].as_str().unwrap().contains("none"));
    for query in ["limit=1&limit=2", "offset=-1", "limit=bad", "bbox=1&bbox=2"] {
        assert_eq!(
            get(&format!("/collections/sortable/items?{query}")).await.0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn property_filters_survive_paging_sorting_and_url_encoding() {
    let filters = [
        ("awareness_type", "1; Wind + rain & snow=雪#?%"),
        ("impacts", "roads"),
        ("impacts", "homes"),
        ("producer:key &=", ""),
    ];
    let encoded = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(filters)
        .finish();
    let (status, first) = get(&format!("/collections/sortable/items?limit=1&sortby=-score&bbox=20,50,30,70&datetime=2026-01-01T00:00:00.500Z&{encoded}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["numberMatched"], 3);
    assert_eq!(ids(&first), ["top"]);
    let link = |doc: &Value, rel: &str| -> String {
        doc["links"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["rel"] == rel)
            .unwrap()["href"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let next = link(&first, "next");
    let (_, second) = get(next.strip_prefix("http://test/features").unwrap()).await;
    assert_eq!(second["numberMatched"], 3);
    assert_eq!(ids(&second), ["mid"]);
    for rel in ["self", "prev", "next"] {
        let href = link(&second, rel);
        let pairs: Vec<_> = form_urlencoded::parse(href.split_once('?').unwrap().1.as_bytes())
            .into_owned()
            .collect();
        for (key, value) in filters {
            assert!(pairs.contains(&(key.into(), value.into())), "{href}");
        }
        assert!(pairs.contains(&("sortby".into(), "-score".into())));
        assert!(pairs.contains(&("datetime".into(), "2026-01-01T00:00:00.500Z".into())));
    }
    let prev = link(&second, "prev");
    let (_, back) = get(prev.strip_prefix("http://test/features").unwrap()).await;
    assert_eq!(ids(&back), ids(&first));
    let (_, none) = get("/collections/sortable/items?size=10&size=30").await;
    assert_eq!(
        none["numberMatched"], 0,
        "repeated predicates must not be dropped"
    );
}

/// The per-request property filter bounds answer the JSON 400 naming the
/// limit, and a request at either bound is served.
#[tokio::test]
async fn property_filter_count_and_value_length_are_bounded() {
    use api_features::params::{MAX_PROPERTY_FILTERS, MAX_PROPERTY_FILTER_BYTES};
    let repeated = |n: usize| vec!["size=10"; n].join("&");
    let (status, doc) = get(&format!(
        "/collections/sortable/items?{}",
        repeated(MAX_PROPERTY_FILTERS)
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(ids(&doc), ["top"]);
    let (status, doc) = get(&format!(
        "/collections/sortable/items?{}",
        repeated(MAX_PROPERTY_FILTERS + 1)
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(doc["code"], "BadRequest");
    let message = doc["description"].as_str().unwrap();
    assert!(
        message.contains(&format!("at most {MAX_PROPERTY_FILTERS}")),
        "{message}"
    );

    // Numeric alternatives up to the byte bound: `10` is the last one.
    let alternatives = |bytes: usize| format!("{}10", "1,".repeat((bytes - 2) / 2));
    let at_limit = alternatives(MAX_PROPERTY_FILTER_BYTES);
    assert_eq!(at_limit.len(), MAX_PROPERTY_FILTER_BYTES);
    let (status, doc) = get(&format!("/collections/sortable/items?size={at_limit}")).await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(ids(&doc), ["top"]);
    let (status, doc) = get(&format!("/collections/sortable/items?size=1,{at_limit}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = doc["description"].as_str().unwrap();
    assert!(
        message.contains(&format!("at most {MAX_PROPERTY_FILTER_BYTES} bytes")),
        "{message}"
    );
}

#[tokio::test]
async fn openapi_advertises_collection_property_filters() {
    let (_, doc) = get("/api").await;
    let params = doc["paths"]["/features/collections/sortable/items"]["get"]["parameters"]
        .as_array()
        .unwrap();
    let p = params
        .iter()
        .find(|p| p["name"] == "awareness_type")
        .unwrap();
    assert_eq!(p["in"], "query");
    assert_eq!(p["schema"]["type"], "string");
    assert!(p["description"]
        .as_str()
        .unwrap()
        .contains("comma-separated alternatives"));
    assert!(p["description"].as_str().unwrap().contains(&format!(
        "at most {} property filters",
        api_features::params::MAX_PROPERTY_FILTERS
    )));
    assert!(
        !params
            .iter()
            .any(|p| p["name"] == "bbox" || p["name"] == "filter"),
        "reserved source names must not shadow API controls"
    );
    let plain = doc["paths"]["/features/collections/plain/items"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert!(!plain.iter().any(|p| p["name"] == "awareness_type"));
}

#[tokio::test]
async fn numeric_alternatives_are_ored_before_sorting_paging_and_survive_links() {
    let (status, first) =
        get("/collections/sortable/items?size=10,30,40&score=0.5,0.9&limit=1&sortby=-score").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        first["numberMatched"], 2,
        "AND across properties, OR within each numeric predicate"
    );
    assert_eq!(ids(&first), ["top"]);
    let next = first["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["rel"] == "next")
        .unwrap()["href"]
        .as_str()
        .unwrap();
    let pairs: Vec<_> = form_urlencoded::parse(next.split_once('?').unwrap().1.as_bytes())
        .into_owned()
        .collect();
    assert!(pairs.contains(&("size".into(), "10,30,40".into())));
    assert!(pairs.contains(&("score".into(), "0.5,0.9".into())));
    let (status, second) = get(next.strip_prefix("http://test/features").unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["numberMatched"], 2);
    assert_eq!(ids(&second), ["mid"]);
    let (_, none) = get("/collections/sortable/items?size=10,30&size=20,40").await;
    assert_eq!(
        none["numberMatched"], 0,
        "repeated property names remain AND"
    );
    let (_, literal) = get("/collections/sortable/items?awareness_type=other,OTHER").await;
    assert_eq!(
        literal["numberMatched"], 0,
        "text alternatives are not enabled implicitly"
    );
}

// ---------------------------------------------------------------------------
// The Sortables resource (#683)
// ---------------------------------------------------------------------------

const SORTABLES_REL: &str = "http://www.opengis.net/def/rel/ogc/1.0/sortables";

/// Features Part 5's abstract tests for the Sortables class: every collection
/// links the resource, which answers as `application/schema+json` with a valid
/// JSON Schema of scalar properties, its `$id` the address it was read from.
#[tokio::test]
async fn every_collection_links_a_valid_sortables_schema() {
    let (_, list) = get("/collections").await;
    let listed = list["collections"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    for collection in listed {
        let id = collection["id"].as_str().unwrap();
        let (_, detail) = get(&format!("/collections/{id}")).await;
        let url = format!("http://test/features/collections/{id}/sortables");
        for description in [collection, &detail] {
            let link = description["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["rel"] == SORTABLES_REL)
                .unwrap_or_else(|| panic!("{id}: no sortables link"));
            assert_eq!(link["href"], url);
            assert_eq!(link["type"], "application/schema+json");
        }

        let request = Request::builder()
            .uri(format!("/collections/{id}/sortables"))
            .header("accept", "application/schema+json")
            .body(Body::empty())
            .unwrap();
        let response = build_router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "application/schema+json"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let schema: Value = serde_json::from_slice(&body).unwrap();
        jsonschema::draft202012::meta::validate(&schema)
            .unwrap_or_else(|e| panic!("{id}: not a JSON Schema: {e}"));
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(schema["$id"], url);
        assert_eq!(schema["type"], "object");
        // An unknown name is a 400, which `false` states.
        assert_eq!(schema["additionalProperties"], false);
        for (name, property) in schema["properties"].as_object().unwrap() {
            let value_type = property["type"].as_str().unwrap();
            assert!(!["object", "array"].contains(&value_type), "{name}");
            for direction in ["", "-", "%2B"] {
                let (status, _) =
                    get(&format!("/collections/{id}/items?sortby={direction}{name}")).await;
                assert_eq!(status, StatusCode::OK, "{direction}{name}");
            }
        }
        let expected = match id {
            "sortable" => serde_json::json!({
                "score": {"title": "Score", "type": "number"},
                "size": {"title": "Size", "type": "integer"}
            }),
            _ => serde_json::json!({}),
        };
        assert_eq!(schema["properties"], expected, "{id}");
    }
}

/// JSON Schema is the one representation, and no parameter is ignored.
#[tokio::test]
async fn sortables_turns_down_what_it_does_not_take() {
    for (path, expected) in [
        ("/collections/sortable/sortables?f=json", StatusCode::OK),
        (
            "/collections/sortable/sortables?f=html",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/collections/sortable/sortables?limit=1",
            StatusCode::BAD_REQUEST,
        ),
        ("/collections/missing/sortables", StatusCode::NOT_FOUND),
    ] {
        let (status, body) = get(path).await;
        assert_eq!(status, expected, "{path}: {body}");
        // A request that asked for HTML gets its error as a page (#1132).
        assert_eq!(body.is_object(), !path.contains("html"), "{path}");
    }
}

/// `/features` declares the Schemas and Sortables classes and Part 8's two,
/// whose requirements it meets.
#[tokio::test]
async fn conformance_declares_sortables_and_part_8() {
    let (_, doc) = get("/conformance").await;
    let classes: Vec<&str> = doc["conformsTo"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for class in ["schemas", "sortables"] {
        let uri = format!("http://www.opengis.net/spec/ogcapi-common-3/1.0/conf/{class}");
        assert!(classes.contains(&uri.as_str()), "{uri}");
    }
    for class in ["sorting", "features-sorting"] {
        let uri = format!("http://www.opengis.net/spec/ogcapi-features-8/1.0/conf/{class}");
        assert!(classes.contains(&uri.as_str()), "{uri}");
    }
}

#[tokio::test]
async fn openapi_describes_every_sortables_resource() {
    let (_, doc) = get("/api").await;
    for id in ["sortable", "plain"] {
        let operation = &doc["paths"][format!("/features/collections/{id}/sortables")]["get"];
        assert_eq!(operation["tags"][0], id);
        assert!(operation["responses"]["200"]["content"]["application/schema+json"].is_object());
    }
}
