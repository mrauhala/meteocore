//! The [`DerivedWind`] wrapper over a mock engine whose component fields are
//! known exactly.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, Utc};

use crate::edr_engine::{select_parameters, EdrEngine, TrajectoryShape};
use crate::error::DataServerError;
use crate::map_engine::{MapEngine, OutputCrs, ParameterInfo, RasterInfo, RasterTile};
use crate::model::{
    CoverageResponse, DomainDescription, Location, LocationSnapshot, NdArray, ParameterDescription,
    QueryResult, ValuePrecision,
};
use crate::vertical::{VerticalDimension, VerticalKind};
use crate::wind::*;

fn hour(h: u32) -> DateTime<Utc> {
    format!("2026-10-01T{h:02}:00:00Z").parse().unwrap()
}

const PARAMETERS: [&str; 3] = ["10u", "10v", "2t"];

/// Four pixels / samples per field. 10u, 10v: a northerly, an easterly,
/// calm, and a pixel without u.
fn field(parameter: &str) -> [Option<f64>; 4] {
    match parameter {
        "10u" => [Some(0.0), Some(-3.0), Some(0.0), None],
        "10v" => [Some(-4.0), Some(0.0), Some(0.0), Some(2.0)],
        "2t" => [Some(10.0); 4],
        other => panic!("unknown parameter {other}"),
    }
}

type Call = (
    String,
    Option<DateTime<Utc>>,
    Option<f64>,
    Option<DateTime<Utc>>,
);

struct Mock {
    facts: RwLock<Arc<WindFacts>>,
    info: Arc<RasterInfo>,
    /// Each parameter's levels, bottom first ([`levels`] by default).
    levels: HashMap<&'static str, Vec<f64>>,
    /// Per-parameter time axes, like a satellite collection's.
    axes: HashMap<&'static str, Arc<[DateTime<Utc>]>>,
    tiles: Mutex<Vec<Call>>,
    /// The frames `content_version_for` was asked for, as `tiles` records
    /// the frames rendered.
    versions: Mutex<Vec<Call>>,
    /// Each parameter's frame version; the collection's 42 when absent.
    revisions: Mutex<HashMap<&'static str, u64>>,
    queries: Mutex<Vec<Option<Vec<String>>>>,
    /// Values per parameter in a position series: [`field`] repeated.
    samples: usize,
}

impl Mock {
    fn new(frame: VectorFrame) -> Arc<Self> {
        Arc::new(Self {
            facts: RwLock::new(Arc::new(wind_facts(frame))),
            info: Arc::new(RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some([0.0, 0.0, 1.0, 1.0]),
                times: vec![hour(0), hour(1), hour(2)],
                parameter: "2t".into(),
                unit: "°C".into(),
                parameters: PARAMETERS
                    .iter()
                    .map(|&p| ParameterInfo {
                        name: p.into(),
                        title: p.into(),
                        unit: if p == "2t" { "°C" } else { "m s-1" }.into(),
                    })
                    .collect(),
                // Every parameter's levels together, as an engine
                // advertises them.
                vertical: Some(VerticalDimension::new(
                    VerticalKind::Pressure,
                    vec![1000.0, 925.0, 875.0, 850.0, 700.0, 600.0],
                )),
                grid_size: Some([2, 2]),
                layer_subtitle: None,
                reference_times: vec![hour(0)],
                native_grid: None,
            }),
            levels: PARAMETERS
                .iter()
                .map(|&p| (p, levels(p).to_vec()))
                .collect(),
            axes: HashMap::new(),
            tiles: Mutex::new(Vec::new()),
            versions: Mutex::new(Vec::new()),
            revisions: Mutex::new(HashMap::new()),
            queries: Mutex::new(Vec::new()),
            samples: 4,
        })
    }
}

fn wind_facts(frame: VectorFrame) -> WindFacts {
    WindFacts {
        grid: GridAxes::NorthAligned,
        parameters: PARAMETERS
            .iter()
            .map(|&p| ParameterFacts {
                grib: Some(match p {
                    "10u" => (0, 2, 2),
                    "10v" => (0, 2, 3),
                    _ => (0, 0, 0),
                }),
                frame,
                level: Some("sfc".into()),
                unit: if p == "2t" { "°C" } else { "m s-1" }.into(),
                ..ParameterFacts::new(p)
            })
            .collect(),
    }
}

