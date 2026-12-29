use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::{Arc, LazyLock, OnceLock};

use crate::vertical::VerticalKind;

#[derive(Debug, Clone)]
pub struct Location {
    pub id: String,
    pub label: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// The locations an [`EdrEngine`](crate::edr_engine::EdrEngine) serves, in
/// its inventory order, with a lookup by id (#1083).
///
/// An engine builds it when it loads or refreshes its data and hands the same
/// `Arc` to every request from
/// [`EdrEngine::get_locations`](crate::edr_engine::EdrEngine::get_locations).
/// The API borrows from it: `/locations` pages are slices of it, and `items`,
/// GeoJSON naming and the unknown-id check of a location list look ids up
/// with [`Self::by_id`]. Nothing per request copies the list. It dereferences
/// to the `[Location]` slice.
///
/// The id lookup is the list's indices sorted by id, searched by bisection:
/// one `usize` per location, not a second copy of every id. When ids repeat,
/// [`Self::by_id`] finds the first in inventory order. The lookup by exact
/// coordinates ([`Self::at`]), which names a station engine's coverages, is
/// built on its first use and kept with the snapshot, so it too is built
/// once per load or refresh, never per request.
///
/// Deliberately not `Clone`: a copy of the list is what this type removes.
/// Share the `Arc`.
#[derive(Debug, Default)]
pub struct LocationSnapshot {
    locations: Vec<Location>,
    /// Indices into `locations`, ordered by id; equal ids keep inventory
    /// order.
    id_order: Vec<usize>,
    /// Index into `locations` of the one location at each point, `None` for
    /// a point several share; built by the first lookup.
    by_point: OnceLock<HashMap<(u64, u64), Option<usize>>>,
}

/// Hash key of a coordinate pair; `-0.0` and `0.0` are one point.
fn point_key(x: f64, y: f64) -> (u64, u64) {
    ((x + 0.0).to_bits(), (y + 0.0).to_bits())
}

impl LocationSnapshot {
    /// Index `locations`, keeping their order. O(n log n): build it at load
    /// or refresh time, never per request.
    pub fn new(locations: Vec<Location>) -> Self {
        let mut id_order: Vec<usize> = (0..locations.len()).collect();
        // Stable, so equal ids stay in inventory order and `by_id` finds the
        // first of them.
        id_order.sort_by(|&a, &b| locations[a].id.cmp(&locations[b].id));
        Self {
            locations,
            id_order,
            by_point: OnceLock::new(),
        }
    }

    /// The one shared empty snapshot, for an engine without locations: an
    /// `Arc` clone, no allocation.
    pub fn empty() -> Arc<Self> {
        static EMPTY: LazyLock<Arc<LocationSnapshot>> = LazyLock::new(Default::default);
        Arc::clone(&EMPTY)
    }

    /// The locations in inventory order.
    pub fn as_slice(&self) -> &[Location] {
        &self.locations
    }

    /// The location with this id, the first in inventory order when ids
    /// repeat. O(log n), no allocation.
    pub fn by_id(&self, id: &str) -> Option<&Location> {
        let at = self
            .id_order
            .partition_point(|&i| self.locations[i].id.as_str() < id);
        let location = &self.locations[*self.id_order.get(at)?];
        (location.id == id).then_some(location)
    }

    /// Whether a location has this id. O(log n), no allocation.
    pub fn contains(&self, id: &str) -> bool {
        self.by_id(id).is_some()
    }

    /// The one location at exactly longitude `x`, latitude `y`: `None` when
    /// no location, or more than one, is there. The point index is built by
    /// the first call, O(n), and kept for the snapshot's life, so later
    /// calls, from any request, are O(1).
    pub fn at(&self, x: f64, y: f64) -> Option<&Location> {
        let i = (*self.by_point().get(&point_key(x, y))?)?;
        self.locations.get(i)
    }

