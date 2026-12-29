//! What an items response holds in memory, and the budget admitting it
//! (#1610).
//!
//! A page is encoded by building its GeoJSON as `serde_json::Value`s and
//! writing them out once ([`encode`]). Both grow with the features'
//! vertices, which `limit` does not bound: a [`Footprint`] counts them
//! before anything is built, and the handler reserves that estimate from
//! `[memory.caches] features_response` ([`reserve`]), a process-wide
//! [`ByteBudget`]. EDR `items` measures its pages with the same
//! [`Footprint`] and reserves them from its own response budget. The body
//! then keeps only what it holds charged until it is delivered.

use std::mem::size_of;
use std::sync::{Arc, LazyLock};

use axum::http::HeaderValue;
use ds_cache::plan::Scope;
use ds_core::error::DataServerError;
use ds_core::feature::{Feature, Geometry, PropertyValue, RelatedTarget};
use ds_executor::budget::{ByteBudget, BytePermit};
use serde_json::Value;

use crate::map_preview::VERTEX_BUDGET;

static BUDGET: LazyLock<Arc<ByteBudget>> = LazyLock::new(|| {
    let (bytes, source) = ds_cache::plan::env_bytes("MC_FEATURES_RESPONSE_MEMORY_MB", 512);
    let budget = Arc::new(ByteBudget::new(bytes));
    budget.register("features_response", Scope::Process, source);
    budget
});

/// (reserved bytes, capacity bytes, rejected responses), for `/metrics`.
pub fn metrics() -> (u64, u64, u64) {
    BUDGET.metrics()
}

/// Reserve `bytes` for a response about to be built. One larger than the
/// whole budget is a `QueryTooLarge` (400) with `oversize`'s message, since
/// no retry can admit it, and not a counted rejection; one that does not fit
/// now is `ResourceExhausted` (503).
pub(crate) fn reserve(
    bytes: u64,
    oversize: impl FnOnce() -> String,
) -> Result<BytePermit, DataServerError> {
    if bytes > BUDGET.capacity() {
        return Err(DataServerError::QueryTooLarge(oversize()));
    }
    BUDGET.reserve(bytes)
}

/// Whether `bytes` could be reserved from an idle budget.
pub(crate) fn could_fit(bytes: u64) -> bool {
    bytes <= BUDGET.capacity()
}

/// Bytes of one JSON value in place.
const VALUE: u64 = size_of::<Value>() as u64;
/// Bytes of one member of a JSON object: its value, key and hash in the
/// entry table, which grows by doubling, and its place in the index.
const MEMBER: u64 = 2 * (VALUE + 32) + 16;
/// A vertex as a JSON array of two numbers: its value in the ring and the
/// two it holds.
const VERTEX: u64 = 3 * VALUE;
/// A vertex as text: two numbers of up to 24 characters, `[`, `,`, `],`.
const VERTEX_TEXT: u64 = 52;
/// A feature's own members and its `self` and `collection` links, without
/// the strings a [`Footprint`] counts, and as text.
const FEATURE: u64 = 10 * MEMBER;
const FEATURE_TEXT: u64 = 512;

/// What encoding features holds in memory, counted from the features before
/// anything is built. An estimate: `tests/response_footprint.rs` holds it to
/// what an encoding allocates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Footprint {
    features: u64,
    vertices: u64,
    /// The document's values without the vertices.
    values: u64,
    /// The document's text without the vertices.
    text: u64,
}

impl Footprint {
    /// The footprint of `features` in a document whose links start with
    /// `root`, the absolute URL of the API root serving the collection.
    pub fn of(features: &[Feature], collection_id: &str, root: &str) -> Self {
        let mut footprint = Self::default();
        // Each of the two links repeats the root and the collection, its id
        // percent-encoded: up to three bytes for one.
        let link = 2 * (root.len() + 3 * collection_id.len()) as u64;
        for feature in features {
            footprint.features += 1;
            footprint.vertices += vertices(&feature.geometry);
            // The id is the feature's, percent-encoded in a link, and may be
            // its label too.
            let own = link + 8 * feature.id.len() as u64;
            footprint.values += FEATURE + own;
            footprint.text += FEATURE_TEXT + own;
            for (name, value) in feature.properties.iter() {
                let (values, text) = property(value);
                // The entry is sorted in a list before it is a member.
                footprint.values += MEMBER + VALUE + 24 + 2 * name.len() as u64 + values;
                footprint.text += name.len() as u64 + 4 + text;
            }
            for related in &feature.related {
                let target = match &related.target {
                    RelatedTarget::Collection(id) | RelatedTarget::EdrLocation(id) => id.len(),
                };
                let own = link + (3 * target + related.title.len()) as u64;
                footprint.values += 5 * MEMBER + own;
                footprint.text += FEATURE_TEXT / 2 + own;
            }
        }
        footprint
    }