impl MapEngine for Mock {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        _output_crs: &OutputCrs,
        parameter: Option<&str>,
        z: Option<f64>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        let parameter = parameter.unwrap_or("2t");
        self.tiles
            .lock()
            .unwrap()
            .push((parameter.to_string(), time, z, reference_time));
        assert_eq!((width, height), (2, 2));
        Ok(RasterTile {
            width,
            height,
            values: field(parameter).to_vec().into(),
        })
    }

    fn raster_info(&self) -> RasterInfo {
        (*self.info).clone()
    }

    fn raster_info_shared(&self) -> Arc<RasterInfo> {
        self.info.clone()
    }

    fn resolve_time(
        &self,
        _time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        Some(hour(7))
    }

    fn resolve_reference_time(
        &self,
        _time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        Some(hour(0))
    }

    /// `10u` renders from another run than the other parameters.
    fn resolve_parameter_reference_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        match parameter {
            Some("10u") => Some(hour(1)),
            _ => self.resolve_reference_time(time, reference_time),
        }
    }

    /// `10u` and `10v` render together from a third run (#1026).
    fn resolve_parameters_reference_time(
        &self,
        parameters: &[&str],
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        if parameters.contains(&"10u") && parameters.contains(&"10v") {
            return Some(hour(2));
        }
        self.resolve_parameter_reference_time(parameters.first().copied(), time, reference_time)
    }

    fn content_version(&self) -> u64 {
        42
    }

    fn content_version_for(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
        z: Option<f64>,
    ) -> u64 {
        let parameter = parameter.unwrap_or("2t");
        self.versions
            .lock()
            .unwrap()
            .push((parameter.to_string(), time, z, reference_time));
        let revisions = self.revisions.lock().unwrap();
        revisions.get(parameter).copied().unwrap_or(42)
    }

    fn default_time(&self) -> Option<DateTime<Utc>> {
        Some(hour(5))
    }

    fn parameter_times(&self, parameter: &str) -> Option<Arc<[DateTime<Utc>]>> {
        self.axes.get(parameter).cloned()
    }

    /// Latest-not-after on a parameter's own axis.
    fn resolve_parameter_time(
        &self,
        parameter: Option<&str>,
        time: Option<DateTime<Utc>>,
        reference_time: Option<DateTime<Utc>>,
    ) -> Option<DateTime<Utc>> {
        match parameter.and_then(|p| self.axes.get(p)) {
            Some(axis) => {
                let time = time.unwrap_or(DateTime::<Utc>::MAX_UTC);
                axis.iter().rev().find(|t| **t <= time).copied()
            }
            None => self.resolve_time(time, reference_time),
        }
    }

    /// The level each parameter is drawn at, as a pressure-level engine
    /// draws it (#1477): the nearest of its own levels, bottom first, and
    /// without `z` the first. `10u` is on 925, 850 and 700 hPa, `10v` on
    /// 1000, 925, 875, 850 and 600, the rest on 1000 and 850. So at 880
    /// hPa `10u` alone is drawn at 850 and `10v` alone at 875, and at 650
    /// `10u` at 700, which `10v` lacks.
    fn resolve_elevation(
        &self,
        parameter: Option<&str>,
        z: Option<f64>,
        _time: Option<DateTime<Utc>>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        let levels = &self.levels[parameter.unwrap_or("2t")];
        match z {
            Some(z) => crate::vertical::nearest_level(levels, z).map(|i| levels[i]),
            None => levels.first().copied(),
        }
    }
}

/// [`Mock`]'s default levels of `parameter`, bottom first.
fn levels(parameter: &str) -> &'static [f64] {
    match parameter {
        "10u" => &[925.0, 850.0, 700.0],
        "10v" => &[1000.0, 925.0, 875.0, 850.0, 600.0],
        _ => &[1000.0, 850.0],
    }
}

impl EdrEngine for Mock {
    fn get_locations(&self) -> Result<Arc<LocationSnapshot>, DataServerError> {
        Ok(LocationSnapshot::empty())
    }