    /// Whether more than one location is at exactly longitude `x`, latitude
    /// `y`, where [`Self::at`] names none. The same index, O(1).
    pub fn is_shared(&self, x: f64, y: f64) -> bool {
        matches!(self.by_point().get(&point_key(x, y)), Some(None))
    }

    fn by_point(&self) -> &HashMap<(u64, u64), Option<usize>> {
        self.by_point.get_or_init(|| {
            let mut by_point: HashMap<(u64, u64), Option<usize>> =
                HashMap::with_capacity(self.locations.len());
            for (i, loc) in self.locations.iter().enumerate() {
                if !(loc.longitude.is_finite() && loc.latitude.is_finite()) {
                    continue;
                }
                by_point
                    .entry(point_key(loc.longitude, loc.latitude))
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(i));
            }
            by_point
        })
    }
}

impl crate::heap::HeapSize for LocationSnapshot {
    /// The locations and the id order; the point index too once a request
    /// built it.
    fn heap_size(&self) -> usize {
        use crate::heap::HeapSize;
        self.locations.heap_size()
            + self.id_order.heap_size()
            + self.by_point.get().map_or(0, HeapSize::heap_size)
    }
}

impl Deref for LocationSnapshot {
    type Target = [Location];

    fn deref(&self) -> &[Location] {
        &self.locations
    }
}

/// A vertical coordinate carried by a domain: the kind of level plus the
/// concrete level values selected for this coverage.
#[derive(Debug, Clone)]
pub struct VerticalCoord {
    pub kind: VerticalKind,
    pub values: Vec<f64>,
}

#[derive(Debug, Clone)]
pub enum DomainDescription {
    /// A single point at a single (optional) time — one scattered event,
    /// e.g. a lightning strike. An events query returns a
    /// `CoverageResponse::Collection` of these, one coverage per event.
    /// The CoverageJSON `Point` domain allows only single-value axes, so
    /// `z`, when present, must carry exactly one level.
    Point {
        x: f64,
        y: f64,
        t: Option<DateTime<Utc>>,
        z: Option<VerticalCoord>,
    },
    /// A time series at a single point (x, y fixed, t varies). `z`, when
    /// present, pins the series to a single vertical level.
    PointSeries {
        x: f64,
        y: f64,
        t: Vec<DateTime<Utc>>,
        z: Option<VerticalCoord>,
    },
    /// A regular grid, optionally with time and vertical dimensions.
    Grid {
        x: Vec<f64>,
        y: Vec<f64>,
        t: Option<Vec<DateTime<Utc>>>,
        z: Option<VerticalCoord>,
        /// `Some` only when the grid's cells are coarser than its source's:
        /// an EDR area answer fitted to the value budget
        /// ([`crate::feature::QueryPolygon::fit_grid`], #1436). `None` for
        /// a grid at native resolution and for every other grid. Boxed, so
        /// the rare member does not grow every `QueryResult` moved through
        /// a `CoverageResponse`.
        coarsened: Option<Box<GridResolution>>,
    },
    /// A vertical profile at a single point and time (x, y, t fixed, z varies).
    VerticalProfile {
        x: f64,
        y: f64,
        t: Option<DateTime<Utc>>,
        z: VerticalCoord,
    },
    /// A vertical cross-section along a path: the CoverageJSON `Section`
    /// domain. `nodes` carries one `(time, longitude, latitude)` tuple
    /// per along-path output column and is serialised as the mandatory
    /// composite axis with `coordinates: ["t", "x", "y"]`; `z` carries
    /// the vertical levels. The ndarray range shape is `[N_nodes, N_z]`.
    ///
    /// `coverage_floor`, when present, is one value per node: the height
    /// (in `z`'s unit, metres above the antenna for radar) of the lowest
    /// surveyed beam at that node's ground distance. Below the floor the
    /// volume is *unobserved* — not "no echo" (#514). Length must equal
    /// `nodes.len()`; values are raw (may dip below 0 near the radar or
    /// exceed the `z` axis top far out).
    Section {
        nodes: Vec<(DateTime<Utc>, f64, f64)>,
        z: VerticalCoord,
        coverage_floor: Option<Vec<f64>>,
    },
    /// Values sampled along a path through space and time: the CoverageJSON
    /// `Trajectory` domain (#926). `nodes` carries one `(time, longitude,
    /// latitude)` tuple per sample, serialised as the mandatory composite
    /// axis; the range shape is `[nodes.len()]` over axis `composite`.
    ///
    /// At most one of the two vertical fields is set. `node_z` gives every
    /// node its own level (`values.len() == nodes.len()`), which puts `z`
    /// into the composite tuples (`["t", "x", "y", "z"]`); `z` is one level
    /// the whole path shares, a single-valued `z` axis beside the
    /// composite one. Composite tuples must be unique (CoverageJSON
    /// `uniqueItems`).
    Trajectory {
        nodes: Vec<(DateTime<Utc>, f64, f64)>,
        node_z: Option<VerticalCoord>,
        z: Option<VerticalCoord>,
    },
}