    /// Add `bytes` of text and as many `values` to every feature: members an
    /// API adds to each, given as their number and total string length.
    pub fn with_members(mut self, members: usize, strings: usize) -> Self {
        let (members, strings) = (members as u64, strings as u64);
        self.values += self.features * (members * (MEMBER + 32) + strings);
        self.text += self.features * (members * 8 + strings);
        self
    }

    /// The bytes held while the page is written as GeoJSON: the document's
    /// values and its text.
    pub fn geojson(&self) -> u64 {
        self.document() + self.body()
    }

    /// The bytes held while an HTML page showing every value once, escaped,
    /// is rendered from the document.
    pub fn table(&self) -> u64 {
        self.document() + 4 * self.body()
    }

    /// The Features listing: the document, its properties again in the
    /// table, and a map whose shapes share a vertex budget.
    pub(crate) fn listing(&self) -> u64 {
        let drawn = self.vertices.min(VERTEX_BUDGET as u64 + 5 * self.features);
        self.document() + 2 * self.values + 8 * self.text + drawn * (3 * VERTEX + 4 * VERTEX_TEXT)
    }

    /// The Features item page: the document, its geometry again in the map's
    /// data, and as indented text.
    pub(crate) fn item_page(&self) -> u64 {
        3 * self.document() + 10 * self.body()
    }

    fn document(&self) -> u64 {
        self.vertices * VERTEX + self.values
    }

    /// The length of the GeoJSON text.
    pub fn body(&self) -> u64 {
        self.vertices * VERTEX_TEXT + self.text
    }
}

fn vertices(geometry: &Geometry) -> u64 {
    let rings = |exterior: &[[f64; 2]], holes: &[Vec<[f64; 2]>]| {
        exterior.len() + holes.iter().map(Vec::len).sum::<usize>()
    };
    let count = match geometry {
        Geometry::Point { .. } => 1,
        Geometry::Polygon { exterior, holes } => rings(exterior, holes),
        Geometry::MultiPolygon { polygons } => polygons
            .iter()
            .map(|(exterior, holes)| rings(exterior, holes))
            .sum(),
        Geometry::Null => 0,
    };
    count as u64
}

/// The heap of a property's JSON value, and its text.
fn property(value: &PropertyValue) -> (u64, u64) {
    match value {
        PropertyValue::String(s) => (s.len() as u64, s.len() as u64 + 2),
        PropertyValue::Float(_) | PropertyValue::Integer(_) => (0, 24),
        PropertyValue::Bool(_) | PropertyValue::Null => (0, 5),
        PropertyValue::List(items) => items.iter().fold((0, 2), |(values, text), item| {
            let (v, t) = property(item);
            (values + VALUE + v, text + 1 + t)
        }),
        PropertyValue::Object(fields) => {
            fields.iter().fold((0, 2), |(values, text), (name, item)| {
                let (v, t) = property(item);
                let name = name.len() as u64;
                (values + MEMBER + name + v, text + name + 4 + t)
            })
        }
    }
}

/// `doc`, a feature collection with an empty `timeStamp`, written once: its
/// bytes with `time_stamp` in that member, and the ETag of the bytes
/// without it. The member is the time of the answer, so a tag over it would
/// never match again (#499). `capacity` is the text's expected length.
pub fn encode(doc: &Value, time_stamp: &str, capacity: u64) -> (Vec<u8>, HeaderValue) {
    let mut out = Vec::with_capacity(capacity as usize + time_stamp.len());
    let mut slot = None;
    let write = |out: &mut Vec<u8>, value: &Value| {
        serde_json::to_writer(out, value).expect("a JSON value serializes into memory");
    };
    match doc.as_object() {
        // Member by member, to know where `timeStamp` is: a feature may have
        // a property of that name.
        Some(members) => {
            out.push(b'{');
            for (i, (name, value)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut out, name).expect("a string serializes into memory");
                out.push(b':');
                if name == "timeStamp" && value == "" {
                    slot = Some(out.len() + 1);
                }
                write(&mut out, value);
            }
            out.push(b'}');
        }
        None => write(&mut out, doc),
    }
    let etag = api_common::caching::etag(&out);
    if let Some(at) = slot {
        // RFC 3339: nothing in it needs escaping.
        out.splice(at..at, time_stamp.bytes());
    }
    (out, etag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// One write gives the bytes and the tag two gave: the tag is that of
    /// the document with `timeStamp` empty, the bytes hold the time. A
    /// property of the same name is left alone.
    #[test]
    fn a_page_is_written_once_with_its_time_outside_the_tag() {
        let mut doc = json!({
            "type": "FeatureCollection",
            "features": [{"properties": {"timeStamp": "", "name": "a \"b\" ä"}}],
            "timeStamp": "",
            "links": [],
        });
        let blank = serde_json::to_vec(&doc).unwrap();
        let (bytes, etag) = encode(&doc, "2026-01-01T00:00:00Z", 16);
        assert_eq!(etag, api_common::caching::etag(&blank));
        doc["timeStamp"] = json!("2026-01-01T00:00:00Z");
        assert_eq!(bytes, serde_json::to_vec(&doc).unwrap());
    }
}