    fn location_time_filter<'a>(
        &'a self,
        _: &'a [crate::feature::DatetimeInterval],
    ) -> Option<crate::edr_engine::LocationFilter<'a>> {
        Some(Box::new(|location: &Location| location.id == "kept"))
    }

    fn has_instances(&self) -> bool {
        true
    }

    fn instance_reference_times(&self) -> Vec<DateTime<Utc>> {
        vec![hour(0), hour(6)]
    }

    /// Not the last of `instance_reference_times`, so a wrapper that
    /// derived it instead of forwarding it would answer `hour(6)`.
    fn latest_reference_time(&self) -> Option<DateTime<Utc>> {
        Some(hour(12))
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
        PARAMETERS.iter().map(|p| p.to_string()).collect()
    }

    fn get_parameter_descriptions(&self) -> Arc<crate::model::ParameterDescriptions> {
        Arc::new(
            PARAMETERS
                .iter()
                .map(|&p| {
                    (
                        p.to_string(),
                        ParameterDescription {
                            label: p.into(),
                            unit: "m s-1".into(),
                            observed_property: p.into(),
                            standard_name: None,
                        },
                    )
                })
                .collect(),
        )
    }

    fn get_temporal_extent(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        Some((hour(0), hour(2)))
    }

    fn get_spatial_extent(&self) -> Option<[f64; 4]> {
        Some([0.0, 0.0, 1.0, 1.0])
    }

    fn supported_query_types(&self) -> Vec<String> {
        vec!["position".into(), "cube".into()]
    }

    fn trajectory_shape(&self) -> TrajectoryShape {
        TrajectoryShape::CrossSection
    }

    /// One step over the polygon at 0.01° cells, fitted to the value budget
    /// as a gridded engine's area is (#1436).
    fn query_area(
        &self,
        coords: &str,
        _: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _: Option<&[f64]>,
        _: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        let selected = select_parameters(parameters, &PARAMETERS)?;
        let axes =
            crate::feature::parse_area_coords(coords)?.fit_grid(0.01, 0.01, 1, selected.len())?;
        let (nx, ny) = axes.dims();
        let descriptions = self.get_parameter_descriptions();
        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::Grid {
                x: axes.x,
                y: axes.y,
                t: Some(vec![hour(0)]),
                z: None,
                coarsened: axes.coarsened,
            },
            parameters: selected
                .iter()
                .map(|&p| (p.to_string(), descriptions[p].clone()))
                .collect(),
            ranges: selected
                .iter()
                .map(|&p| {
                    (
                        p.to_string(),
                        NdArray {
                            shape: vec![1, ny, nx],
                            axis_names: vec!["t".into(), "y".into(), "x".into()],
                            values: field(p).into_iter().cycle().take(nx * ny).collect(),
                            precision: ValuePrecision::F64,
                        },
                    )
                })
                .collect(),
        }))
    }

    /// A four-step series per parameter, through the shared selection rule.
    fn query_position(
        &self,
        _: &str,
        _: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        _: Option<&[f64]>,
        _: Option<DateTime<Utc>>,
    ) -> Result<CoverageResponse, DataServerError> {
        self.queries
            .lock()
            .unwrap()
            .push(parameters.map(<[String]>::to_vec));
        let selected = select_parameters(parameters, &PARAMETERS)?;
        let descriptions = self.get_parameter_descriptions();
        Ok(CoverageResponse::Single(QueryResult {
            domain: DomainDescription::PointSeries {
                x: 0.5,
                y: 0.5,
                t: (0..4).map(hour).collect(),
                z: None,
            },
            parameters: selected
                .iter()
                .map(|&p| (p.to_string(), descriptions[p].clone()))
                .collect(),
            ranges: selected
                .iter()
                .map(|&p| {
                    (
                        p.to_string(),
                        NdArray {
                            shape: vec![self.samples],
                            axis_names: vec!["t".into()],
                            values: field(p).into_iter().cycle().take(self.samples).collect(),
                            precision: ValuePrecision::F64,
                        },
                    )
                })
                .collect(),
        }))
    }
}

impl WindSource for Mock {
    fn wind_facts(&self) -> Arc<WindFacts> {
        self.facts.read().unwrap().clone()
    }
}

type Logged = Arc<Mutex<Vec<String>>>;

fn wrap(mock: &Arc<Mock>) -> (DerivedWind, Logged) {
    let logged: Logged = Arc::default();
    let sink = logged.clone();
    let log: OutcomeLog = Arc::new(move |id: &str, outcome: &PairOutcome| {
        sink.lock().unwrap().push(format!("{id}: {outcome}"));
    });
    (DerivedWind::new("nwp", mock.clone(), log), logged)
}

fn tile(wind: &DerivedWind, parameter: &str) -> Result<RasterTile, DataServerError> {
    wind.get_raster_tile(
        [0.0, 0.0, 1.0, 1.0],
        2,
        2,
        Some(hour(1)),
        &OutputCrs::WebMercator,
        Some(parameter),
        Some(850.0),
        Some(hour(0)),
    )
}

