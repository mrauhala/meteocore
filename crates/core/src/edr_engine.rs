use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::cube::CubeResolution;
use crate::error::DataServerError;
use crate::feature::{Bbox, DatetimeInterval, Feature};
use crate::instances::RunInfo;
use crate::model::{
    CoverageResponse, Location, LocationSnapshot, ParameterDescription, ParameterDescriptions,
};
use crate::vertical::VerticalDimension;

/// A predicate over [`EdrEngine::get_locations`] entries: `true` keeps the
/// location in a `/locations?datetime=` list (#932). It may hold a read
/// guard on the engine's index for as long as it lives.
pub type LocationFilter<'a> = Box<dyn Fn(&Location) -> bool + 'a>;

pub trait EdrEngine: Send + Sync {
    /// The locations this engine serves, in its inventory order: the
    /// `/locations` list, and the ids [`Self::query_location`] answers.
    ///
    /// **O(1)** (Critical Rule 10, #1083): return a clone of the `Arc` the
    /// engine built when it loaded or last refreshed its data, never a list
    /// built per call. The API reads it on every `/locations` and `items`
    /// request, every station GeoJSON or CSV query, and an unknown id of a
    /// location list, and borrows from it: pages are slices, ids are looked
    /// up with [`LocationSnapshot::by_id`]. An engine whose locations change
    /// at runtime builds a new snapshot when they change and swaps it in; a
    /// request holding the old one keeps it alive until it finishes. An
    /// engine without locations returns [`LocationSnapshot::empty`].
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError>;

