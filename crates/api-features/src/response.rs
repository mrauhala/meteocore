use std::collections::HashMap;

use ds_core::feature::{
    Bbox, DatetimeInterval, Feature, FeaturePage, Geometry, PropertyValue, Related, RelatedTarget,
    SortDirection, SortKey,
};
use ds_core::feature_engine::FeatureEngine;
use serde_json::{json, Value};

use crate::crs::ResponseCrs;
use api_common::collection_url;
use api_common::workbench::path_segment;

/// What a feature's encoding adds to its engine's properties (#1143): the
/// engine's [`FeatureEngine::label`] as the `title` property, and its
/// [`Related`] resources as `related` links. The default adds neither.
#[derive(Clone, Copy, Default)]
pub struct Annotations<'a> {
    /// The collection's engine, which labels each feature.
    pub engine: Option<&'a dyn FeatureEngine>,
    /// The external base URL every related link is below.
    pub base: &'a str,
    /// Pages of the collections a [`RelatedTarget::Collection`] may name, as
    /// paths below `base`. A collection missing here gets no link.
    pub collection_pages: Option<&'a HashMap<String, String>>,
    /// Whether OGC API - EDR serves the feature's own collection, whose
    /// locations a [`RelatedTarget::EdrLocation`] names.
    pub edr: bool,
}

impl Annotations<'_> {
    /// The link to `related` from a feature of `collection_id`, or `None`
    /// when no API here serves it.
    fn link(&self, collection_id: &str, related: &Related) -> Option<Value> {
        let (href, media) = match &related.target {
            RelatedTarget::Collection(id) => (
                format!("{}{}", self.base, self.collection_pages?.get(id)?),
                "application/json",
            ),
            RelatedTarget::EdrLocation(id) if self.edr => (
                format!(
                    "{}/locations/{}",
                    collection_url(
                        &format!("{}{}", self.base, api_common::mounts::EDR),
                        collection_id
                    ),
                    path_segment(id)
                ),
                "application/prs.coverage+json",
            ),
            RelatedTarget::EdrLocation(_) => return None,
        };
        Some(json!({"href": href, "rel": "related", "type": media, "title": related.title}))
    }
}

fn property_value_to_json(v: &PropertyValue) -> Value {
    match v {
        PropertyValue::String(s) => Value::String(s.clone()),
        PropertyValue::Float(f) => json!(f),
        PropertyValue::Integer(i) => json!(i),
        PropertyValue::Bool(b) => json!(b),
        PropertyValue::Null => Value::Null,
        PropertyValue::List(items) => {
            Value::Array(items.iter().map(property_value_to_json).collect())
        }
        PropertyValue::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), property_value_to_json(v)))
                .collect(),
        ),
    }
}

fn coords_to_json(ring: &[[f64; 2]], crs: &ResponseCrs) -> Option<Value> {
    // Sized once: collecting an `Option` grows by doubling, up to twice what
    // the response budget counts (`response_budget::Footprint`).
    let mut positions = Vec::with_capacity(ring.len());
    for c in ring {
        let [a, b] = crs.position(c[0], c[1])?;
        positions.push(json!([a, b]));
    }
    Some(Value::Array(positions))
}

fn polygon_to_json(
    exterior: &[[f64; 2]],
    holes: &[Vec<[f64; 2]>],
    crs: &ResponseCrs,
) -> Option<Value> {
    std::iter::once(exterior)
        .chain(holes.iter().map(Vec::as_slice))
        .map(|ring| coords_to_json(ring, crs))
        .collect::<Option<Vec<_>>>()
        .map(Value::Array)
}

