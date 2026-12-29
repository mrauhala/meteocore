//! OASIS Common Alerting Protocol (CAP) v1.2 XML parser.
//!
//! Parses a CAP document (`<alert>`) into the domain structs the catalog turns
//! into per-area Features and map fills. Built with `quick-xml`'s streaming
//! reader as a small stack machine over **local** element names (the CAP
//! namespace prefix is ignored), so it tolerates the namespace-prefixed and
//! default-namespace forms feeds use interchangeably.
//!
//! Spec: <https://docs.oasis-open.org/emergency/cap/v1.2/CAP-v1.2-os.html>
//!
//! **Load-bearing coordinate gotcha:** CAP coordinates are `lat,lon` (spec
//! §3.3.4), but `ds_core::Geometry` polygons are `[lon, lat]`. This parser
//! **swaps on ingest** — see [`parse_polygon`] / [`parse_circle`]. Getting this
//! wrong silently places alerts in the wrong hemisphere.

use chrono::{DateTime, Utc};
use quick_xml::events::{BytesRef, Event};
use quick_xml::Reader;
use serde::{Deserialize, Serialize};

use ds_core::error::DataServerError;

/// Cap on coordinate pairs in a single `<polygon>` (geometry-bomb guard).
const MAX_POLYGON_VERTICES: usize = 50_000;
/// Cap on `<alert>` elements parsed from one document.
const MAX_ALERTS_PER_DOC: usize = 10_000;

// ----- Per-document budget -----
//
// `Catalog::build` makes one record of every `<area>` and copies the alert-
// and info-level fields into each, so what a document costs there grows as
// areas × shared text, not with the document. [`check_budget`] rejects —
// never truncates — a document whose catalog form would not stay
// proportional to it. Every source parses through [`parse_document`], and a
// state snapshot's alerts pass the same check when they are restored.

/// Most `<area>` elements one document may carry, over all its alerts and
/// infos: one catalog record each. As many as [`MAX_ALERTS_PER_DOC`] alerts
/// of one area.
const MAX_AREAS_PER_DOC: usize = 10_000;
/// Most `<polygon>` and `<circle>` elements one document may carry.
const MAX_SHAPES_PER_DOC: usize = 10_000;
/// Most vertices one document's polygons and circles may carry: twenty
/// polygons at [`MAX_POLYGON_VERTICES`], more than an 8 MiB document holds
/// at the precision producers write. A circle counts as
/// [`CIRCLE_RING_VERTICES`].
const MAX_VERTICES_PER_DOC: usize = 1_000_000;
/// Deepest element nesting read. CAP needs five levels
/// (`alert/info/area/geocode/value`), an envelope around the alerts a few
/// more. The parser holds one name per open element, so a document of
/// nothing but start tags would otherwise cost many times its size (#1614).
const MAX_DEPTH: usize = 64;
/// The ring the catalog draws a `<circle>` as at the default
/// `circle_segments` (64 + the closing vertex).
const CIRCLE_RING_VERTICES: usize = 65;
/// Longest `<identifier>` or `<sender>`: every record id, id index key and
/// property map of the alert's areas repeats them.
const MAX_IDENTITY_BYTES: usize = 1024;
/// Area-record bytes any document may derive, however small: as many as
/// the largest document a source reads may hold (`source::MAX_DOC_BYTES`,
/// the default WIS2 `max_download_bytes`). A MeteoAlarm or NWS alert
/// derives a few kB.
const DERIVED_FLOOR_BYTES: usize = 8 * 1024 * 1024;
/// Area-record bytes a document may derive per byte its parsed form holds,
/// past [`DERIVED_FLOOR_BYTES`]. A geocode-only area parses to about 200
/// bytes, so up to [`MAX_AREAS_PER_DOC`] of them still fit when each info
/// carries about 5 kB of text copied into every area.
const DERIVED_BYTES_PER_PARSED_BYTE: usize = 32;
/// What one area record holds besides the text it copies: its property
/// map with the times, the record, its id index entries and its R-tree node
/// (the catalog's own estimate is about 900 bytes for a near-empty area).
const RECORD_BYTES: usize = 1024;
/// One property map entry or list item, besides its text.
const PROPERTY_BYTES: usize = 64;
/// How many copies of the identifier and sender one area record holds: its
/// id, the id index key, the legacy alias key and the properties.
const IDENTITY_COPIES: usize = 4;

/// A parsed CAP `<alert>` (one emergency message).
///
/// The serde derives (here and on [`CapInfo`], [`CapArea`], [`CapCircle`])
/// are the WIS2 accumulator snapshot format (`crate::persist`, #1000):
/// renaming a field changes that format — bump `persist::VERSION` so old
/// snapshots are a cold start instead of silently losing the field.
/// `#[serde(default)]` keeps added fields compatible.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CapAlert {
    pub identifier: String,
    pub sender: Option<String>,
    pub sent: Option<DateTime<Utc>>,
    pub status: Option<String>,
    pub msg_type: Option<String>,
    pub scope: Option<String>,
    pub references: Option<String>,
    pub infos: Vec<CapInfo>,
}

/// A parsed `<info>` block (one language variant of an alert).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CapInfo {
    pub language: Option<String>,
    pub categories: Vec<String>,
    pub event: Option<String>,
    pub response_types: Vec<String>,
    pub urgency: Option<String>,
    pub severity: Option<String>,
    pub certainty: Option<String>,
    pub effective: Option<DateTime<Utc>>,
    pub onset: Option<DateTime<Utc>>,
    pub expires: Option<DateTime<Utc>>,
    pub sender_name: Option<String>,
    pub headline: Option<String>,
    pub description: Option<String>,
    pub instruction: Option<String>,
    pub web: Option<String>,
    /// `<eventCode>` `(valueName, value)` pairs in document order (CAP §3.2.2:
    /// system-specific event codes — MeteoAlarm's `OET` event terms, NWS
    /// `SAME`). Names may repeat.
    pub event_codes: Vec<(String, String)>,
    /// `<parameter>` `(valueName, value)` pairs in document order (CAP §3.2.2:
    /// producer-defined key/value data — MeteoAlarm's `awareness_level` /
    /// `awareness_type` / repeated `impacts`). Names may repeat.
    pub parameters: Vec<(String, String)>,
    pub areas: Vec<CapArea>,
}