#[test]
fn the_map_apis_get_the_speed_only() {
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    let info = wind.raster_info_shared();
    let names: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["10u", "10v", "2t", "10si"]);
    let speed = &info.parameters[3];
    assert_eq!(
        (speed.title.as_str(), speed.unit.as_str()),
        ("Wind speed", "m s-1")
    );
    // O(1): one snapshot until the engine's or the plan's changes.
    assert!(Arc::ptr_eq(&info, &wind.raster_info_shared()));
    assert!(matches!(
        tile(&wind, "10wdir"),
        Err(DataServerError::InvalidParameter(_))
    ));
}

/// The speed tile is the hypotenuse of the two component tiles of the same
/// request, and both components are read with identical arguments.
#[test]
fn a_speed_tile_combines_the_component_tiles_of_one_request() {
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    let speed = tile(&wind, "10si").unwrap();
    let values: Vec<Option<f64>> = speed.values.iter_values().collect();
    assert_eq!(values, [Some(4.0), Some(3.0), Some(0.0), None]);
    let calls = std::mem::take(&mut *mock.tiles.lock().unwrap());
    let call = |p: &str| (p.to_string(), Some(hour(1)), Some(850.0), Some(hour(0)));
    assert_eq!(calls, [call("10u"), call("10v")]);
    // Other parameters pass straight through.
    tile(&wind, "2t").unwrap();
    assert_eq!(*mock.tiles.lock().unwrap(), [call("2t")]);
    mock.tiles.lock().unwrap().clear();
    // Unpinned, both components render from the run they share, the one
    // the cache key names, never each from its own (#1026).
    let unpinned = |parameter| {
        wind.get_raster_tile(
            [0.0, 0.0, 1.0, 1.0],
            2,
            2,
            Some(hour(1)),
            &OutputCrs::WebMercator,
            Some(parameter),
            Some(850.0),
            None,
        )
    };
    unpinned("10si").unwrap();
    let shared = |p: &str| (p.to_string(), Some(hour(1)), Some(850.0), Some(hour(2)));
    assert_eq!(
        wind.resolve_parameter_reference_time(Some("10si"), Some(hour(1)), None),
        Some(hour(2))
    );
    assert_eq!(
        std::mem::take(&mut *mock.tiles.lock().unwrap()),
        [shared("10u"), shared("10v")]
    );
    unpinned("2t").unwrap();
    assert_eq!(
        *mock.tiles.lock().unwrap(),
        [("2t".to_string(), Some(hour(1)), Some(850.0), None)]
    );
}

/// A derived speed is drawn from its components at the level the wrapped
/// engine draws u at, the level WMS GetFeatureInfo then queries (#1064).
/// Other parameters are the wrapped engine's.
#[test]
fn a_derived_speed_is_drawn_at_its_u_components_level() {
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    let level = |parameter, z| wind.resolve_elevation(Some(parameter), z, None, None);
    assert_eq!(level("10si", None), Some(925.0));
    assert_eq!(level("10si", Some(850.0)), Some(850.0));
    assert_eq!(level("10si", Some(800.0)), Some(850.0));
    assert_eq!(level("2t", None), Some(1000.0));
}

/// #1477: a `z` between levels is resolved once, to the level the engine
/// draws u at if v has it, and both components are drawn and
/// versioned at that level: never u at its nearest level and v at another
/// of its own. Where v lacks that level, the nearest one both have.
/// Without `z`, both are drawn at u's default.
#[test]
fn components_between_levels_are_drawn_at_one_level() {
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    let at = |z: Option<f64>| {
        wind.get_raster_tile(
            [0.0, 0.0, 1.0, 1.0],
            2,
            2,
            Some(hour(1)),
            &OutputCrs::WebMercator,
            Some("10si"),
            z,
            Some(hour(0)),
        )
    };
    let call = |p: &str, z| (p.to_string(), Some(hour(1)), Some(z), Some(hour(0)));
    // Each on its own, the engine would draw u at 850 hPa and v at 875.
    assert_eq!(
        mock.resolve_elevation(Some("10v"), Some(880.0), None, None),
        Some(875.0)
    );
    for (z, level) in [(Some(880.0), 850.0), (Some(850.0), 850.0), (None, 925.0)] {
        let speed = at(z).unwrap();
        assert_eq!(
            speed.values.iter_values().collect::<Vec<_>>(),
            [Some(4.0), Some(3.0), Some(0.0), None]
        );
        assert_eq!(
            std::mem::take(&mut *mock.tiles.lock().unwrap()),
            [call("10u", level), call("10v", level)],
            "{z:?}"
        );
        assert_eq!(
            wind.resolve_elevation(Some("10si"), z, Some(hour(1)), Some(hour(0))),
            Some(level),
            "{z:?}"
        );
        mock.versions.lock().unwrap().clear();
        wind.content_version_for(Some("10si"), Some(hour(1)), Some(hour(0)), z);
        assert_eq!(
            *mock.versions.lock().unwrap(),
            [call("10u", level), call("10v", level)],
            "{z:?}: versioned at the level drawn"
        );
    }

    // At 650 hPa u alone is drawn at 700, which v lacks, and v alone at
    // 600, which u lacks: the nearest level both have is 850.
    let (time, run) = (Some(hour(1)), Some(hour(0)));
    assert_eq!(
        wind.resolve_elevation(Some("10si"), Some(650.0), time, run),
        Some(850.0)
    );
    at(Some(650.0)).unwrap();
    assert_eq!(
        *mock.tiles.lock().unwrap(),
        [call("10u", 850.0), call("10v", 850.0)]
    );
}