/// GeoJSON geometry with every vertex mapped into `crs` (Part 2). A geometry
/// with a vertex that has no finite coordinates in `crs` is `null`: JSON has
/// no infinity, and a partial geometry would be a different shape.
fn geometry_to_json(g: &Geometry, crs: &ResponseCrs) -> Value {
    let (kind, coordinates) = match g {
        Geometry::Point { x, y } => ("Point", crs.position(*x, *y).map(|[a, b]| json!([a, b]))),
        Geometry::Polygon { exterior, holes } => ("Polygon", polygon_to_json(exterior, holes, crs)),
        Geometry::MultiPolygon { polygons } => (
            "MultiPolygon",
            polygons
                .iter()
                .map(|(exterior, holes)| polygon_to_json(exterior, holes, crs))
                .collect::<Option<Vec<_>>>()
                .map(Value::Array),
        ),
        Geometry::Null => return Value::Null,
    };
    match coordinates {
        Some(coordinates) => json!({"type": kind, "coordinates": coordinates}),
        None => Value::Null,
    }
}

/// `path` with the response CRS's link query, if any.
fn with_crs(path: String, crs: &ResponseCrs) -> String {
    match crs.link_query() {
        q if q.is_empty() => path,
        q => format!("{path}?{q}"),
    }
}

/// `root` is the absolute URL of the API root serving the collection: the
/// per-API `/features` service or the shared OGC API root (#789). Geometry is
/// in `crs`, and the `self` link names it when the request did.
pub fn feature_to_geojson(
    feature: &Feature,
    collection_id: &str,
    root: &str,
    crs: &ResponseCrs,
    annotations: &Annotations<'_>,
) -> Value {
    let mut entries: Vec<(String, Value)> = feature
        .properties
        .iter()
        .map(|(k, v)| (k.clone(), property_value_to_json(v)))
        .collect();
    // The engine's label, unless the feature has a title of its own.
    if !feature.properties.contains_key("title") {
        if let Some(label) = annotations.engine.and_then(|e| e.label(feature)) {
            entries.push(("title".into(), Value::String(label)));
        }
    }
    // Sorted: serde_json's workspace-enabled `preserve_order` makes
    // insertion order the wire order, and engines build each feature's
    // property HashMap fresh per request — unsorted, byte-identical requests
    // would serialize differently and the content-derived ETag would never
    // revalidate (#499).
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let properties: serde_json::Map<String, Value> = entries.into_iter().collect();

    let mut links = vec![
        json!({
            "href": with_crs(format!("{}/items/{}", collection_url(root, collection_id), path_segment(&feature.id)), crs),
            "rel": "self",
            "type": "application/geo+json"
        }),
        json!({
            "href": collection_url(root, collection_id),
            "rel": "collection",
            "type": "application/json"
        }),
    ];
    links.extend(
        feature
            .related
            .iter()
            .filter_map(|related| annotations.link(collection_id, related)),
    );
    json!({
        "type": "Feature",
        "id": feature.id,
        "geometry": geometry_to_json(&feature.geometry, crs),
        "properties": properties,
        "links": links
    })
}