/// A parsed `<area>` (one affected region of an info block).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CapArea {
    pub area_desc: Option<String>,
    /// Each polygon is a closed ring of `[lon, lat]` (swapped from CAP `lat,lon`).
    pub polygons: Vec<Vec<[f64; 2]>>,
    pub circles: Vec<CapCircle>,
    /// `(valueName, value)` geocode pairs (no renderable geometry).
    pub geocodes: Vec<(String, String)>,
    /// Geometry attached *after* parsing by the source (WIS2 mode: the
    /// notification's `rel=geometry` GeoJSON, or its bbox). Used only when
    /// the area has no inline polygon/circle and no geocode resolves; see
    /// `catalog::build_geometry`. Snapshots carry it separately, with the
    /// polygons deduplicated (`crate::persist`).
    #[serde(skip)]
    pub hint_geometry: Option<CapAreaHint>,
}

/// Source-attached geometry for an area that carries none of its own.
///
/// An area is often several zones: MeteoAlarm's FMI feed puts one `<area>`
/// with three EMMA_ID geocodes ("Selkämeren pohjoisosa, Perämeren eteläosa,
/// Perämeren pohjoisosa") in a document and publishes one notification —
/// one `rel=geometry` polygon — **per geocode** (`indexFeature`). The hint
/// therefore holds one part per feature and renders their union; a
/// redelivery of the same feature replaces its part instead of drawing it
/// twice.
#[derive(Debug, Clone)]
pub struct CapAreaHint {
    pub parts: std::collections::BTreeMap<HintPart, std::sync::Arc<ds_core::feature::Geometry>>,
    /// Provenance label emitted as the `geometry_source` property
    /// (`"notification"` for a `rel=geometry` link, `"bbox"` for the
    /// notification extent).
    pub source: &'static str,
}

/// What identifies one part of a [`CapAreaHint`]: the hub's feature index
/// when the notification carries one (`indexFeature`), else a fingerprint
/// of the polygon itself (so duplicates collapse and distinct shapes union).
/// The variant order matters: `Feature` sorts before `Content`, so when a
/// hint overflows [`MAX_HINT_PARTS`] the fingerprint-keyed parts — the ones
/// a producer that redraws the same zone could multiply — are shed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HintPart {
    Feature(u64),
    Content(u64),
}

/// Parts one area's hint may hold. An area is at most a few dozen zones
/// (NUTS3 / EMMA_ID); the cap keeps a chatty producer that keeps
/// republishing a slightly different outline without `indexFeature` from
/// growing one area's geometry for the alert's whole lifetime.
pub const MAX_HINT_PARTS: usize = 256;

impl CapAreaHint {
    pub fn single(
        part: HintPart,
        geometry: ds_core::feature::Geometry,
        source: &'static str,
    ) -> Self {
        let mut parts = std::collections::BTreeMap::new();
        parts.insert(part, std::sync::Arc::new(geometry));
        CapAreaHint { parts, source }
    }

    /// The parts in key order.
    pub fn geometries(&self) -> impl Iterator<Item = &ds_core::feature::Geometry> {
        self.parts.values().map(|g| g.as_ref())
    }

    /// Union bbox over the parts.
    pub fn bbox(&self) -> Option<[f64; 4]> {
        self.geometries().filter_map(|g| g.bbox()).reduce(|a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        })
    }

    /// Add the parts of `other` this hint does not have yet (an existing
    /// part wins — the caller decides which side is "newer" by which hint
    /// absorbs which). Returns how many parts were shed to stay within
    /// [`MAX_HINT_PARTS`] (highest keys first: fingerprint-keyed parts
    /// before feature-indexed ones).
    pub fn absorb(&mut self, other: &CapAreaHint) -> usize {
        for (k, g) in &other.parts {
            self.parts.entry(*k).or_insert_with(|| g.clone());
        }
        let mut shed = 0;
        while self.parts.len() > MAX_HINT_PARTS {
            self.parts.pop_last();
            shed += 1;
        }
        shed
    }
}

/// A parsed `<circle>`: centre (`[lon, lat]`) + radius in kilometres.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CapCircle {
    pub lon: f64,
    pub lat: f64,
    pub radius_km: f64,
}