    /// The `datetime` filter of the `/locations` list (#932): a predicate
    /// that is `true` for a location with at least one observation inside
    /// one of `intervals`, both ends included and an open end unbounded.
    /// That is the rule station `FeatureEngine`s apply to `datetime` (#682),
    /// so share their code: `/locations` and `/items` must list the same
    /// stations. A `datetime` list arrives as one instant interval
    /// (`start == end`) per element, each matched exactly; no interval is
    /// reversed.
    ///
    /// The API builds it once per request on the EDR query executor, after
    /// [`Self::get_locations`], and calls it for every listed location: read
    /// in-memory indexes only, no storage or database I/O.
    ///
    /// Default `None`: the engine cannot tell when a location has data, and
    /// the API answers `datetime` with a 400 rather than an unfiltered list.
    fn location_time_filter<'a>(
        &'a self,
        _intervals: &'a [DatetimeInterval],
    ) -> Option<LocationFilter<'a>> {
        None
    }

    /// The forecast model runs this engine exposes as OGC API - EDR
    /// *instances*, ascending by reference time (latest last). The EDR
    /// `/instances` list sorts them newest first itself; engines keep this
    /// order.
    ///
    /// Default: empty — the engine has no model-run concept and exposes only a
    /// single time axis (observations, analyses, a single forecast). Forecast
    /// engines (GRIB, QueryData, …) override this, building the list with
    /// [`crate::instances::build_instances`]. When non-empty, the `reference_time`
    /// argument on the query methods selects a run (`None` ⇒ the latest).
    fn get_instances(&self) -> Vec<RunInfo> {
        Vec::new()
    }

    /// Whether this engine exposes any model runs, **O(1)** from a snapshot.
    ///
    /// Hot metadata paths (`/api`, `/collections/{id}`) only need to know
    /// *whether* a collection has instances to gate the instances links — they
    /// must not clone the whole [`Self::get_instances`] `Vec` (with every run's
    /// valid times) per request. Forecast engines override this with a cheap
    /// "is the run map non-empty" check.
    ///
    /// The default delegates to `get_instances`, which is acceptable precisely
    /// because the engines that take the default are the **non-forecast** ones —
    /// their `get_instances` returns an empty `Vec` (a no-op allocation, no valid
    /// times cloned). Any engine whose `get_instances` is non-trivial MUST
    /// override this.
    fn has_instances(&self) -> bool {
        // NOTE: forecast engines MUST override this — the default clones
        // `Vec<RunInfo>` (with every run's valid times), acceptable only for the
        // non-forecast engines that take it (where `get_instances` is `Vec::new()`).
        // Not enforceable at compile time; see the doc above.
        !self.get_instances().is_empty()
    }

    /// Look up a single model run by reference time, or `None` if absent.
    ///
    /// The instance-metadata endpoint needs exactly one run; the default
    /// builds the full list and filters, but forecast engines override this to
    /// build only the requested run's [`RunInfo`] (a direct catalog lookup),
    /// avoiding the clone of every other run's valid times.
    fn find_instance(&self, reference_time: DateTime<Utc>) -> Option<RunInfo> {
        self.get_instances()
            .into_iter()
            .find(|r| r.reference_time == reference_time)
    }

    /// The reference times of [`Self::get_instances`], ascending: the run
    /// axis without any run's valid times (#1006). The instances list sorts
    /// them newest first before paging.
    ///
    /// Only the instances list reads it, to count and page the runs
    /// ([`crate::time_axis::is_long`]), then builds just the page's runs
    /// with [`Self::find_instance`]; collection metadata never does. An
    /// archive can keep thousands of runs, so forecast engines override this
    /// with the keys of their run map: one timestamp copied per run, never a
    /// run's valid times. The default derives it from `get_instances`, which
    /// costs nothing on the non-forecast engines that take it.
    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        self.get_instances()
            .into_iter()
            .map(|r| r.reference_time)
            .collect()
    }

    /// The newest run's reference time, the last of
    /// [`Self::instance_reference_times`]; `None` without runs. **O(1)**
    /// from a snapshot: every EDR data query reads it for its
    /// `Cache-Control` (#1500). A run is published before all its steps
    /// are in, and a later run covers valid times from its reference time
    /// on, so the newest run's answers, and a latest-run window ending at
    /// or after its reference time, can still change.
    ///
    /// The default derives it from [`Self::instance_reference_times`],
    /// which costs nothing on the non-forecast engines that take it. An
    /// engine that overrides that method overrides this one with the last
    /// key of its run map, and a wrapper forwards it.
    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        // NOTE: forecast engines MUST override this, as `has_instances`:
        // the default copies every run's reference time per call.
        self.instance_reference_times().last().copied()
    }

    /// Execute a query for a named location.
    ///
    /// `z` selects vertical levels: `None` returns every level (a profile),
    /// `Some([v])` pins one level, `Some([v1, v2, …])` selects several.
    /// The EDR layer sends a list in the order of
    /// [`Self::get_vertical_extent`]'s levels, each once, and an engine
    /// matching it against its own levels answers in that order too
    /// ([`crate::vertical::in_axis_order`], #1434: a CoverageJSON axis is
    /// monotonic). Engines with no vertical dimension never see one: the
    /// EDR layer ignores a `z` sent to a collection without a vertical
    /// extent (EDR 1.2 `/req/edr/z-response` A).
    ///
    /// `reference_time` selects a forecast model run (see [`Self::get_instances`]):
    /// `None` ⇒ the latest run (the default and only behaviour for non-forecast
    /// engines, which ignore it).
    fn query_location(
        &self,
        location_id: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError>;

    fn get_parameters(&self) -> Vec<String>;

    /// Each parameter's label, unit and observed property, by name: the
    /// collection's `parameter_names`, the HTML query forms and the preview's
    /// parameter lists.
    ///
    /// **O(1)** (Critical Rule 10, #1500): return a clone of the `Arc` the
    /// engine built when its parameters last changed (at load, or by the poll
    /// or catalog swap that changed them), never a map built per call. Every
    /// `/collections` and `/collections/{id}` request reads it, once per
    /// collection. A wrapper that adds parameters (`ds_core::derive::Derived`)
    /// builds its own map again only when the wrapped engine's `Arc` or its
    /// own plan changes.
    ///
    /// The default builds the map from [`Self::get_parameters`] on every
    /// call, with empty units: for test engines. Every serving engine MUST
    /// override it.
    fn get_parameter_descriptions(&self) -> Arc<ParameterDescriptions> {
        // NOTE: serving engines MUST override this, as `has_instances`: the
        // default allocates a map per call.
        Arc::new(
            self.get_parameters()
                .into_iter()
                .map(|name| {
                    let desc = ParameterDescription {
                        label: name.replace('_', " "),
                        unit: String::new(),
                        observed_property: name.clone(),
                        standard_name: None,
                    };
                    (name, desc)
                })
                .collect(),
        )
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)>;

    /// Returns the individual timesteps available for querying.
    /// Used in EDR collection metadata to advertise available times to clients.
    /// Default: None (only interval is shown). Override for engines with
    /// non-uniform time steps (e.g., GRIB forecasts with 3h/6h steps).
    fn get_available_times(&self) -> Option<Vec<DateTime<Utc>>> {
        None
    }

    /// The timesteps of one parameter, when a collection's parameters are
    /// not all available at the same times (a satellite collection whose
    /// products land minutes apart). The collection's temporal extent stays
    /// the union; this is advertised as the parameter's own
    /// `extent.temporal` in `parameter_names` (EDR 1.1 allows a
    /// per-parameter extent). Default `None`: every collection time.
    fn get_parameter_available_times(&self, parameter: &str) -> Option<Vec<DateTime<Utc>>> {
        let _ = parameter;
        None
    }

    /// The distinct instants a station collection holds observations at,
    /// ascending: a station grid over it without a `cadence` takes them as
    /// its analysis times (#1206). `None` when the engine cannot list them
    /// (a database source). **O(1)**: an `Arc` of a snapshot.
    ///
    /// Read by the station grid alone, never published: unlike
    /// [`Self::get_available_times`], which the API layers advertise as the
    /// collection's temporal `values`, a station store can hold thousands of
    /// irregular report instants.
    fn observation_instants(&self) -> Option<Arc<[DateTime<Utc>]>> {
        None
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]>;

    /// Returns the collection's vertical axis, when it has one.
    /// Default: None (the collection has no vertical dimension).
    fn get_vertical_extent(&self) -> Option<VerticalDimension> {
        None
    }

    /// Returns the EDR query types this engine supports.
    /// Default: `["locations"]`. Override for engines that support position, area, etc.
    fn supported_query_types(&self) -> Vec<String> {
        vec!["locations".to_string()]
    }

    /// Whether this engine's results are time series at its named locations
    /// (stations): every `locations`, `position`, `radius` and `area` result
    /// is a `PointSeries`, or a collection of them, with no `z`, at the
    /// coordinates of a location [`Self::get_locations`] lists. The EDR layer
    /// then also encodes the point queries as EDR GeoJSON, one feature per
    /// location (#929), and those and `area` as CSV, one row per location,
    /// time and parameter (#1066). **O(1)**: it is read per metadata request.
    ///
    /// Default `false`: gridded and polar results are coverages, not
    /// features, and keep CoverageJSON only.
    fn serves_station_series(&self) -> bool {
        false
    }

    /// Whether this engine samples an `area` / `radius` answer onto a CRS84
    /// grid fitted to the value budget
    /// ([`crate::feature::QueryPolygon::fit_grid`], #1436): native
    /// resolution while it fits, evenly coarser past it, the `Grid`
    /// domain's `coarsened` saying so. The collection's `data_queries` tell
    /// clients. **O(1)**: it is read per metadata request.
    ///
    /// Default `false`: station series, and grids answered at their native
    /// cells and refused past the budget (GRIB, GeoTIFF).
    fn coarsens_areas(&self) -> bool {
        false
    }

    /// The radius query that answers an EDR item which is not one of
    /// [`Self::get_locations`], such as a tracked storm cell (#970): its
    /// EDR GeoJSON `edrqueryendpoint` is this circle around the item's
    /// point, and its `datetime` the instant given here. `feature` is the
    /// item as this collection's `FeatureEngine` served it. Only a
    /// collection that advertises `"radius"` uses it.
    ///
    /// Default `None`: such an item names a position query at its point
    /// where the collection answers one, else the collection.
    fn item_radius(&self, feature: &Feature) -> Option<ItemRadius> {
        let _ = feature;
        None
    }

    /// Execute an area query within the given bounding box / polygon.
    /// Default implementation returns an error.
    fn query_area(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let _ = (coords, datetime, parameters, z, reference_time);
        Err(DataServerError::InvalidParameter(
            "Area query not supported by this engine".into(),
        ))
    }

    /// Execute a radius query: everything within `within_m` metres of the
    /// WKT `POINT(lon lat)` in `coords`.
    ///
    /// The default turns the circle into a 64-vertex geodesic `POLYGON`
    /// ([`crate::feature::radius_polygon_wkt`]) and delegates to
    /// [`Self::query_area`], so any engine that answers area queries
    /// answers radius queries with the same semantics: every gridded engine
    /// masks cells whose centre falls outside the polygon to null (a
    /// CoverageJSON `Grid` stays rectangular, so the domain is the circle's
    /// bbox with a null rim), and the station engines test each point
    /// (#671). Override only for a native circle predicate (e.g.
    /// `ST_DWithin`). Advertise `"radius"` in
    /// [`Self::supported_query_types`] wherever `"area"` is.
    fn query_radius(
        &self,
        coords: &str,
        within_m: f64,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let (lat, lon) = crate::feature::parse_point_coords(coords)?;
        let polygon = crate::feature::radius_polygon_wkt(lon, lat, within_m)?;
        self.query_area(&polygon, datetime, parameters, z, reference_time)
    }

    /// Execute a position query at the given coordinates.
    /// Default implementation returns an error.
    fn query_position(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let _ = (coords, datetime, parameters, z, reference_time);
        Err(DataServerError::InvalidParameter(
            "Position query not supported by this engine".into(),
        ))
    }

    /// Query validated POINT strings in input order. Engines may override this
    /// to sample all coordinates from each field before releasing it. Emit one
    /// response per point; stop immediately when the consumer rejects a result
    /// (for example, because the combined response exceeds its value budget).
    ///
    /// A point outside the collection's area answers null, and all of them
    /// outside is the 404 of one ([`crate::footprint`], #809). The default
    /// asks [`Self::query_position`] for each: one that is `LocationNotFound`
    /// takes the coverages of a point that answered, at its own coordinates,
    /// every value null. A station collection
    /// ([`Self::serves_station_series`]) leaves such a point out instead: its
    /// coverages are its stations', and the point has none.
    fn query_positions(
        &self,
        points: &[String],
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
        emit: &mut dyn FnMut(CoverageResponse) -> Result<(), DataServerError>,
    ) -> Result<(), DataServerError> {
        let fill = !self.serves_station_series();
        // The points without data ahead of the first that answers wait for
        // its coverages to take their shape.
        let mut waiting: Vec<(f64, f64)> = Vec::new();
        let mut shape: Option<CoverageResponse> = None;
        let mut answered = false;
        let mut no_data = None;
        for point in points {
            crate::deadline::check()?;
            match self.query_position(point, datetime, parameters, z, reference_time) {
                Ok(response) => {
                    answered = true;
                    for (lon, lat) in waiting.drain(..) {
                        emit(response.nulls_at(lon, lat))?;
                    }
                    if fill && shape.is_none() && points.len() > 1 {
                        shape = Some(response.nulls_at(0.0, 0.0));
                    }
                    emit(response)?;
                }
                Err(error @ DataServerError::LocationNotFound(_)) => {
                    no_data.get_or_insert(error);
                    if fill {
                        let (lat, lon) = crate::feature::parse_point_coords(point)?;
                        match &shape {
                            Some(shape) => emit(shape.nulls_at(lon, lat))?,
                            None => waiting.push((lon, lat)),
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        match no_data {
            Some(error) if !answered => Err(error),
            _ => Ok(()),
        }
    }

    /// Execute a cube query (OGC API - EDR `cube`, #925): every selected
    /// parameter over the CRS84 `bbox` (`west > east` crosses the
    /// antimeridian), at the `z` levels (`None` ⇒ every level; the API has
    /// already expanded an interval against [`Self::get_vertical_extent`]),
    /// over the `datetime` window, sampled per `resolution`
    /// ([`CubeResolution`]: native, or `n` evenly spaced positions per axis
    /// taking their nearest native value). `reference_time` selects a model
    /// run like the other query methods.
    ///
    /// The result is a CoverageJSON `Grid` with `x`, `y`, `z` and `t` axes.
    /// Check [`crate::cube::check_cube_budget`] before reading or allocating.
    /// Advertise `"cube"` in [`Self::supported_query_types`] only where this
    /// is overridden: the API answers 404 for a collection that does not.
    /// Default implementation returns an error.
    fn query_cube(
        &self,
        bbox: &Bbox,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        resolution: CubeResolution,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let _ = (bbox, datetime, parameters, z, resolution, reference_time);
        Err(DataServerError::InvalidParameter(
            "Cube query not supported by this engine".into(),
        ))
    }

    /// How this engine answers `trajectory` queries; see [`TrajectoryShape`].
    /// Read by the API layer before dispatch (accepted geometries, `f=PNG`,
    /// execution context), so it must agree with [`Self::query_trajectory`].
    /// Default [`TrajectoryShape::AlongPath`], the OGC API - EDR meaning.
    fn trajectory_shape(&self) -> TrajectoryShape {
        TrajectoryShape::AlongPath
    }

    /// Execute a trajectory query along a WKT `LINESTRING`, in the form
    /// [`Self::trajectory_shape`] declares:
    ///
    /// - [`TrajectoryShape::AlongPath`] (gridded engines, #926): values
    ///   sampled along the path, a CoverageJSON `Trajectory` domain built
    ///   with [`crate::trajectory`]. `coords` may also be `LINESTRING Z`,
    ///   `M` or `ZM`; `z` is the request's level list (never set together
    ///   with a Z path), `datetime` its time window (never set together with
    ///   an M path).
    /// - [`TrajectoryShape::CrossSection`] (radar polar volumes): a
    ///   `Section` domain (or a collection of them, one per timestep), a 2-D
    ///   field over an along-path composite axis and a vertical `z` axis.
    ///   `z`, when set, pins the height range — engines free to interpret
    ///   as a discrete list, a `[min, max]` interval, or both.
    ///
    /// Default implementation returns an error.
    fn query_trajectory(
        &self,
        coords: &str,
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let _ = (coords, datetime, parameters, z, reference_time);
        Err(DataServerError::InvalidParameter(
            "Trajectory query not supported by this engine".into(),
        ))
    }
}

/// The radius query of an EDR item that is not a location
/// ([`EdrEngine::item_radius`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ItemRadius {
    /// The circle's radius in kilometres: the item's own size, but wide
    /// enough that the query answers data rather than an empty circle.
    pub within_km: f64,
    /// The instant the item describes, its EDR `datetime`; `None` keeps
    /// the collection's temporal extent.
    pub datetime: Option<DateTime<Utc>>,
}

/// What an engine's `trajectory` query returns ([`EdrEngine::trajectory_shape`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrajectoryShape {
    /// Values sampled along the path (OGC API - EDR trajectory): a
    /// CoverageJSON `Trajectory` domain. Accepts `LINESTRING`,
    /// `LINESTRING Z`, `M` and `ZM`; CoverageJSON output only. Runs on the
    /// shared query runtime's workers, like position and area.
    AlongPath,
    /// A vertical cross-section under a 2-D `LINESTRING` (radar polar
    /// volumes): a CoverageJSON `Section` domain, also as a PNG heatmap.
    /// Runs on the query runtime's blocking pool, because the engine drives
    /// its remote reads through an explicit runtime handle.
    CrossSection,
}

/// Resolve an EDR `parameter-name` selection against the parameters a
/// collection serves, the one rule every engine applies (#666). `None`
/// selects every available name, in their order. Otherwise each requested
/// name must be available, repeats collapse, and the canonical spellings
/// come back in request order. A name matches its exact spelling first,
/// else the first available name equal to it ignoring ASCII case: where a
/// collection serves `T` and `t` (PostGIS only rejects exact duplicates),
/// each names its own. An unknown name, or an empty list, is an
/// `InvalidParameter` (400) listing the valid names — never silently
/// narrowed to the names that do exist.
pub fn select_parameters<'a>(
    requested: Option<&[String]>,
    available: &[&'a str],
) -> Result<Vec<&'a str>, DataServerError> {
    let Some(requested) = requested else {
        return Ok(available.to_vec());
    };
    let valid = || available.join(", ");
    if requested.is_empty() {
        return Err(DataServerError::InvalidParameter(format!(
            "No parameter requested; available: {}",
            valid()
        )));
    }
    let mut selected: Vec<&'a str> = Vec::with_capacity(requested.len());
    for name in requested {
        let exact = || available.iter().find(|a| **a == name.as_str());
        let folded = || available.iter().find(|a| a.eq_ignore_ascii_case(name));
        let Some(&found) = exact().or_else(folded) else {
            return Err(DataServerError::InvalidParameter(format!(
                "Unknown parameter '{name}'; available: {}",
                valid()
            )));
        };
        if !selected.contains(&found) {
            selected.push(found);
        }
    }
    Ok(selected)
}

/// A refusal [`select_parameters`] made, listing `more` names after those
/// it lists, each once: a wrapper serving more parameters than the engine
/// it wraps (the derived ones, `ds_core::derive::Derived`) lists them too.
/// The engine's own list is kept as the message gives it, whatever run or
/// catalog it was made over, so it need not be the engine's current
/// `get_parameters`. `None` for any other message, which the wrapper
/// passes on as it is.
pub fn relist_parameters(message: &str, more: &[&str]) -> Option<String> {
    const LISTED: &str = "; available: ";
    let at = message.rfind(LISTED)?;
    let (head, listed) = (&message[..at], &message[at + LISTED.len()..]);
    if !(head.starts_with("Unknown parameter '") || head == "No parameter requested") {
        return None;
    }
    let names: Vec<&str> = listed.split(", ").filter(|n| !n.is_empty()).collect();
    let mut all = names.clone();
    for &name in more {
        if !all.contains(&name) {
            all.push(name);
        }
    }
    Some(format!("{head}{LISTED}{}", all.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::{relist_parameters, select_parameters};
    use super::{DateTime, EdrEngine, Utc};
    use crate::error::DataServerError;
    use crate::model::{
        CoverageResponse, DomainDescription, LocationSnapshot, NdArray, ParameterDescription,
        QueryResult, ValuePrecision, VerticalCoord,
    };
    use crate::vertical::VerticalKind;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Answers a profile of two levels east of 0°, `LocationNotFound` west
    /// of it, and fails at 90°E.
    struct East {
        stations: bool,
    }

    impl EdrEngine for East {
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
            unreachable!()
        }
        fn get_parameters(&self) -> Vec<String> {
            vec!["t".into()]
        }
        fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
            None
        }
        fn get_spatial_extent(&self) -> Option<[f64; 4]> {
            None
        }
        fn supported_query_types(&self) -> Vec<String> {
            vec!["position".into()]
        }
        fn serves_station_series(&self) -> bool {
            self.stations
        }
        fn query_position(
            &self,
            coords: &str,
            _: Option<(DateTime<Utc>, DateTime<Utc>)>,
            _: Option<&[String]>,
            _: Option<&[f64]>,
            _: Option<DateTime<Utc>>,
        ) -> Result<CoverageResponse, DataServerError> {
            let (y, x) = crate::feature::parse_point_coords(coords)?;
            if x < 0.0 {
                return Err(DataServerError::LocationNotFound(coords.into()));
            }
            if x == 90.0 {
                return Err(DataServerError::ResourceExhausted);
            }
            Ok(CoverageResponse::Single(QueryResult {
                domain: DomainDescription::VerticalProfile {
                    x,
                    y,
                    t: None,
                    z: VerticalCoord {
                        kind: VerticalKind::Pressure,
                        values: vec![1.0, 2.0],
                    },
                },
                parameters: HashMap::from([(
                    "t".to_string(),
                    ParameterDescription {
                        label: "T".into(),
                        unit: "K".into(),
                        observed_property: "t".into(),
                        standard_name: None,
                    },
                )]),
                ranges: HashMap::from([(
                    "t".to_string(),
                    NdArray {
                        shape: vec![2],
                        axis_names: vec!["z".into()],
                        values: vec![Some(x), Some(y)],
                        precision: ValuePrecision::F64,
                    },
                )]),
            }))
        }
    }

    /// A MULTIPOINT answers null for its points without data, in order and
    /// in the shape of the ones that answer; every one without is the 404
    /// (#809). Station coverages are their stations': no null is invented.
    #[test]
    fn a_multipoint_is_null_where_a_point_has_no_data() {
        let ask = |stations: bool, lons: &[f64]| {
            let points: Vec<String> = lons.iter().map(|x| format!("POINT({x} 5)")).collect();
            let mut answers = Vec::new();
            East { stations }
                .query_positions(&points, None, None, None, None, &mut |response| {
                    let CoverageResponse::Single(q) = response else {
                        panic!("one coverage per point");
                    };
                    let DomainDescription::VerticalProfile { x, y, z, .. } = q.domain else {
                        panic!("a profile");
                    };
                    assert_eq!((y, z.values.len()), (5.0, 2));
                    assert_eq!(q.parameters["t"].unit, "K");
                    answers.push((x, q.ranges["t"].values.clone()));
                    Ok(())
                })
                .map(|()| answers)
        };
        let value = |x: f64| (x, vec![Some(x), Some(5.0)]);
        let null = |x: f64| (x, vec![None, None]);
        assert_eq!(
            ask(false, &[-1.0, -2.0, 3.0, -4.0, 5.0]).unwrap(),
            [null(-1.0), null(-2.0), value(3.0), null(-4.0), value(5.0)]
        );
        assert_eq!(ask(true, &[-1.0, 3.0, -4.0]).unwrap(), [value(3.0)]);
        for stations in [false, true] {
            assert!(matches!(
                ask(stations, &[-1.0, -2.0]),
                Err(DataServerError::LocationNotFound(point)) if point == "POINT(-1 5)"
            ));
            // Any other failure is the query's, never a null.
            assert!(matches!(
                ask(stations, &[-1.0, 3.0, 90.0]),
                Err(DataServerError::ResourceExhausted)
            ));
        }
    }

    /// The shared rule's refusals list the more names after their own, as
    /// a refusal over every name would; a list over other names than the
    /// engine's current ones keeps them; any other message is not
    /// rewritten.
    #[test]
    fn a_refusal_is_relisted_with_more_names() {
        let stored = ["u", "v"];
        let all = ["u", "v", "ws", "wdir"];
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for requested in [
            names(&["nope"]),
            names(&["u", "x; available: u"]),
            names(&[]),
        ] {
            let refusal =
                |available: &[&str]| match select_parameters(Some(requested.as_slice()), available)
                {
                    Err(crate::error::DataServerError::InvalidParameter(message)) => message,
                    other => panic!("{other:?}"),
                };
            assert_eq!(
                relist_parameters(&refusal(&stored), &["ws", "wdir"]),
                Some(refusal(&all)),
                "{requested:?}"
            );
        }
        // An older run's names, other than the engine lists now.
        assert_eq!(
            relist_parameters("Unknown parameter 'x'; available: u, v, t", &["ws", "v"]).as_deref(),
            Some("Unknown parameter 'x'; available: u, v, t, ws")
        );
        assert_eq!(
            relist_parameters("No parameter requested; available: ", &["ws"]).as_deref(),
            Some("No parameter requested; available: ws")
        );
        assert_eq!(relist_parameters("No parameters available", &["ws"]), None);
        assert_eq!(
            relist_parameters("'x' is a wind direction; available: u, v", &["ws"]),
            None
        );
    }

    #[test]
    fn select_parameters_is_all_or_exactly_the_known_names() {
        let available = ["DBZH", "VRADH", "TH"];
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(select_parameters(None, &available).unwrap(), available);
        // Request order, canonical spelling, repeats collapsed.
        assert_eq!(
            select_parameters(Some(&names(&["th", "DBZH", "TH"])), &available).unwrap(),
            ["TH", "DBZH"]
        );
        // One unknown name fails the request, naming the valid ones.
        let err = select_parameters(Some(&names(&["DBZH", "bogus"])), &available)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'bogus'") && err.contains("DBZH, VRADH, TH"),
            "{err}"
        );
        assert!(select_parameters(Some(&[]), &available).is_err());
    }

    /// Names that differ only in case each select their own parameter: an
    /// exact spelling wins over an earlier case-insensitive match (#1493).
    /// Only a name with no exact match folds case, to the first such name.
    #[test]
    fn an_exact_spelling_wins_over_a_case_insensitive_match() {
        let available = ["T", "t", "Td"];
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let select = |v: &[&str]| select_parameters(Some(&names(v)), &available).unwrap();
        assert_eq!(select(&["t"]), ["t"]);
        assert_eq!(select(&["T"]), ["T"]);
        assert_eq!(select(&["t", "T", "t"]), ["t", "T"]);
        assert_eq!(select(&["TD"]), ["Td"]);
        // No exact match: the first case-insensitive one.
        let available = ["Rh", "RH"];
        assert_eq!(
            select_parameters(Some(&names(&["rh"])), &available).unwrap(),
            ["Rh"]
        );
    }
}