/// Rebuild the filter/sort part of the query string for pagination links.
///
/// Built from the PARSED values rather than echoed from the raw input, which
/// makes the links canonical and sidesteps re-encoding: a client that sent
/// `sortby=+score` gave us `" score"` after form decoding, and echoing that
/// back would emit a literal space into a URL.
///
/// Returns either an empty string or a fragment starting with `&`.
pub fn preserved_query(
    bbox: Option<&Bbox>,
    datetime: Option<&DatetimeInterval>,
    sortby: &[SortKey],
    property_filters: &[(String, String)],
) -> String {
    let mut q = String::new();
    if let Some(b) = bbox {
        q.push_str(&format!(
            "&bbox={},{},{},{}",
            b.west, b.south, b.east, b.north
        ));
    }
    if let Some(d) = datetime {
        // AutoSi, not Secs: truncating `.500Z` would make the next link apply
        // a DIFFERENT time window than page 1 and return a different row set
        // — the pagination-drops-your-query bug this function exists to fix,
        // reintroduced at sub-second scale. Collections with sub-second
        // timestamps (the PostGIS events shape) hit this.
        let fmt = |t: chrono::DateTime<chrono::Utc>| {
            t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
        };
        let value = match (d.start, d.end) {
            (Some(s), Some(e)) if s == e => fmt(s),
            (s, e) => format!(
                "{}/{}",
                s.map(fmt).unwrap_or_else(|| "..".into()),
                e.map(fmt).unwrap_or_else(|| "..".into())
            ),
        };
        q.push_str(&format!("&datetime={value}"));
    }
    if !sortby.is_empty() {
        let terms: Vec<String> = sortby
            .iter()
            .map(|k| match k.direction {
                // Ascending is emitted bare, never as `+`: an unencoded `+`
                // decodes back to a space on the next request.
                SortDirection::Ascending => k.property.clone(),
                SortDirection::Descending => format!("-{}", k.property),
            })
            .collect();
        q.push_str(&format!("&sortby={}", terms.join(",")));
    }
    if !property_filters.is_empty() {
        q.push('&');
        q.push_str(
            &form_urlencoded::Serializer::new(String::new())
                .extend_pairs(property_filters.iter().map(|(k, v)| (k, v)))
                .finish(),
        );
    }
    q
}

/// The filter/sort fragments (from [`preserved_query`]) a page's links
/// carry. A plain `&str` is both.
#[derive(Debug, Clone, Copy)]
pub struct PageLinks<'a> {
    /// What `self` carries: the request's own query.
    pub this: &'a str,
    /// What `next` and `prev` carry instead, when the page read another
    /// interval than the request named: an engine's default window, named so
    /// the chain stays on it (#503). `None`: the same as `self`.
    pub onward: Option<&'a str>,
}

impl<'a> From<&'a str> for PageLinks<'a> {
    fn from(this: &'a str) -> Self {
        Self { this, onward: None }
    }
}

impl<'a> From<&'a String> for PageLinks<'a> {
    fn from(this: &'a String) -> Self {
        Self::from(this.as_str())
    }
}