/// The cell size of a grid coarsened past its source's (#1436), as
/// `[dx, dy]` in degrees of the grid's CRS84 `x` and `y` axes: `native` is
/// the source's cell size as the engine measures it in degrees (a projected
/// grid's mean), `served` the grid's own. EDR writes it as the domain's
/// `meteocore:resolution` member, so a client knows the cells are not
/// native ones.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridResolution {
    pub native: [f64; 2],
    pub served: [f64; 2],
}

#[derive(Debug, Clone)]
pub struct ParameterDescription {
    pub label: String,
    pub unit: String,
    pub observed_property: String,
    /// CF standard name of the observed property (`air_temperature`), only
    /// when the source asserts one — a CF `standard_name` attribute. `None`
    /// when unknown; never guessed from the parameter name. The EDR layer
    /// publishes it as the NERC vocabulary URI in `observedProperty.id`.
    pub standard_name: Option<String>,
}

/// An EDR engine's parameter descriptions by name, iterated in name order:
/// the map [`EdrEngine::get_parameter_descriptions`] shares behind an `Arc`
/// (#1500). An engine builds it when its parameters change and every
/// request reads that one map, so collection metadata neither copies nor
/// sorts it.
///
/// [`EdrEngine::get_parameter_descriptions`]: crate::edr_engine::EdrEngine::get_parameter_descriptions
pub type ParameterDescriptions = BTreeMap<String, ParameterDescription>;

#[derive(Debug, Clone)]
pub struct NdArray {
    pub shape: Vec<usize>,
    pub axis_names: Vec<String>,
    pub values: Vec<Option<f64>>,
    /// The precision `values` carry, from the source's metadata (#1341).
    pub precision: ValuePrecision,
}

/// The precision a range's values carry: what the source stores, never
/// guessed from a parameter name (#1341). EDR and WMS GetFeatureInfo write
/// each value in the shortest form that reads back as the same number at
/// this precision ([`RangeValue`]), so an `f32` field is not written with
/// the 16–17 digits of its `f64` widening.
///
/// A value computed from others (interpolated, unit-converted, derived)
/// carries no more than its inputs: the coarsest of theirs, `.min()`.
/// Values of different sources joined into one range (a `datetime` list's
/// steps) keep the finest, `.max()`, so none loses digits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValuePrecision {
    /// Single precision: `f32` samples and values computed from them.
    F32,
    /// Double precision: `f64` sources (a database's `double precision`,
    /// numbers parsed from text), and the default.
    #[default]
    F64,
}

/// One range value at the precision its range carries (#1341): what EDR
/// (CoverageJSON, GeoJSON, CSV) and WMS GetFeatureInfo write, so the two
/// answer a point with the same number. An `f32` range's value is narrowed
/// to `f32`, whose shortest text, `10.531`, reads back as the same `f32`;
/// its `f64` widening would print `10.530998535156414`. A value `f32` cannot
/// hold (beyond its range, or nonzero under its smallest step) keeps its
/// `f64` form.
///
/// It serialises as a JSON number, `serialize_f32` or `serialize_f64`, and
/// displays as Rust's shortest round-trip text of the same `f32` or `f64`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeValue {
    F32(f32),
    F64(f64),
}