/// Components with different lowest levels: without `z`, and at the level
/// the layer advertises as its default, the speed is drawn at the level
/// nearest u's default that both have, never an error, and the resolved
/// level, the frame's version and the tiles all name it (#1477).
#[test]
fn components_with_different_lowest_levels_are_drawn_at_a_shared_one() {
    let mut mock = Mock::new(VectorFrame::Earth);
    for (u, v, default) in [
        // v starts above u, u above v, and neither has the other's first.
        (&[1000.0, 925.0, 850.0][..], &[850.0, 700.0][..], 850.0),
        (&[850.0, 700.0], &[1000.0, 925.0, 850.0, 700.0], 850.0),
        (&[1000.0, 875.0, 600.0], &[925.0, 875.0, 600.0], 875.0),
        // Midway between two shared levels: the one nearer the ground.
        (&[925.0, 1000.0, 850.0], &[1000.0, 850.0], 1000.0),
    ] {
        {
            let mock = Arc::get_mut(&mut mock).unwrap();
            mock.levels.insert("10u", u.to_vec());
            mock.levels.insert("10v", v.to_vec());
        }
        let (wind, _) = wrap(&mock);
        let (time, run) = (Some(hour(1)), Some(hour(0)));
        let advertised = wind.raster_info_shared().vertical.clone().unwrap().levels[0];
        for z in [None, Some(advertised), Some(default)] {
            let what = format!("{u:?} {v:?} {z:?}");
            let level = wind.resolve_elevation(Some("10si"), z, time, run);
            assert_eq!(level, Some(default), "{what}");
            let call = |p: &str| (p.to_string(), time, level, run);
            wind.get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                2,
                2,
                time,
                &OutputCrs::WebMercator,
                Some("10si"),
                z,
                run,
            )
            .unwrap();
            assert_eq!(
                std::mem::take(&mut *mock.tiles.lock().unwrap()),
                [call("10u"), call("10v")],
                "{what}"
            );
            wind.content_version_for(Some("10si"), time, run, z);
            assert_eq!(
                std::mem::take(&mut *mock.versions.lock().unwrap()),
                [call("10u"), call("10v")],
                "{what}"
            );
        }
    }
}

/// Components with no level in common have no speed anywhere: without `z`
/// a tile of missing values, keyed on the collection's version, which moves
/// when a level arrives; a `z` has no level to draw. No component is read.
#[test]
fn components_without_a_shared_level_draw_no_data() {
    let mut mock = Mock::new(VectorFrame::Earth);
    {
        let mock = Arc::get_mut(&mut mock).unwrap();
        mock.levels.insert("10u", vec![1000.0, 925.0]);
        mock.levels.insert("10v", vec![850.0, 700.0]);
    }
    let (wind, _) = wrap(&mock);
    let (time, run) = (Some(hour(1)), Some(hour(0)));
    let at = |z| {
        wind.get_raster_tile(
            [0.0, 0.0, 1.0, 1.0],
            2,
            2,
            time,
            &OutputCrs::WebMercator,
            Some("10si"),
            z,
            run,
        )
    };
    let empty = at(None).unwrap();
    assert_eq!((empty.width, empty.height, empty.values.len()), (2, 2, 4));
    assert!(empty.values.is_all_nodata());
    assert!(matches!(
        at(Some(1000.0)),
        Err(DataServerError::InvalidParameter(m)) if m.contains("no level in common")
    ));
    for z in [None, Some(1000.0)] {
        assert_eq!(wind.resolve_elevation(Some("10si"), z, time, run), None);
        assert_eq!(
            wind.content_version_for(Some("10si"), time, run, z),
            mock.content_version()
        );
    }
    assert!(mock.tiles.lock().unwrap().is_empty());
    assert!(mock.versions.lock().unwrap().is_empty());
}