#[allow(clippy::too_many_arguments)] // pagination links need every query axis
pub fn feature_page_to_geojson<'a>(
    page: &FeaturePage,
    collection_id: &str,
    limit: usize,
    offset: usize,
    // The cursor this page started at, on a collection that pages by cursor
    // (#503): the `self` link repeats it, and `next` carries the page's
    // `next_cursor` in place of an offset. Such a page has no `prev`.
    cursor: Option<&str>,
    // Filter/sort fragment from `preserved_query`, carried onto every
    // pagination link. Without it, following `rel="next"` — the pattern OGC
    // recommends — silently drops the caller's filters and ordering.
    filters: impl Into<PageLinks<'a>>,
    timestamp: &str,
    root: &str,
    crs: &ResponseCrs,
    annotations: &Annotations<'_>,
) -> Value {
    let features: Vec<Value> = page
        .features
        .iter()
        .map(|f| feature_to_geojson(f, collection_id, root, crs, annotations))
        .collect();
    // The CRS rides along with the filters: a `next` page in another CRS
    // would mix coordinate systems in one result set.
    let with_crs = |filters: &str| match crs.link_query() {
        q if q.is_empty() => filters.to_owned(),
        q => format!("{filters}&{q}"),
    };
    let filters = filters.into();
    let this = with_crs(filters.this);
    let onward = filters.onward.map_or_else(|| this.clone(), with_crs);

    let items = format!("{}/items", collection_url(root, collection_id));
    let at_cursor = |cursor: &str, filters: &str| {
        let cursor: String = form_urlencoded::byte_serialize(cursor.as_bytes()).collect();
        format!("{items}?cursor={cursor}&limit={limit}{filters}")
    };
    let at_offset =
        |offset: usize, filters: &str| format!("{items}?offset={offset}&limit={limit}{filters}");

    let mut links = vec![json!({
        "href": cursor.map_or_else(|| at_offset(offset, &this), |c| at_cursor(c, &this)),
        "rel": "self",
        "type": "application/geo+json"
    })];

    let next = match (&page.next_cursor, page.next_offset) {
        (Some(cursor), _) => Some(at_cursor(cursor, &onward)),
        (None, Some(next)) => Some(at_offset(next, &onward)),
        (None, None) => None,
    };
    if let Some(next) = next {
        links.push(json!({
            "href": next,
            "rel": "next",
            "type": "application/geo+json"
        }));
    }

    if offset > 0 {
        // Past the end, `prev` is the last page that has features, not the
        // empty one before this (#1143). An offset-paged engine always knows
        // `number_matched`; without it `prev` is the page before.
        let prev_offset = offset.saturating_sub(limit);
        let prev_offset = match page.number_matched {
            Some(matched) => prev_offset.min(matched.saturating_sub(1) / limit.max(1) * limit),
            None => prev_offset,
        };
        links.push(json!({
            "href": at_offset(prev_offset, &onward),
            "rel": "prev",
            "type": "application/geo+json"
        }));
    }

    // OGC API - Features makes `numberMatched` a recommendation: an engine
    // that would have to count for it (#503) leaves it out rather than
    // reporting a guess. Members keep their order, so a counted page's bytes
    // (and ETag) are what they were.
    let mut doc = serde_json::Map::new();
    doc.insert("type".into(), json!("FeatureCollection"));
    doc.insert("timeStamp".into(), json!(timestamp));
    if let Some(matched) = page.number_matched {
        doc.insert("numberMatched".into(), json!(matched));
    }
    doc.insert("numberReturned".into(), json!(page.number_returned));
    doc.insert("features".into(), Value::Array(features));
    doc.insert("links".into(), Value::Array(links));
    Value::Object(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_feature() -> Feature {
        let mut properties = HashMap::new();
        properties.insert("name".into(), PropertyValue::String("Helsinki".into()));
        properties.insert("temp".into(), PropertyValue::Float(-2.5));
        properties.insert("active".into(), PropertyValue::Bool(true));
        properties.insert("missing".into(), PropertyValue::Null);
        properties.insert(
            "quantities".into(),
            PropertyValue::List(vec![
                PropertyValue::String("DBZH".into()),
                PropertyValue::String("VRADH".into()),
            ]),
        );
        properties.insert(
            "contributions".into(),
            PropertyValue::List(vec![PropertyValue::Object(vec![
                ("term".into(), PropertyValue::String("clutter".into())),
                ("value".into(), PropertyValue::Float(-0.4)),
            ])]),
        );

        Feature {
            id: "Helsinki".into(),
            geometry: std::sync::Arc::new(Geometry::Point {
                x: 24.9384,
                y: 60.1699,
            }),
            properties: std::sync::Arc::new(properties),
            related: Vec::new(),
        }
    }

    #[test]
    fn feature_geojson_structure() {
        let f = sample_feature();
        let json = feature_to_geojson(
            &f,
            "weather",
            "",
            &ResponseCrs::default(),
            &Annotations::default(),
        );

        assert_eq!(json["type"], "Feature");
        assert_eq!(json["id"], "Helsinki");
        assert_eq!(json["geometry"]["type"], "Point");
        assert_eq!(json["geometry"]["coordinates"][0], 24.9384);
        assert_eq!(json["geometry"]["coordinates"][1], 60.1699);
        assert_eq!(json["properties"]["name"], "Helsinki");
        assert_eq!(json["properties"]["temp"], -2.5);
        assert_eq!(json["properties"]["active"], true);
        assert!(json["properties"]["missing"].is_null());
        // List → JSON array
        assert_eq!(json["properties"]["quantities"], json!(["DBZH", "VRADH"]));
        // Record → JSON object, fields in their built order.
        assert_eq!(
            json["properties"]["contributions"],
            json!([{"term": "clutter", "value": -0.4}])
        );
        assert_eq!(
            serde_json::to_string(&json["properties"]["contributions"]).unwrap(),
            r#"[{"term":"clutter","value":-0.4}]"#
        );
    }

    #[test]
    fn feature_page_geojson_structure() {
        let page = FeaturePage {
            features: vec![sample_feature()],
            number_matched: Some(3),
            number_returned: 1,
            next_offset: Some(1),
            next_cursor: None,
        };
        let json = feature_page_to_geojson(
            &page,
            "weather",
            1,
            0,
            None,
            "",
            "2024-01-01T00:00:00Z",
            "",
            &ResponseCrs::default(),
            &Annotations::default(),
        );

        assert_eq!(json["type"], "FeatureCollection");
        assert_eq!(json["numberMatched"], 3);
        assert_eq!(json["numberReturned"], 1);
        assert_eq!(json["features"].as_array().unwrap().len(), 1);

        // Has self and next links
        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "self"));
        assert!(links.iter().any(|l| l["rel"] == "next"));
    }

    #[test]
    fn feature_page_no_next_link_on_last_page() {
        let page = FeaturePage {
            features: vec![sample_feature()],
            number_matched: Some(1),
            number_returned: 1,
            next_offset: None,
            next_cursor: None,
        };
        let json = feature_page_to_geojson(
            &page,
            "weather",
            10,
            0,
            None,
            "",
            "2024-01-01T00:00:00Z",
            "",
            &ResponseCrs::default(),
            &Annotations::default(),
        );

        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "self"));
        assert!(!links.iter().any(|l| l["rel"] == "next"));
    }

    /// #503: a counted page keeps its members in their order, so its bytes
    /// and ETag do not change; an uncounted one leaves `numberMatched` out
    /// (never `null`) and links `next` by its cursor.
    #[test]
    fn number_matched_is_written_only_when_known() {
        let page = |number_matched| FeaturePage {
            features: vec![sample_feature()],
            number_matched,
            number_returned: 1,
            next_offset: None,
            next_cursor: Some("17@2026-01-01T05:30:00Z".into()),
        };
        let doc = |page: &FeaturePage| {
            feature_page_to_geojson(
                page,
                "ev",
                1,
                0,
                Some("18@2026-01-01T05:40:00Z"),
                "",
                "",
                "",
                &ResponseCrs::default(),
                &Annotations::default(),
            )
        };
        let counted = doc(&page(Some(9)));
        // The document as it was written before #503, member for member.
        let before = json!({
            "type": "FeatureCollection",
            "timeStamp": "",
            "numberMatched": 9,
            "numberReturned": 1,
            "features": counted["features"],
            "links": counted["links"]
        });
        assert_eq!(
            serde_json::to_string(&counted).unwrap(),
            serde_json::to_string(&before).unwrap()
        );
        let uncounted = doc(&page(None));
        assert!(uncounted.get("numberMatched").is_none(), "{uncounted}");
        let link = |rel: &str| {
            uncounted["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["rel"] == rel)
                .map(|l| l["href"].as_str().unwrap().to_string())
        };
        assert_eq!(
            link("self").as_deref(),
            Some("/collections/ev/items?cursor=18%402026-01-01T05%3A40%3A00Z&limit=1")
        );
        assert_eq!(
            link("next").as_deref(),
            Some("/collections/ev/items?cursor=17%402026-01-01T05%3A30%3A00Z&limit=1")
        );
        assert_eq!(link("prev"), None);
    }

    #[test]
    fn feature_page_prev_link_when_offset() {
        let page = FeaturePage {
            features: vec![sample_feature()],
            number_matched: Some(3),
            number_returned: 1,
            next_offset: Some(2),
            next_cursor: None,
        };
        let json = feature_page_to_geojson(
            &page,
            "weather",
            1,
            1,
            None,
            "",
            "2024-01-01T00:00:00Z",
            "",
            &ResponseCrs::default(),
            &Annotations::default(),
        );

        let links = json["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["rel"] == "prev"));
    }

    #[test]
    fn geometry_is_reprojected_per_vertex_in_axis_order() {
        use crate::crs::FeatureCrs;
        let polygon = Geometry::MultiPolygon {
            polygons: vec![(
                vec![[25.0, 60.0], [26.0, 60.0], [26.0, 61.0], [25.0, 60.0]],
                vec![vec![[25.2, 60.2], [25.4, 60.2], [25.4, 60.4], [25.2, 60.2]]],
            )],
        };
        let lat_lon = geometry_to_json(&polygon, &ResponseCrs::new(Some(FeatureCrs::Epsg4326)));
        assert_eq!(lat_lon["type"], "MultiPolygon");
        assert_eq!(lat_lon["coordinates"][0][0][1], json!([60.0, 26.0]));
        assert_eq!(lat_lon["coordinates"][0][1][2], json!([60.4, 25.4]));
        // cs2cs EPSG:4326 EPSG:3067 of (60°N, 26°E) and (61°N, 26°E).
        let tm = geometry_to_json(&polygon, &ResponseCrs::new(Some(FeatureCrs::Epsg3067)));
        for (vertex, expected) in [
            (1, [444223.7332, 6651832.7353]),
            (2, [445915.6190, 6763200.1641]),
        ] {
            let got = &tm["coordinates"][0][0][vertex];
            assert!(
                (got[0].as_f64().unwrap() - expected[0]).abs() < 0.001,
                "{got}"
            );
            assert!(
                (got[1].as_f64().unwrap() - expected[1]).abs() < 0.001,
                "{got}"
            );
        }
        assert_eq!(
            geometry_to_json(&polygon, &ResponseCrs::default()),
            geometry_to_json(&polygon, &ResponseCrs::new(Some(FeatureCrs::Crs84)))
        );
    }

    #[test]
    fn a_geometry_the_crs_cannot_represent_is_null() {
        use crate::crs::FeatureCrs;
        let mercator = ResponseCrs::new(Some(FeatureCrs::Epsg3857));
        let pole = Geometry::Point { x: 0.0, y: -90.0 };
        assert!(geometry_to_json(&pole, &mercator).is_null());
        let ring = Geometry::Polygon {
            exterior: vec![[0.0, -80.0], [10.0, -90.0], [20.0, -80.0], [0.0, -80.0]],
            holes: vec![],
        };
        assert!(geometry_to_json(&ring, &mercator).is_null());
        // CRS84 passes every stored coordinate through.
        assert_eq!(
            geometry_to_json(&pole, &ResponseCrs::default())["coordinates"],
            json!([0.0, -90.0])
        );
    }

    #[test]
    fn links_carry_a_requested_crs() {
        use crate::crs::FeatureCrs;
        let crs = ResponseCrs::new(Some(FeatureCrs::Epsg4326));
        let page = FeaturePage {
            features: vec![sample_feature()],
            number_matched: Some(3),
            number_returned: 1,
            next_offset: Some(1),
            next_cursor: None,
        };
        let json = feature_page_to_geojson(
            &page,
            "weather",
            1,
            0,
            None,
            "&bbox=1,2,3,4",
            "",
            "",
            &crs,
            &Annotations::default(),
        );
        let encoded = "crs=http%3A%2F%2Fwww.opengis.net%2Fdef%2Fcrs%2FEPSG%2F0%2F4326";
        for link in json["links"].as_array().unwrap() {
            let href = link["href"].as_str().unwrap();
            assert!(
                href.ends_with(&format!("&bbox=1,2,3,4&{encoded}")),
                "{href}"
            );
        }
        assert_eq!(
            json["features"][0]["links"][0]["href"],
            format!("/collections/weather/items/Helsinki?{encoded}")
        );
        assert_eq!(
            json["features"][0]["geometry"]["coordinates"],
            json!([60.1699, 24.9384])
        );
    }

    #[test]
    fn empty_feature_page() {
        let page = FeaturePage {
            features: vec![],
            number_matched: Some(0),
            number_returned: 0,
            next_offset: None,
            next_cursor: None,
        };
        let json = feature_page_to_geojson(
            &page,
            "weather",
            10,
            0,
            None,
            "",
            "2024-01-01T00:00:00Z",
            "",
            &ResponseCrs::default(),
            &Annotations::default(),
        );

        assert_eq!(json["type"], "FeatureCollection");
        assert_eq!(json["numberMatched"], 0);
        assert!(json["features"].as_array().unwrap().is_empty());
    }

    /// #1143: past the end, `prev` is the last page with features, not the
    /// empty page before; inside the results it steps back one page.
    #[test]
    fn prev_past_the_end_is_the_last_page() {
        let prev = |matched, limit, offset| {
            let page = FeaturePage {
                features: vec![],
                number_matched: Some(matched),
                number_returned: 0,
                next_offset: None,
                next_cursor: None,
            };
            let json = feature_page_to_geojson(
                &page,
                "w",
                limit,
                offset,
                None,
                "",
                "",
                "",
                &ResponseCrs::default(),
                &Annotations::default(),
            );
            json["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["rel"] == "prev")
                .map(|l| l["href"].as_str().unwrap().to_owned())
        };
        assert_eq!(
            prev(23, 10, 1000).as_deref(),
            Some("/collections/w/items?offset=20&limit=10")
        );
        assert_eq!(
            prev(30, 10, 30).as_deref(),
            Some("/collections/w/items?offset=20&limit=10")
        );
        assert_eq!(
            prev(23, 10, 15).as_deref(),
            Some("/collections/w/items?offset=5&limit=10")
        );
        assert_eq!(
            prev(0, 10, 50).as_deref(),
            Some("/collections/w/items?offset=0&limit=10")
        );
        assert_eq!(prev(23, 10, 0), None);
    }

    /// #1143: related resources become `related` links where an API here
    /// serves them; the rest are left out.
    #[test]
    fn related_resources_resolve_against_the_base_url() {
        let mut feature = sample_feature();
        feature.related = vec![
            Related {
                target: RelatedTarget::Collection("radar-fivih".into()),
                title: "Radar site collection".into(),
            },
            Related {
                target: RelatedTarget::Collection("elsewhere".into()),
                title: "Unserved".into(),
            },
            Related::edr_location("Helsinki/1"),
        ];
        let pages = HashMap::from([(
            "radar-fivih".to_owned(),
            "/collections/radar-fivih".to_owned(),
        )]);
        let annotations = |edr| Annotations {
            base: "https://x.test",
            collection_pages: Some(&pages),
            edr,
            ..Default::default()
        };
        let related = |edr| {
            feature_to_geojson(
                &feature,
                "weather",
                "https://x.test/features",
                &ResponseCrs::default(),
                &annotations(edr),
            )["links"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|l| l["rel"] == "related")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            related(true),
            [
                json!({"href": "https://x.test/collections/radar-fivih", "rel": "related",
                    "type": "application/json", "title": "Radar site collection"}),
                json!({"href": "https://x.test/edr/collections/weather/locations/Helsinki%2F1",
                    "rel": "related", "type": "application/prs.coverage+json",
                    "title": "Station data (EDR location)"}),
            ]
        );
        // A collection EDR does not serve has no locations to link.
        assert_eq!(related(false).len(), 1);
        // Without annotations nothing is added.
        let plain = feature_to_geojson(
            &feature,
            "weather",
            "",
            &ResponseCrs::default(),
            &Annotations::default(),
        );
        assert_eq!(plain["links"].as_array().unwrap().len(), 2);
    }
}