impl RangeValue {
    /// `value` at `precision`; `None` for a missing or non-finite value,
    /// which JSON writes as `null`, never `0`, which would read as a genuine
    /// zero.
    pub fn new(value: Option<f64>, precision: ValuePrecision) -> Option<Self> {
        let value = value.filter(|v| v.is_finite())?;
        Some(match precision {
            ValuePrecision::F32 => {
                let narrowed = value as f32;
                if narrowed.is_finite() && (narrowed != 0.0 || value == 0.0) {
                    Self::F32(narrowed)
                } else {
                    Self::F64(value)
                }
            }
            ValuePrecision::F64 => Self::F64(value),
        })
    }
}

impl serde::Serialize for RangeValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::F32(v) => serializer.serialize_f32(v),
            Self::F64(v) => serializer.serialize_f64(v),
        }
    }
}

impl std::fmt::Display for RangeValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::F32(v) => v.fmt(f),
            Self::F64(v) => v.fmt(f),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub domain: DomainDescription,
    pub parameters: HashMap<String, ParameterDescription>,
    pub ranges: HashMap<String, NdArray>,
}

/// Result of an EDR position / area / location query — either a single
/// coverage (e.g. a Grid) or a collection of coverages (e.g. one PointSeries
/// per station, or one VerticalProfile per timestep).
#[derive(Debug, Clone)]
pub enum CoverageResponse {
    /// A single coverage.
    Single(QueryResult),
    /// Multiple coverages, serialised as a CoverageJSON `CoverageCollection`.
    Collection(Vec<QueryResult>),
}