#[test]
fn edr_serves_speed_and_direction_from_the_queried_components() {
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    let names = wind.get_parameters();
    assert_eq!(names, ["10u", "10v", "2t", "10si", "10wdir"]);
    let descriptions = wind.get_parameter_descriptions();
    assert_eq!(
        descriptions["10wdir"].standard_name.as_deref(),
        Some("wind_from_direction")
    );
    assert_eq!(descriptions["10wdir"].unit, "°");
    assert_eq!(
        descriptions["10si"].standard_name.as_deref(),
        Some("wind_speed")
    );

    let query = |names: Option<&[&str]>| {
        let names: Option<Vec<String>> = names.map(|n| n.iter().map(|s| s.to_string()).collect());
        let CoverageResponse::Single(result) = wind
            .query_position("POINT(0.5 0.5)", None, names.as_deref(), None, None)
            .unwrap()
        else {
            panic!()
        };
        result
    };
    // Only the derived names: the components are queried and dropped again.
    let result = query(Some(&["10SI", "10wdir"]));
    assert_eq!(
        mock.queries.lock().unwrap().pop().unwrap(),
        Some(vec!["10u".to_string(), "10v".to_string()])
    );
    let mut keys: Vec<&String> = result.ranges.keys().collect();
    keys.sort();
    assert_eq!(keys, ["10si", "10wdir"]);
    assert_eq!(
        result.ranges["10si"].values,
        [Some(4.0), Some(3.0), Some(0.0), None]
    );
    // Northerly, easterly, calm, missing.
    assert_eq!(
        result.ranges["10wdir"].values,
        [Some(0.0), Some(90.0), None, None]
    );
    assert_eq!(result.ranges["10wdir"].axis_names, ["t"]);
    assert_eq!(result.parameters["10si"].label, "Wind speed");
    // A component the client asked for stays; the other does not.
    let result = query(Some(&["10si", "10U"]));
    let mut keys: Vec<&String> = result.ranges.keys().collect();
    keys.sort();
    assert_eq!(keys, ["10si", "10u"]);
    // Every parameter: the derived ones join the components.
    let result = query(None);
    assert_eq!(mock.queries.lock().unwrap().pop().unwrap(), None);
    assert_eq!(result.ranges.len(), 5);
    // Plain parameters pass straight through.
    query(Some(&["2t"]));
    assert_eq!(
        mock.queries.lock().unwrap().pop().unwrap(),
        Some(vec!["2t".to_string()])
    );
}

#[test]
fn an_unknown_frame_gives_no_direction_until_the_source_states_it() {
    let mock = Mock::new(VectorFrame::Unknown);
    let (wind, logged) = wrap(&mock);
    assert_eq!(wind.get_parameters(), ["10u", "10v", "2t", "10si"]);
    let first = wind.raster_info_shared();
    assert_eq!(logged.lock().unwrap().len(), 1);
    assert!(logged.lock().unwrap()[0].starts_with(
        "nwp: 10u/10v: derived speed '10si' only; no direction: whether u/v are earth- or grid-relative is unknown"
    ));
    // Unchanged facts: no new plan, no new log line.
    wind.plan();
    wind.get_parameters();
    assert_eq!(logged.lock().unwrap().len(), 1);
    // A metadata probe states the frame: the direction appears, logged once.
    *mock.facts.write().unwrap() = Arc::new(wind_facts(VectorFrame::Earth));
    assert_eq!(
        wind.get_parameters(),
        ["10u", "10v", "2t", "10si", "10wdir"]
    );
    wind.plan();
    let logged = logged.lock().unwrap().clone();
    assert_eq!(
        logged[1..],
        ["nwp: 10u/10v: derived speed '10si' and direction '10wdir'"]
    );
    // The map side is unchanged in content but rebuilt for the new plan.
    let second = wind.raster_info_shared();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(first.parameters, second.parameters);
}