/// Parse a CAP document into its `<alert>` elements.
///
/// Returns an empty vector for a document with no `<alert>` (e.g. an Atom feed
/// fed here by mistake) rather than erroring, so one malformed file can't sink a
/// whole directory scan. A hard XML error (truncated/invalid markup), or a
/// document past its caps, is returned as `Err`.
pub fn parse_document(xml: &str) -> Result<Vec<CapAlert>, DataServerError> {
    let mut reader = Reader::from_str(xml);
    // Deliberately NOT `trim_text(true)`: since quick-xml 0.38 an entity
    // reference ends the surrounding text event, so trimming per event would
    // eat the spaces around it and turn `Weather &amp; Flood` into
    // `Weather&Flood`. Every leaf below is already trimmed once, whole, via
    // `text.trim()` at the closing tag — which is where trimming belongs.
    let mut alerts: Vec<CapAlert> = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut text = String::new();

    // In-progress containers.
    let mut alert: Option<CapAlert> = None;
    let mut info: Option<CapInfo> = None;
    let mut area: Option<CapArea> = None;
    // The three CAP valueName/value pair elements share one scratch pair;
    // they never nest, so the closing tag knows which list it belongs to.
    let mut pair_name: Option<String> = None;
    let mut pair_value: Option<String> = None;
    // Counted as the document is read, so one over its caps stops here
    // rather than after every area is held; `check_budget` counts again.
    let mut tally = Tally::default();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if path.len() >= MAX_DEPTH {
                    return Err(DataServerError::Engine(format!(
                        "CAP document nests elements deeper than {MAX_DEPTH} levels"
                    )));
                }
                let name = decode_name(e.local_name().as_ref());
                match name.as_str() {
                    "alert" => alert = Some(CapAlert::default()),
                    "info" => info = Some(CapInfo::default()),
                    "area" => area = Some(CapArea::default()),
                    "geocode" | "parameter" | "eventCode" => {
                        pair_name = None;
                        pair_value = None;
                    }
                    _ => {}
                }
                path.push(name);
                text.clear();
            }
            // Decoding happens in the reader (quick-xml >= 0.42), so text
            // content is infallible here; malformed input fails `read_event`.
            Ok(Event::Text(e)) => text.push_str(&e.xml10_content()),
            Ok(Event::GeneralRef(r)) => push_general_ref(&mut text, &r),
            Ok(Event::CData(e)) => {
                // CAP `<description>`/`<instruction>` are sometimes CDATA-wrapped.
                text.push_str(e.as_ref());
            }
            Ok(Event::End(e)) => {
                let name = decode_name(e.local_name().as_ref());
                let parent = if path.len() >= 2 {
                    path[path.len() - 2].as_str()
                } else {
                    ""
                };
                let leaf = text.trim().to_string();

                match (parent, name.as_str()) {
                    // ----- alert-level leaves -----
                    ("alert", "identifier") => set(&mut alert, |a| a.identifier = leaf.clone()),
                    ("alert", "sender") => set(&mut alert, |a| a.sender = some(&leaf)),
                    ("alert", "sent") => set(&mut alert, |a| a.sent = parse_time(&leaf)),
                    ("alert", "status") => set(&mut alert, |a| a.status = some(&leaf)),
                    ("alert", "msgType") => set(&mut alert, |a| a.msg_type = some(&leaf)),
                    ("alert", "scope") => set(&mut alert, |a| a.scope = some(&leaf)),
                    ("alert", "references") => set(&mut alert, |a| a.references = some(&leaf)),
                    // ----- info-level leaves -----
                    ("info", "language") => set(&mut info, |i| i.language = some(&leaf)),
                    ("info", "category") => push_if(&mut info, &leaf, |i, v| i.categories.push(v)),
                    ("info", "event") => set(&mut info, |i| i.event = some(&leaf)),
                    ("info", "responseType") => {
                        push_if(&mut info, &leaf, |i, v| i.response_types.push(v))
                    }
                    ("info", "urgency") => set(&mut info, |i| i.urgency = some(&leaf)),
                    ("info", "severity") => set(&mut info, |i| i.severity = some(&leaf)),
                    ("info", "certainty") => set(&mut info, |i| i.certainty = some(&leaf)),
                    ("info", "effective") => set(&mut info, |i| i.effective = parse_time(&leaf)),
                    ("info", "onset") => set(&mut info, |i| i.onset = parse_time(&leaf)),
                    ("info", "expires") => set(&mut info, |i| i.expires = parse_time(&leaf)),
                    ("info", "senderName") => set(&mut info, |i| i.sender_name = some(&leaf)),
                    ("info", "headline") => set(&mut info, |i| i.headline = some(&leaf)),
                    ("info", "description") => set(&mut info, |i| i.description = some(&leaf)),
                    ("info", "instruction") => set(&mut info, |i| i.instruction = some(&leaf)),
                    ("info", "web") => set(&mut info, |i| i.web = some(&leaf)),
                    // ----- area-level leaves -----
                    ("area", "areaDesc") => set(&mut area, |a| a.area_desc = some(&leaf)),
                    ("area", "polygon") => {
                        if let (Some(a), Some(ring)) = (area.as_mut(), parse_polygon(&leaf)) {
                            tally.polygon(ring.len()).map_err(DataServerError::Engine)?;
                            a.polygons.push(ring);
                        }
                    }
                    ("area", "circle") => {
                        if let (Some(a), Some(c)) = (area.as_mut(), parse_circle(&leaf)) {
                            tally.circle().map_err(DataServerError::Engine)?;
                            a.circles.push(c);
                        }
                    }
                    // ----- valueName/value pair children -----
                    ("geocode" | "parameter" | "eventCode", "valueName") => pair_name = some(&leaf),
                    ("geocode" | "parameter" | "eventCode", "value") => pair_value = some(&leaf),
                    _ => {}
                }

                // ----- close containers -----
                match name.as_str() {
                    "geocode" => {
                        if let (Some(a), Some(n)) = (area.as_mut(), pair_name.take()) {
                            a.geocodes.push((n, pair_value.take().unwrap_or_default()));
                        }
                    }
                    "parameter" => {
                        if let (Some(i), Some(n)) = (info.as_mut(), pair_name.take()) {
                            i.parameters
                                .push((n, pair_value.take().unwrap_or_default()));
                        }
                    }
                    "eventCode" => {
                        if let (Some(i), Some(n)) = (info.as_mut(), pair_name.take()) {
                            i.event_codes
                                .push((n, pair_value.take().unwrap_or_default()));
                        }
                    }
                    "area" => {
                        if let (Some(i), Some(a)) = (info.as_mut(), area.take()) {
                            tally.area().map_err(DataServerError::Engine)?;
                            i.areas.push(a);
                        }
                    }
                    "info" => {
                        if let (Some(al), Some(i)) = (alert.as_mut(), info.take()) {
                            al.infos.push(i);
                        }
                    }
                    "alert" => {
                        if let Some(a) = alert.take() {
                            if !a.identifier.is_empty() {
                                alerts.push(a);
                                if alerts.len() >= MAX_ALERTS_PER_DOC {
                                    tracing::warn!(
                                        "cap: document hit the {MAX_ALERTS_PER_DOC}-alert cap — \
                                         remaining <alert> elements ignored"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                path.pop();
                text.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(DataServerError::Engine(format!(
                    "CAP XML parse error at byte {}: {e}",
                    reader.buffer_position()
                )))
            }
            _ => {}
        }
    }

    check_budget(&alerts).map_err(DataServerError::Engine)?;
    Ok(alerts)
}

/// The areas, shapes and vertices of one document, against their caps.
#[derive(Default)]
struct Tally {
    areas: usize,
    shapes: usize,
    vertices: usize,
}

impl Tally {
    fn area(&mut self) -> Result<(), String> {
        self.areas += 1;
        if self.areas > MAX_AREAS_PER_DOC {
            return Err(format!(
                "CAP document has more than {MAX_AREAS_PER_DOC} <area> elements"
            ));
        }
        Ok(())
    }

    fn polygon(&mut self, vertices: usize) -> Result<(), String> {
        self.shape(vertices)
    }

    fn circle(&mut self) -> Result<(), String> {
        self.shape(CIRCLE_RING_VERTICES)
    }

    fn shape(&mut self, vertices: usize) -> Result<(), String> {
        self.shapes += 1;
        self.vertices = self.vertices.saturating_add(vertices);
        if self.shapes > MAX_SHAPES_PER_DOC {
            return Err(format!(
                "CAP document has more than {MAX_SHAPES_PER_DOC} <polygon> and <circle> elements"
            ));
        }
        if self.vertices > MAX_VERTICES_PER_DOC {
            return Err(format!(
                "CAP document has more than {MAX_VERTICES_PER_DOC} vertices, a <circle> \
                 counted as {CIRCLE_RING_VERTICES}"
            ));
        }
        Ok(())
    }
}

/// Check `alerts`, one document's, against the per-document budget: the
/// area, shape and vertex caps, the identity length, and the bytes
/// `Catalog::build` would derive from them, at most
/// [`DERIVED_FLOOR_BYTES`] or [`DERIVED_BYTES_PER_PARSED_BYTE`] times what
/// their parsed form holds. Each alert must also fit that budget on its
/// own, so an alert restored from a state snapshot, which is checked alone,
/// passes whenever its document did.
///
/// Every info counts, a superset of the languages the catalog keeps.
/// Geometry a source attaches later (`hint_geometry`) is not the document's
/// and does not count.
pub(crate) fn check_budget(alerts: &[CapAlert]) -> Result<(), String> {
    let (derived, parsed) = measure(alerts)?;
    check_derived(derived, parsed)
}

/// The bytes `alerts` would derive and their parsed form holds, after
/// the area, shape, vertex and identity caps and each alert's own budget.
fn measure(alerts: &[CapAlert]) -> Result<(usize, usize), String> {
    let mut tally = Tally::default();
    let (mut derived, mut parsed) = (0usize, 0usize);
    for alert in alerts {
        if alert.identifier.len() > MAX_IDENTITY_BYTES
            || opt_len(&alert.sender) > MAX_IDENTITY_BYTES
        {
            return Err(format!(
                "CAP <identifier> or <sender> longer than {MAX_IDENTITY_BYTES} bytes"
            ));
        }
        let mut own = 0usize;
        for info in &alert.infos {
            let copied = per_area_copy_bytes(alert, info);
            for area in &info.areas {
                tally.area()?;
                for ring in &area.polygons {
                    tally.polygon(ring.len())?;
                }
                for _ in &area.circles {
                    tally.circle()?;
                }
                own = own.saturating_add(copied + opt_len(&area.area_desc));
            }
        }
        let own_parsed = parsed_bytes(alert);
        check_derived(own, own_parsed)?;
        derived = derived.saturating_add(own);
        parsed = parsed.saturating_add(own_parsed);
    }
    Ok((derived, parsed))
}

/// The area-record bytes a document whose parsed form holds `parsed` bytes
/// may derive.
fn derived_budget(parsed: usize) -> usize {
    DERIVED_FLOOR_BYTES.max(DERIVED_BYTES_PER_PARSED_BYTE.saturating_mul(parsed))
}

fn check_derived(derived: usize, parsed: usize) -> Result<(), String> {
    let budget = derived_budget(parsed);
    if derived > budget {
        return Err(format!(
            "CAP document would derive {derived} bytes of area records, over its budget of \
             {budget}: its alert and info text is copied into each of its areas"
        ));
    }
    Ok(())
}

fn opt_len(s: &Option<String>) -> usize {
    s.as_ref().map_or(0, String::len)
}

/// What `Catalog::build` copies from `alert` and `info` into each area
/// record of `info`, besides the area's own `areaDesc`: the identity
/// ([`IDENTITY_COPIES`] times), every alert- and info-level string
/// `build_properties` puts in the map, each list item and producer pair as
/// a map entry of its own, and the record itself.
fn per_area_copy_bytes(alert: &CapAlert, info: &CapInfo) -> usize {
    let items = |v: &[String]| -> usize { v.iter().map(|s| PROPERTY_BYTES + s.len()).sum() };
    let pairs = |v: &[(String, String)]| -> usize {
        v.iter()
            .map(|(name, value)| PROPERTY_BYTES + name.len() + value.len())
            .sum()
    };
    RECORD_BYTES
        + IDENTITY_COPIES * (alert.identifier.len() + opt_len(&alert.sender))
        + opt_len(&alert.status)
        + opt_len(&alert.msg_type)
        + opt_len(&alert.scope)
        + opt_len(&info.language)
        + opt_len(&info.event)
        + opt_len(&info.urgency)
        + opt_len(&info.severity)
        + opt_len(&info.certainty)
        + opt_len(&info.sender_name)
        + opt_len(&info.headline)
        + opt_len(&info.description)
        + opt_len(&info.instruction)
        + opt_len(&info.web)
        + items(&info.categories)
        + items(&info.response_types)
        + pairs(&info.parameters)
        + pairs(&info.event_codes)
}

/// The bytes `alert`'s parsed form holds: every string once, and each info,
/// area, list item, pair, polygon, vertex and circle at its in-memory size.
/// Lengths rather than capacities, so an alert read back from a snapshot
/// measures what it measured when it was parsed.
fn parsed_bytes(alert: &CapAlert) -> usize {
    use std::mem::size_of;
    let items = |v: &[String]| -> usize { v.iter().map(|s| size_of::<String>() + s.len()).sum() };
    let pairs = |v: &[(String, String)]| -> usize {
        v.iter()
            .map(|(name, value)| size_of::<(String, String)>() + name.len() + value.len())
            .sum()
    };
    let area = |a: &CapArea| -> usize {
        size_of::<CapArea>()
            + opt_len(&a.area_desc)
            + a.polygons
                .iter()
                .map(|r| size_of::<Vec<[f64; 2]>>() + r.len() * size_of::<[f64; 2]>())
                .sum::<usize>()
            + a.circles.len() * size_of::<CapCircle>()
            + pairs(&a.geocodes)
    };
    let info = |i: &CapInfo| -> usize {
        size_of::<CapInfo>()
            + opt_len(&i.language)
            + items(&i.categories)
            + opt_len(&i.event)
            + items(&i.response_types)
            + opt_len(&i.urgency)
            + opt_len(&i.severity)
            + opt_len(&i.certainty)
            + opt_len(&i.sender_name)
            + opt_len(&i.headline)
            + opt_len(&i.description)
            + opt_len(&i.instruction)
            + opt_len(&i.web)
            + pairs(&i.event_codes)
            + pairs(&i.parameters)
            + i.areas.iter().map(area).sum::<usize>()
    };
    size_of::<CapAlert>()
        + alert.identifier.len()
        + opt_len(&alert.sender)
        + opt_len(&alert.status)
        + opt_len(&alert.msg_type)
        + opt_len(&alert.scope)
        + opt_len(&alert.references)
        + alert.infos.iter().map(info).sum::<usize>()
}

/// An already-namespace-stripped element name (`quick_xml`'s `local_name()`
/// removes the prefix; since 0.42 it is already decoded `str`).
fn decode_name(name: &str) -> String {
    name.to_owned()
}

/// Append what a general entity reference stands for to the text buffer.
///
/// Up to quick-xml 0.37 the reader folded `&amp;` into the surrounding
/// `Event::Text` and `BytesText::unescape()` resolved it. Since 0.38 a
/// reference terminates the text event and arrives as its own
/// `Event::GeneralRef`, so a loop that only handles `Event::Text` silently
/// **drops** every `&`, `<` and `>` in a CAP headline or description — and
/// silently, because the document is still well-formed.
///
/// Numeric character references (`&#38;`, `&#x26;`) resolve directly. Of the
/// named ones, only the five XML predefined entities are meaningful without a
/// DTD; anything else is passed through in its original `&name;` form, which
/// is both closer to the source text and more debuggable than dropping it.
pub(crate) fn push_general_ref(text: &mut String, r: &BytesRef) {
    if let Ok(Some(c)) = r.resolve_char_ref() {
        text.push(c);
        return;
    }
    // Since quick-xml 0.42 the reference name is already decoded `str`.
    let name: &str = r.as_ref();
    match name {
        "amp" => text.push('&'),
        "lt" => text.push('<'),
        "gt" => text.push('>'),
        "apos" => text.push('\''),
        "quot" => text.push('"'),
        other => {
            text.push('&');
            text.push_str(other);
            text.push(';');
        }
    }
}

/// Apply `f` to the in-progress container if present.
fn set<T>(slot: &mut Option<T>, f: impl FnOnce(&mut T)) {
    if let Some(v) = slot.as_mut() {
        f(v);
    }
}

/// Push a non-empty trimmed value into a list field of the container.
fn push_if<T>(slot: &mut Option<T>, leaf: &str, f: impl FnOnce(&mut T, String)) {
    if let (Some(v), Some(s)) = (slot.as_mut(), some(leaf)) {
        f(v, s);
    }
}

/// `Some(trimmed)` for non-empty text, else `None`.
fn some(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Parse a CAP ISO 8601 timestamp (with timezone) to UTC.
fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(t)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Parse a CAP `<polygon>` (`lat,lon lat,lon …`) into a closed `[lon, lat]`
/// ring. Returns `None` if fewer than 3 distinct vertices survive validation
/// (degenerate ring), or if the vertex count exceeds [`MAX_POLYGON_VERTICES`] —
/// **rejected, not truncated**, since a truncated ring is a different (wrong)
/// polygon. The ring is closed defensively (first == last appended if missing),
/// matching `ds_core::Geometry::Polygon`'s closed-ring expectation.
pub fn parse_polygon(s: &str) -> Option<Vec<[f64; 2]>> {
    // Single pass. An invalid vertex (out-of-range / NaN / malformed token) is a
    // hard failure for the whole ring — dropping it would silently serve a
    // *different* polygon than the alert specified. Same stance as the
    // vertex-count cap: reject, don't reshape.
    let mut ring: Vec<[f64; 2]> = Vec::new();
    for pair in s.split_whitespace() {
        if ring.len() >= MAX_POLYGON_VERTICES {
            tracing::warn!(
                "cap: <polygon> exceeds {MAX_POLYGON_VERTICES} vertices — dropped (not truncated)"
            );
            return None;
        }
        match parse_lat_lon(pair) {
            Some(p) => ring.push(p),
            None => {
                tracing::warn!("cap: <polygon> has an invalid vertex '{pair}' — dropped");
                return None;
            }
        }
    }
    // Need ≥3 distinct vertices for an area; close defensively.
    if ring.len() < 3 {
        return None;
    }
    if ring.first() != ring.last() {
        ring.push(ring[0]);
    }
    // After closing, a valid ring has ≥4 points (3 distinct + repeat).
    if ring.len() < 4 {
        return None;
    }
    Some(ring)
}

/// Parse a CAP `<circle>` (`lat,lon radius`, radius in km) into centre + radius.
pub fn parse_circle(s: &str) -> Option<CapCircle> {
    let mut it = s.split_whitespace();
    let centre = it.next()?;
    let radius = it.next()?;
    let [lon, lat] = parse_lat_lon(centre)?;
    let radius_km: f64 = radius.parse().ok()?;
    if !radius_km.is_finite() || radius_km <= 0.0 {
        return None;
    }
    Some(CapCircle {
        lon,
        lat,
        radius_km,
    })
}

/// Parse one CAP `lat,lon` token into a validated `[lon, lat]` pair (**swapped**).
fn parse_lat_lon(token: &str) -> Option<[f64; 2]> {
    let (lat_s, lon_s) = token.split_once(',')?;
    let lat: f64 = lat_s.trim().parse().ok()?;
    let lon: f64 = lon_s.trim().parse().ok()?;
    if !lat.is_finite() || !lon.is_finite() {
        return None;
    }
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    Some([lon, lat])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
  <identifier>URN:TEST:1</identifier>
  <sender>test@example.org</sender>
  <sent>2026-06-15T10:00:00-00:00</sent>
  <status>Actual</status>
  <msgType>Alert</msgType>
  <scope>Public</scope>
  <info>
    <language>en-US</language>
    <category>Met</category>
    <event>Flood Warning</event>
    <responseType>Prepare</responseType>
    <urgency>Expected</urgency>
    <severity>Severe</severity>
    <certainty>Likely</certainty>
    <effective>2026-06-15T10:00:00-00:00</effective>
    <onset>2026-06-15T11:00:00-00:00</onset>
    <expires>2026-06-15T18:00:00-00:00</expires>
    <senderName>Test Weather Service</senderName>
    <headline>Flood Warning issued</headline>
    <description>Heavy rain.</description>
    <instruction>Move to higher ground.</instruction>
    <web>https://example.org/alert/1</web>
    <eventCode>
      <valueName>OET</valueName>
      <value>Rain; Flood</value>
    </eventCode>
    <parameter>
      <valueName>awareness_level</valueName>
      <value>2; yellow; Moderate</value>
    </parameter>
    <parameter>
      <valueName>impacts</valueName>
      <value>Roads may flood.</value>
    </parameter>
    <parameter>
      <valueName>impacts</valueName>
      <value>Cellars may flood.</value>
    </parameter>
    <area>
      <areaDesc>Test County</areaDesc>
      <polygon>60.0,24.0 60.0,25.0 61.0,25.0 61.0,24.0 60.0,24.0</polygon>
      <geocode>
        <valueName>UGC</valueName>
        <value>FIC001</value>
      </geocode>
    </area>
  </info>
</alert>"#;

    #[test]
    fn parses_full_alert() {
        let alerts = parse_document(SAMPLE).unwrap();
        assert_eq!(alerts.len(), 1);
        let a = &alerts[0];
        assert_eq!(a.identifier, "URN:TEST:1");
        assert_eq!(a.status.as_deref(), Some("Actual"));
        assert_eq!(a.msg_type.as_deref(), Some("Alert"));
        assert_eq!(a.infos.len(), 1);
        let i = &a.infos[0];
        assert_eq!(i.language.as_deref(), Some("en-US"));
        assert_eq!(i.event.as_deref(), Some("Flood Warning"));
        assert_eq!(i.severity.as_deref(), Some("Severe"));
        assert_eq!(i.categories, vec!["Met".to_string()]);
        assert_eq!(i.response_types, vec!["Prepare".to_string()]);
        assert!(i.onset.is_some() && i.expires.is_some());
        // valueName/value pairs at info level, in document order, repeats kept.
        assert_eq!(
            i.event_codes,
            vec![("OET".to_string(), "Rain; Flood".to_string())]
        );
        assert_eq!(
            i.parameters,
            vec![
                (
                    "awareness_level".to_string(),
                    "2; yellow; Moderate".to_string()
                ),
                ("impacts".to_string(), "Roads may flood.".to_string()),
                ("impacts".to_string(), "Cellars may flood.".to_string()),
            ]
        );
        assert_eq!(i.areas.len(), 1);
        let ar = &i.areas[0];
        assert_eq!(ar.area_desc.as_deref(), Some("Test County"));
        assert_eq!(ar.polygons.len(), 1);
        // The area's own pair element is untouched by the info-level ones.
        assert_eq!(ar.geocodes, vec![("UGC".to_string(), "FIC001".to_string())]);
    }

    #[test]
    fn entity_references_survive_with_surrounding_spacing() {
        // Regression guard for the quick-xml 0.38+ reader split (#584): an
        // entity reference terminates the text event and arrives as its own
        // `Event::GeneralRef`. A loop that handles only `Event::Text` drops the
        // `&` silently — the document stays well-formed, so nothing errors — and
        // per-event `trim_text` additionally eats the spaces on either side.
        let xml = r#"<alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
  <identifier>URN:TEST:2</identifier>
  <info>
    <headline>Wind &amp; Flood warning</headline>
    <description>Gusts &gt; 25 m/s, visibility &lt; 200 m &#8212; stay inside.</description>
    <web>https://example.org/a?x=1&amp;y=2</web>
    <area><areaDesc>K&#246;ping</areaDesc></area>
  </info>
</alert>"#;
        let alerts = parse_document(xml).unwrap();
        let i = &alerts[0].infos[0];
        assert_eq!(i.headline.as_deref(), Some("Wind & Flood warning"));
        assert_eq!(
            i.description.as_deref(),
            Some("Gusts > 25 m/s, visibility < 200 m — stay inside.")
        );
        assert_eq!(i.web.as_deref(), Some("https://example.org/a?x=1&y=2"));
        assert_eq!(i.areas[0].area_desc.as_deref(), Some("Köping"));
    }

    #[test]
    fn leaf_text_is_still_trimmed_without_reader_side_trim_text() {
        // Dropping `trim_text(true)` is only safe because every leaf is trimmed
        // whole at its closing tag. Pin that: pretty-printed CAP puts newlines
        // and indentation inside multi-line elements.
        let xml = r#"<alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
  <identifier>
      URN:TEST:3
  </identifier>
  <info>
    <headline>
      Spaced out
    </headline>
  </info>
</alert>"#;
        let alerts = parse_document(xml).unwrap();
        assert_eq!(alerts[0].identifier, "URN:TEST:3");
        assert_eq!(alerts[0].infos[0].headline.as_deref(), Some("Spaced out"));
    }

    #[test]
    fn unknown_entity_is_passed_through_not_dropped() {
        // Without a DTD an unrecognised general entity has no expansion. Keeping
        // the original `&name;` beats silently deleting a chunk of the headline.
        let xml = r#"<alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
  <identifier>URN:TEST:4</identifier>
  <info><headline>a &nbsp; b</headline></info>
</alert>"#;
        let alerts = parse_document(xml).unwrap();
        assert_eq!(alerts[0].infos[0].headline.as_deref(), Some("a &nbsp; b"));
    }

    #[test]
    fn polygon_swaps_lat_lon_and_closes() {
        // CAP lat,lon 60,24 → ds-core [lon,lat] [24,60].
        let ring = parse_polygon("60,24 60,25 61,25 61,24").unwrap();
        assert_eq!(ring[0], [24.0, 60.0]);
        assert_eq!(ring[1], [25.0, 60.0]);
        // Closed defensively (last == first even though input wasn't closed).
        assert_eq!(ring.first(), ring.last());
    }

    #[test]
    fn polygon_rejects_out_of_range_and_degenerate() {
        // An invalid vertex rejects the WHOLE ring — never reshaped by dropping
        // it. `91,24` (lat>90) among otherwise-valid vertices → None, not a
        // 4-vertex polygon.
        assert!(parse_polygon("91,24 60,25 61,25 61,24 60,24").is_none());
        assert!(parse_polygon("200,24 60,25").is_none());
        assert!(parse_polygon("60,24 60,25").is_none()); // only 2 vertices
        assert!(parse_polygon("60,24 NaN,25 61,25 61,24 60,24").is_none()); // NaN token
                                                                            // A fully-valid ring still parses.
        assert!(parse_polygon("60,24 60,25 61,25 61,24 60,24").is_some());
    }

    #[test]
    fn circle_parses_and_swaps() {
        let c = parse_circle("60.5,24.5 12.5").unwrap();
        assert_eq!(c.lon, 24.5);
        assert_eq!(c.lat, 60.5);
        assert_eq!(c.radius_km, 12.5);
        assert!(parse_circle("60.5,24.5 0").is_none()); // zero radius
        assert!(parse_circle("60.5,24.5").is_none()); // missing radius
    }

    #[test]
    fn handles_prefixed_namespace() {
        let xml = r#"<cap:alert xmlns:cap="urn:oasis:names:tc:emergency:cap:1.2">
          <cap:identifier>P1</cap:identifier>
          <cap:status>Actual</cap:status>
          <cap:info><cap:event>Storm</cap:event></cap:info>
        </cap:alert>"#;
        let alerts = parse_document(xml).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].identifier, "P1");
        assert_eq!(alerts[0].infos[0].event.as_deref(), Some("Storm"));
    }

    #[test]
    fn multiple_infos_and_areas() {
        let xml = r#"<alert xmlns="urn:oasis:names:tc:emergency:cap:1.2">
          <identifier>M1</identifier><status>Actual</status>
          <info><language>en</language><event>Heat</event>
            <area><areaDesc>A</areaDesc><polygon>0,0 0,1 1,1 1,0 0,0</polygon></area>
            <area><areaDesc>B</areaDesc><polygon>2,2 2,3 3,3 3,2 2,2</polygon></area>
          </info>
          <info><language>fr</language><event>Chaleur</event>
            <area><areaDesc>A</areaDesc><polygon>0,0 0,1 1,1 1,0 0,0</polygon></area>
          </info>
        </alert>"#;
        let alerts = parse_document(xml).unwrap();
        assert_eq!(alerts[0].infos.len(), 2);
        assert_eq!(alerts[0].infos[0].areas.len(), 2);
        assert_eq!(alerts[0].infos[1].language.as_deref(), Some("fr"));
    }

    #[test]
    fn non_cap_document_yields_no_alerts() {
        let atom =
            r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>x</title></entry></feed>"#;
        assert!(parse_document(atom).unwrap().is_empty());
    }

    /// One alert of one info: `identifier`, `sender`, a `description` and
    /// `areas` copies of `area`.
    fn doc(identifier: &str, sender: &str, description: &str, area: &str, areas: usize) -> String {
        format!(
            "<alert xmlns=\"urn:oasis:names:tc:emergency:cap:1.2\"><identifier>{identifier}\
             </identifier><sender>{sender}</sender><status>Actual</status><info><language>en\
             </language><event>Wind</event><description>{description}</description>{}</info>\
             </alert>",
            area.repeat(areas)
        )
    }

    fn rejected(xml: &str) -> String {
        match parse_document(xml) {
            Ok(alerts) => panic!("accepted a document of {} alert(s)", alerts.len()),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_long_description_copied_into_many_areas_is_rejected() {
        let long = "x".repeat(16 * 1024);
        // Every area record copies the description, so its areas multiply
        // it far past what the document holds.
        let err = rejected(&doc("A1", "s@x", &long, "<area></area>", 1_600));
        assert!(err.contains("budget"), "{err}");
        // The same text over a few areas, and as many areas with little
        // text, stay well inside the budget.
        assert_eq!(
            parse_document(&doc("A1", "s@x", &long, "<area></area>", 10)).unwrap()[0].infos[0]
                .areas
                .len(),
            10
        );
        assert_eq!(
            parse_document(&doc("A1", "s@x", "Gusts.", "<area></area>", 1_600)).unwrap()[0].infos
                [0]
            .areas
            .len(),
            1_600
        );
    }

    #[test]
    fn a_long_identity_is_rejected_and_charged_to_every_area() {
        let long = "x".repeat(16 * 1024);
        let err = rejected(&doc(&long, "s@x", "Gusts.", "<area></area>", 1));
        assert!(err.contains("<identifier> or <sender>"), "{err}");
        let err = rejected(&doc("A1", &long, "Gusts.", "<area></area>", 1));
        assert!(err.contains("<identifier> or <sender>"), "{err}");
        // An identity within its cap is still copied into every area
        // record's id, index keys and properties.
        let longest = "x".repeat(MAX_IDENTITY_BYTES);
        assert!(parse_document(&doc(&longest, "s@x", "Gusts.", "<area></area>", 10)).is_ok());
        let err = rejected(&doc(&longest, &longest, "Gusts.", "<area></area>", 3_000));
        assert!(err.contains("budget"), "{err}");
    }

    #[test]
    fn many_circles_are_rejected() {
        let circle = "<circle>60.1,24.9 5</circle>";
        let area = |circles: usize| format!("<area>{}</area>", circle.repeat(circles));
        let err = rejected(&doc(
            "C1",
            "s@x",
            "Gusts.",
            &area(MAX_SHAPES_PER_DOC + 1),
            1,
        ));
        assert!(err.contains("<circle>"), "{err}");
        // Spread over several areas they count the same.
        let err = rejected(&doc("C1", "s@x", "Gusts.", &area(1_001), 10));
        assert!(err.contains("<circle>"), "{err}");
        let alerts = parse_document(&doc("C1", "s@x", "Gusts.", &area(100), 2)).unwrap();
        assert_eq!(alerts[0].infos[0].areas[1].circles.len(), 100);
    }

    #[test]
    fn many_areas_are_rejected() {
        let err = rejected(&doc(
            "A1",
            "s@x",
            "",
            "<area></area>",
            MAX_AREAS_PER_DOC + 1,
        ));
        assert!(err.contains("<area>"), "{err}");
        // Over all the document's alerts, not per alert.
        let half = doc("A1", "s@x", "", "<area></area>", MAX_AREAS_PER_DOC / 2 + 1);
        let err = rejected(&format!("<feed>{half}{}</feed>", half.replace("A1", "A2")));
        assert!(err.contains("<area>"), "{err}");
    }

    /// A document nested past `MAX_DEPTH` is refused at the element that
    /// passes it, whatever its size; one at the limit still parses (#1614).
    #[test]
    fn nesting_is_capped() {
        // The alert is the last level but one, its identifier the last.
        let nested = |depth: usize| {
            let around = depth - 2;
            format!(
                "{}<alert><identifier>A1</identifier></alert>{}",
                "<x>".repeat(around),
                "</x>".repeat(around)
            )
        };
        assert_eq!(parse_document(&nested(MAX_DEPTH)).unwrap().len(), 1);
        let refused = parse_document(&nested(MAX_DEPTH + 1)).unwrap_err();
        assert!(refused.to_string().contains("deeper than 64"), "{refused}");
        // Only start tags: refused for its depth, not at its end.
        let refused = parse_document(&"<x>".repeat(1_000_000)).unwrap_err();
        assert!(refused.to_string().contains("deeper than 64"), "{refused}");
    }

    #[test]
    fn vertices_count_circles_as_their_ring() {
        let mut tally = Tally::default();
        for _ in 0..MAX_VERTICES_PER_DOC / MAX_POLYGON_VERTICES {
            tally.polygon(MAX_POLYGON_VERTICES).unwrap();
        }
        let err = tally.circle().unwrap_err();
        assert!(err.contains("vertices"), "{err}");
        let mut tally = Tally::default();
        tally
            .polygon(MAX_VERTICES_PER_DOC - CIRCLE_RING_VERTICES)
            .unwrap();
        tally.circle().unwrap();
        assert!(tally.polygon(4).is_err());
    }

    /// Each alert of a document fits the budget on its own too, so one
    /// restored alone from a state snapshot is kept whenever its document
    /// was accepted.
    #[test]
    fn each_alert_of_a_document_is_held_to_its_own_budget() {
        // `small` parses to a lot (its references are held, never copied),
        // `big` copies its description into 1 100 areas.
        let refs = format!(
            "<status>Actual</status><references>{}</references>",
            "r".repeat(200_000)
        );
        let small_xml = doc("S1", "s@x", "Gusts.", "<area></area>", 1)
            .replace("<status>Actual</status>", &refs);
        let big_xml = doc("B1", "s@x", &"x".repeat(8 * 1024), "<area></area>", 1_100);
        let small = parse_document(&small_xml).unwrap().remove(0);
        let mut big = parse_document(&doc("B1", "s@x", &"x".repeat(8 * 1024), "<area></area>", 1))
            .unwrap()
            .remove(0);
        big.infos[0].areas = vec![CapArea::default(); 1_100];
        // Together they would fit the document's budget, but `big` is over
        // its own.
        let derived = per_area_copy_bytes(&small, &small.infos[0])
            + 1_100 * per_area_copy_bytes(&big, &big.infos[0]);
        assert!(check_derived(derived, parsed_bytes(&small) + parsed_bytes(&big)).is_ok());
        assert!(check_budget(std::slice::from_ref(&small)).is_ok());
        let err = check_budget(&[small, big]).unwrap_err();
        assert!(err.contains("budget"), "{err}");
        let err = rejected(&format!("<feed>{small_xml}{big_xml}</feed>"));
        assert!(err.contains("budget"), "{err}");
    }

    /// Every shipped CAP document parses, deriving well under 1 % of its
    /// budget.
    #[test]
    fn shipped_documents_stay_far_inside_the_budget() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut seen = 0;
        for dir in [
            "tests/fixtures",
            "tests/wis2-fixtures",
            "../../testdata/cap",
        ] {
            for entry in std::fs::read_dir(root.join(dir)).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_none_or(|e| e != "xml") {
                    continue;
                }
                let xml = std::fs::read_to_string(&path).unwrap();
                let alerts =
                    parse_document(&xml).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                assert!(!alerts.is_empty(), "{}", path.display());
                let (derived, parsed) = measure(&alerts).unwrap();
                assert!(
                    derived * 100 < derived_budget(parsed),
                    "{}: {derived} derived bytes",
                    path.display()
                );
                seen += 1;
            }
        }
        assert!(seen >= 10, "found {seen} CAP documents");
    }
}