impl CoverageResponse {
    /// This position answer's coverages at another point, every value null:
    /// what a point of a MULTIPOINT outside the collection's area answers
    /// beside one inside it (#809).
    pub fn nulls_at(&self, lon: f64, lat: f64) -> Self {
        let nulls = |coverage: &QueryResult| {
            let mut domain = coverage.domain.clone();
            match &mut domain {
                DomainDescription::Point { x, y, .. }
                | DomainDescription::PointSeries { x, y, .. }
                | DomainDescription::VerticalProfile { x, y, .. } => (*x, *y) = (lon, lat),
                // Not a position's domain.
                DomainDescription::Grid { .. }
                | DomainDescription::Section { .. }
                | DomainDescription::Trajectory { .. } => {}
            }
            QueryResult {
                domain,
                parameters: coverage.parameters.clone(),
                ranges: coverage
                    .ranges
                    .iter()
                    .map(|(name, range)| {
                        let range = NdArray {
                            shape: range.shape.clone(),
                            axis_names: range.axis_names.clone(),
                            values: vec![None; range.values.len()],
                            precision: range.precision,
                        };
                        (name.clone(), range)
                    })
                    .collect(),
            }
        };
        match self {
            Self::Single(coverage) => Self::Single(nulls(coverage)),
            Self::Collection(coverages) => Self::Collection(coverages.iter().map(nulls).collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(id: &str, label: &str) -> Location {
        Location {
            id: id.into(),
            label: label.into(),
            latitude: 60.0,
            longitude: 25.0,
        }
    }

    #[test]
    fn keeps_inventory_order_and_finds_every_id() {
        let ids = ["s2", "a", "Ä", "s10", "", "s1", "b c"];
        let snapshot = LocationSnapshot::new(ids.iter().map(|id| loc(id, id)).collect());
        let listed: Vec<&str> = snapshot.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(listed, ids, "the slice is the inventory order");
        assert_eq!(snapshot.as_slice().len(), ids.len());
        for id in ids {
            assert_eq!(snapshot.by_id(id).map(|l| l.id.as_str()), Some(id));
            assert!(snapshot.contains(id));
        }
        for missing in ["s", "s3", "A", "a ", "zzz", "b"] {
            assert!(snapshot.by_id(missing).is_none(), "{missing:?}");
            assert!(!snapshot.contains(missing));
        }
    }

    /// A coverage is named by the one location at its exact point; a shared
    /// point names none, `-0.0` is `0.0`, and the index is built once per
    /// snapshot.
    #[test]
    fn at_finds_the_one_location_at_a_point() {
        let at = |id: &str, x: f64, y: f64| Location {
            id: id.into(),
            label: id.into(),
            latitude: y,
            longitude: x,
        };
        let snapshot = LocationSnapshot::new(vec![
            at("a", 25.0, 60.0),
            at("b", 0.0, 0.0),
            at("c", 24.5, 61.0),
            at("d", 24.5, 61.0),
            at("nan", f64::NAN, 61.0),
        ]);
        assert_eq!(snapshot.at(25.0, 60.0).map(|l| l.id.as_str()), Some("a"));
        assert_eq!(snapshot.at(-0.0, 0.0).map(|l| l.id.as_str()), Some("b"));
        assert!(snapshot.at(24.5, 61.0).is_none(), "two share the point");
        assert!(snapshot.at(60.0, 25.0).is_none(), "axes are not swapped");
        assert!(snapshot.is_shared(24.5, 61.0));
        assert!(!snapshot.is_shared(25.0, 60.0), "one location");
        assert!(!snapshot.is_shared(60.0, 25.0), "no location");
        assert!(snapshot.at(f64::NAN, 61.0).is_none());
        let index = snapshot.by_point.get().expect("built by the first call");
        assert!(std::ptr::eq(
            index,
            snapshot.by_point.get().expect("kept with the snapshot")
        ));
    }

    #[test]
    fn a_repeated_id_finds_its_first_location() {
        let snapshot = LocationSnapshot::new(vec![
            loc("b", "first b"),
            loc("a", "a"),
            loc("b", "second b"),
            loc("b", "third b"),
        ]);
        assert_eq!(snapshot.by_id("b").unwrap().label, "first b");
        assert_eq!(snapshot.len(), 4, "the list keeps every entry");
    }

    #[test]
    fn empty_is_one_shared_snapshot() {
        let (a, b) = (LocationSnapshot::empty(), LocationSnapshot::empty());
        assert!(a.is_empty());
        assert!(a.by_id("").is_none());
        assert!(Arc::ptr_eq(&a, &b), "no allocation per call");
    }

    /// #1341: an `f32` range's value is the `f32` nearest it, shown as its
    /// shortest text; an `f64` range's is unchanged; what `f32` cannot hold
    /// keeps its `f64` form; missing and non-finite values are `None`.
    #[test]
    fn range_values_take_their_range_precision() {
        use ValuePrecision::{F32, F64};
        let celsius = f64::from(283.681_f32) - 273.15;
        assert_eq!(celsius.to_string(), "10.530999755859398");
        let narrowed = RangeValue::new(Some(celsius), F32).unwrap();
        assert_eq!(narrowed, RangeValue::F32(celsius as f32));
        assert_eq!(narrowed.to_string(), "10.531");
        let kept = RangeValue::new(Some(celsius), F64).unwrap();
        assert_eq!(kept, RangeValue::F64(celsius));
        assert_eq!(kept.to_string(), "10.530999755859398");
        for value in [1e300, -1e300, 1e-300] {
            assert_eq!(
                RangeValue::new(Some(value), F32),
                Some(RangeValue::F64(value))
            );
        }
        assert_eq!(
            RangeValue::new(Some(-0.0), F32),
            Some(RangeValue::F32(-0.0))
        );
        for precision in [F32, F64] {
            for value in [None, Some(f64::NAN), Some(f64::INFINITY)] {
                assert_eq!(RangeValue::new(value, precision), None);
            }
        }
    }
}