/// Components with time axes of their own render, and key the caches, at a
/// timestep both have (#507).
#[test]
fn a_derived_speed_resolves_time_on_the_shared_component_axis() {
    let mut mock = Mock::new(VectorFrame::Earth);
    let axes = &mut Arc::get_mut(&mut mock).unwrap().axes;
    axes.insert("10u", vec![hour(0), hour(1), hour(2)].into());
    axes.insert("10v", vec![hour(0), hour(2)].into());
    let (wind, _) = wrap(&mock);
    let axis = wind.parameter_times("10si").unwrap();
    assert_eq!(*axis, [hour(0), hour(2)]);
    assert!(Arc::ptr_eq(&axis, &wind.parameter_times("10si").unwrap()));
    assert_eq!(
        wind.resolve_parameter_time(Some("10si"), Some(hour(1)), None),
        Some(hour(0))
    );
    assert_eq!(
        wind.resolve_parameter_time(Some("10u"), Some(hour(1)), None),
        Some(hour(1))
    );
    assert_eq!(
        wind.resolve_parameters_time(&["10si", "2t"], None, None),
        Some(hour(2))
    );
    // The render reads both components at that shared timestep.
    tile(&wind, "10si").unwrap();
    let times: Vec<_> = mock.tiles.lock().unwrap().iter().map(|c| c.1).collect();
    assert_eq!(times, [Some(hour(0)), Some(hour(0))]);
    assert_eq!(
        wind.get_parameter_available_times("10si"),
        None,
        "the mock's EDR side has no per-parameter axes"
    );
}

/// A derived speed's version is its components' frames', asked for at the
/// time, run and level its render reads them at, so a late file that
/// changes either component's message reaches the speed's cache key, and
/// nothing else does (#1334).
#[test]
fn a_derived_speeds_version_follows_its_component_frames() {
    let mut mock = Mock::new(VectorFrame::Earth);
    // Axes of their own: both components are read at a timestep they share.
    let axes = &mut Arc::get_mut(&mut mock).unwrap().axes;
    axes.insert("10u", vec![hour(0), hour(1), hour(2)].into());
    axes.insert("10v", vec![hour(0), hour(2)].into());
    let (wind, _) = wrap(&mock);
    let version =
        |parameter| wind.content_version_for(Some(parameter), Some(hour(1)), None, Some(850.0));
    let speed = version("10si");
    wind.get_raster_tile(
        [0.0, 0.0, 1.0, 1.0],
        2,
        2,
        Some(hour(1)),
        &OutputCrs::WebMercator,
        Some("10si"),
        Some(850.0),
        None,
    )
    .unwrap();
    let asked = std::mem::take(&mut *mock.versions.lock().unwrap());
    let rendered = std::mem::take(&mut *mock.tiles.lock().unwrap());
    let call = |p: &str| (p.to_string(), Some(hour(0)), Some(850.0), Some(hour(2)));
    assert_eq!(asked, [call("10u"), call("10v")]);
    assert_eq!(asked, rendered);

    assert_ne!(speed, 0, "a revised component revalidates");
    assert_eq!(version("10si"), speed, "nothing changed");
    mock.revisions.lock().unwrap().insert("10v", 7);
    let revised = version("10si");
    assert_ne!(revised, speed, "a component's frame changed");
    // Every other layer is the engine's own frame.
    assert_eq!(version("10u"), 42);
    assert_eq!(version("10v"), 7);
    // Components never revised in place: neither is the speed.
    mock.revisions
        .lock()
        .unwrap()
        .extend([("10u", 0), ("10v", 0)]);
    assert_eq!(version("10si"), 0);
}

/// Everything that is not a derived parameter is the wrapped engine's.
#[test]
fn every_other_method_delegates() {
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    assert_eq!(wind.resolve_time(None, None), Some(hour(7)));
    assert_eq!(
        wind.resolve_parameter_time(Some("10si"), None, None),
        Some(hour(7))
    );
    assert_eq!(wind.resolve_reference_time(None, None), Some(hour(0)));
    // A derived speed renders from the run its u and v render together
    // from, not u's alone (#1005, #1026).
    assert_eq!(
        wind.resolve_parameter_reference_time(Some("10si"), None, None),
        Some(hour(2))
    );
    assert_eq!(
        wind.resolve_parameter_reference_time(Some("10u"), None, None),
        Some(hour(1))
    );
    assert_eq!(
        wind.resolve_parameter_reference_time(Some("2t"), None, None),
        Some(hour(0))
    );
    // Several parameters: the derived ones' components in their place.
    assert_eq!(
        wind.resolve_parameters_reference_time(&["2t", "10si"], None, None),
        Some(hour(2))
    );
    assert_eq!(
        wind.resolve_parameters_reference_time(&["10u", "2t"], None, None),
        Some(hour(1))
    );
    assert_eq!(
        wind.resolve_parameter_reference_time(None, None, None),
        Some(hour(0))
    );
    assert_eq!(wind.content_version(), 42);
    assert_eq!(wind.content_version_for(Some("2t"), None, None, None), 42);
    assert_eq!(wind.default_time(), Some(hour(5)));
    assert!(wind.composites().is_empty());
    assert!(wind.has_instances());
    assert_eq!(wind.instance_reference_times(), [hour(0), hour(6)]);
    assert_eq!(wind.latest_reference_time(), Some(hour(12)));
    assert_eq!(wind.supported_query_types(), ["position", "cube"]);
    assert_eq!(wind.trajectory_shape(), TrajectoryShape::CrossSection);
    assert_eq!(wind.get_temporal_extent(), Some((hour(0), hour(2))));
    assert_eq!(wind.get_spatial_extent(), Some([0.0, 0.0, 1.0, 1.0]));
    assert_eq!(wind.collection_id(), "nwp");
    let location = |id: &str| Location {
        id: id.into(),
        label: id.into(),
        latitude: 0.0,
        longitude: 0.0,
    };
    let filter = wind
        .location_time_filter(&[])
        .expect("the inner engine's location filter");
    assert!(filter(&location("kept")));
    assert!(!filter(&location("dropped")));
}

/// #1436: an engine that fits its area grid to the value budget leaves room
/// for the ranges the wrapper adds, so a request the old 256-cell cap
/// answered is not now refused by the wrapper's own budget check: speed
/// beside both components fitted for the components alone would be 1.5 M.
#[test]
fn a_fitted_area_leaves_room_for_the_derived_ranges() {
    use crate::feature::MAX_AREA_VALUES;
    let mock = Mock::new(VectorFrame::Earth);
    let (wind, _) = wrap(&mock);
    let area = |names: Option<&[&str]>| {
        let names: Option<Vec<String>> = names.map(|n| n.iter().map(|s| s.to_string()).collect());
        let Ok(CoverageResponse::Single(q)) =
            wind.query_area("0,0,40,20", None, names.as_deref(), None, None)
        else {
            panic!("{names:?}: expected a grid");
        };
        let values: usize = q.ranges.values().map(|r| r.values.len()).sum();
        assert!(values <= MAX_AREA_VALUES, "{names:?}: {values}");
        (q.ranges.len(), values)
    };
    let (ranges, values) = area(Some(&["10si", "10u", "10v"]));
    assert_eq!(ranges, 3);
    assert!(
        values > MAX_AREA_VALUES * 99 / 100,
        "the budget is used: {values}"
    );
    assert_eq!(area(Some(&["10si", "10wdir", "10u", "10v"])).0, 4);
    assert_eq!(area(None).0, 5, "the engine's three and two derived");
    // A speed alone keeps the components' grid: they are dropped again.
    let (ranges, values) = area(Some(&["10si"]));
    assert_eq!(ranges, 1);
    assert!(values > MAX_AREA_VALUES * 49 / 100, "{values}");
}

/// The derived values count against the shared response budget before any
/// is computed: a request the engine answered within it may not grow past
/// it with its derived parameters.
#[test]
fn derived_values_count_against_the_response_budget() {
    use crate::feature::MAX_AREA_VALUES;
    let mut mock = Mock::new(VectorFrame::Earth);
    // 10u, 10v and 2t together fit; with 10si and 10wdir on top they do not.
    Arc::get_mut(&mut mock).unwrap().samples = MAX_AREA_VALUES / 3;
    let (wind, _) = wrap(&mock);
    let query = |names: Option<&[&str]>| {
        let names: Option<Vec<String>> = names.map(|n| n.iter().map(|s| s.to_string()).collect());
        wind.query_position("POINT(0.5 0.5)", None, names.as_deref(), None, None)
    };
    let n = MAX_AREA_VALUES / 3;
    let too_large = |names: Option<&[&str]>, served: usize, derived: usize| {
        let Err(DataServerError::QueryTooLarge(message)) = query(names) else {
            panic!("{names:?}: expected QueryTooLarge");
        };
        assert_eq!(
            message,
            format!(
                "Query would return {} values ({served} queried + {derived} derived wind \
                 values); the limit is {MAX_AREA_VALUES} — narrow the datetime window, the \
                 area, z or the parameters",
                served + derived
            )
        );
    };
    // Every parameter: the engine's three plus two derived.
    too_large(None, 3 * n, 2 * n);
    // Both derived and both components.
    too_large(Some(&["10si", "10wdir", "10u", "10v"]), 2 * n, 2 * n);
    // Within the budget: the components only the derivation asked for do
    // not count, as they are not returned.
    assert!(query(Some(&["10si", "10wdir"])).is_ok());
    assert!(query(Some(&["10si", "10u", "2t"])).is_ok());
    // Plain parameters are the engine's business alone.
    assert!(query(Some(&["10u", "10v", "2t"])).is_ok());
}
