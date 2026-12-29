//! End-to-end test that wires `OdimEngine` into the `MapEngine`
//! trait surface and exercises the full render pipeline against a
//! real DMI composite (`testdata/odim-dmi-fixture.h5`).
//!
//! The catalog-scan + reader + projection + render machinery has
//! good unit-test coverage in `src/`, but unit tests stub out file
//! I/O and never compose the layers. This file closes that gap:
//! `OdimEngine::new` runs against a real on-disk fixture, and a
//! `MapEngine::get_raster_tile` call goes through projection
//! reprojection + nearest-neighbor sampling for a bbox over Denmark.

use std::path::Path;

use ds_core::config::OdimConfig;
use ds_core::edr_engine::{EdrEngine, TrajectoryShape};
use ds_core::feature::{Bbox, FeatureQuery, Geometry, PropertyValue};
use ds_core::feature_engine::FeatureEngine;
use ds_core::map_engine::{MapEngine, OutputCrs};
use ds_core::model::{CoverageResponse, DomainDescription, ValuePrecision};

/// Construct an `OdimEngine` over `testdata/odim-dmi-fixture.h5`
/// (a real DMI v2.0 ODIM_H5 composite shipped in this repo). Returns
/// the engine plus the tempdir whose lifetime must outlive it.
fn dmi_engine() -> (engine_odim::OdimEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/odim-dmi-fixture.h5")
        .canonicalize()
        .expect("fixture path canonicalises");
    let dst = dir.path().join("dk.com.202601201125.500_max.h5");
    std::fs::copy(&src, &dst).expect("copy fixture");

    let config = OdimConfig {
        filename_template: Some("dk.com.%Y%m%d%H%M.500_max.h5".into()),
        filename_pattern: None,
        timestamp_format: None,
        parameter: Some("reflectivity".into()),
        unit: Some("dBZ".into()),
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };

    let engine = engine_odim::OdimEngine::new(
        "dmi-test",
        Some(dir.path().to_str().expect("utf8 fixture path")),
        &config,
    )
    .expect("OdimEngine::new succeeds on the DMI fixture");

    (engine, dir)
}

/// `MapEngine::raster_info()` advertises the native CRS as
/// stereographic and the WGS84 envelope as Denmark-and-surrounds —
/// a sanity check that the projection-string parser, projection
/// math, and metadata bookkeeping are connected.
///
/// The envelope is the edge-sampled lon/lat extent of the
/// stereographic grid (`reader::wgs84_envelope`), not the raw
/// LL→UR corner diagonal — a DMI 500 m composite covers Denmark
/// plus the surrounding seas and neighbouring coastlines, and the
/// grid edges bow slightly past the corner latitudes/longitudes.
#[test]
fn raster_info_reports_dmi_extents() {
    let (engine, _guard) = dmi_engine();
    let info = engine.raster_info();

    assert!(
        info.native_crs.to_lowercase().contains("stere"),
        "native_crs should report stereographic, got `{}`",
        info.native_crs
    );
    let bbox = info
        .spatial_extent
        .expect("DMI fixture has a spatial extent");
    assert_dmi_envelope(bbox);
    assert_eq!(info.times.len(), 1, "fixture has a single timestep");
}

/// Sanity-check a DMI-fixture WGS84 envelope `[w, s, e, n]`. The
/// fixture's grid is fixed, so the edge-sampled envelope is
/// deterministic (~`[3.0, 52.15, 20.74, 60.21]`); these bands are
/// wide enough not to be brittle to projection-math tweaks but
/// tight enough to catch a gross regression (e.g. the old
/// LL→UR-corner shortcut, or a degenerate `[MAX,…,MIN]`).
fn assert_dmi_envelope(bbox: [f64; 4]) {
    let [w, s, e, n] = bbox;
    assert!(w < e && s < n, "envelope must be well-formed, got {bbox:?}");
    assert!(
        (0.0..6.0).contains(&w) && (16.0..24.0).contains(&e),
        "longitude envelope should cover Denmark-and-surrounds, got {bbox:?}"
    );
    assert!(
        (48.0..56.0).contains(&s) && (57.0..63.0).contains(&n),
        "latitude envelope should cover Denmark-and-surrounds, got {bbox:?}"
    );
}

/// `MapEngine::get_raster_tile()` produces a 64×64 tile over
/// central Denmark without erroring — i.e. the projection-string
/// parser, stereographic reprojection, and nearest-neighbor sample
/// chain compose correctly. The tile structure is validated; pixel
/// content is not, because the checked-in fixture is a clear-air
/// snapshot (DMI's January archive happens to be mostly undetect
/// returns) and `undetect` is mapped to `None` by design.
#[test]
fn get_raster_tile_over_denmark_renders() {
    let (engine, _guard) = dmi_engine();
    let tile = engine
        .get_raster_tile(
            [9.5, 55.0, 12.5, 57.0], // [W, S, E, N] over Jylland / Sjælland
            64,
            64,
            None,
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .expect("render succeeds");

    assert_eq!(tile.width, 64);
    assert_eq!(tile.height, 64);
    assert_eq!(tile.values.len(), 64 * 64);
}

/// `MapEngine::get_raster_tile()` on an `OutputCrs::WebMercator`
/// request returns a well-formed tile. This exercises the Mercator-Y
/// branch in `engine.rs`, which converts pixel-row indices to meters
/// and reprojects through `merc_y_to_lat`. Same fixture-content
/// caveat as the WGS84 case.
#[test]
fn get_raster_tile_in_web_mercator_renders() {
    let (engine, _guard) = dmi_engine();
    let tile = engine
        .get_raster_tile(
            [9.5, 55.0, 12.5, 57.0],
            64,
            64,
            None,
            &OutputCrs::WebMercator,
            None,
            None,
            None,
        )
        .expect("Mercator render succeeds");

    assert_eq!(tile.width, 64);
    assert_eq!(tile.height, 64);
    assert_eq!(tile.values.len(), 64 * 64);
}

/// A wide bbox spanning the full DMI composite extent at low
/// resolution is enough to land at least one nearest-neighbor sample
/// on a source pixel for any non-empty composite — even a clear-air
/// snapshot has thousands of `undetect` pixels distinct from
/// `nodata`. The contrast here is **render succeeded vs panicked or
/// errored**, not pixel content. We assert the tile is a valid
/// 32×32 grid and that the rows iterate through the projection
/// fall-through path without panicking.
#[test]
fn get_raster_tile_full_extent_does_not_panic() {
    let (engine, _guard) = dmi_engine();
    let info = engine.raster_info();
    let bbox = info.spatial_extent.expect("fixture has spatial extent");

    let tile = engine
        .get_raster_tile(bbox, 32, 32, None, &OutputCrs::Wgs84, None, None, None)
        .expect("full-extent render succeeds");

    assert_eq!(tile.values.len(), 32 * 32);
}

// ---------------------------------------------------------------------------
// EdrEngine (Phase 1.5)
// ---------------------------------------------------------------------------

/// EDR collection-metadata accessors report sane values for the DMI
/// fixture: one parameter, position+area query types, a single-step
/// temporal extent, and a Denmark-ish spatial extent.
#[test]
fn edr_metadata_is_consistent() {
    let (engine, _guard) = dmi_engine();

    assert_eq!(engine.get_parameters(), vec!["reflectivity".to_string()]);

    let mut qt = engine.supported_query_types();
    qt.sort();
    assert_eq!(
        qt,
        vec![
            "area".to_string(),
            "position".to_string(),
            "radius".to_string()
        ]
    );

    let (start, end) = engine
        .get_temporal_extent()
        .expect("fixture has a temporal extent");
    assert_eq!(start, end, "single-file fixture → degenerate interval");

    let times = engine
        .get_available_times()
        .expect("fixture advertises discrete times");
    assert_eq!(times.len(), 1);

    let bbox = engine
        .get_spatial_extent()
        .expect("fixture has a spatial extent");
    assert_dmi_envelope(bbox);

    // ODIM has no station list — locations is empty, query_location
    // is unsupported.
    assert!(engine.get_locations().unwrap().is_empty());
    assert!(engine
        .query_location("anything", None, None, None, None)
        .is_err());
}

/// `query_position` over central Denmark returns a `PointSeries`
/// coverage: x/y pinned to the requested point, one timestep, an
/// `NdArray` shaped `[1]` over the `t` axis. Pixel content isn't
/// asserted — the checked-in fixture is a clear-air snapshot.
#[test]
fn edr_query_position_returns_point_series() {
    let (engine, _guard) = dmi_engine();
    let response = engine
        .query_position("POINT(10.5 56.0)", None, None, None, None)
        .expect("position query succeeds");
    let result = match response {
        CoverageResponse::Single(qr) => qr,
        CoverageResponse::Collection(_) => panic!("a no-vertical COMP query must return Single"),
    };

    match result.domain {
        DomainDescription::PointSeries { x, y, ref t, .. } => {
            assert_eq!((x, y), (10.5, 56.0));
            assert_eq!(t.len(), 1);
        }
        other => panic!("expected PointSeries, got {other:?}"),
    }
    let range = result
        .ranges
        .get("reflectivity")
        .expect("range keyed by parameter name");
    assert_eq!(range.shape, vec![1]);
    assert_eq!(range.axis_names, vec!["t".to_string()]);
    assert_eq!(range.values.len(), 1);
    // Sampled from 8-bit raws through gain and offset (#1341).
    assert_eq!(range.precision, ValuePrecision::F32);
}

/// #809: a query wholly off the composite's grid is a 404, one partly on
/// it a 200 with nulls outside. The projected grid leaves the corners of
/// its bbox empty, and those are outside too.
#[test]
fn edr_queries_off_the_grid_are_not_found() {
    use ds_core::error::DataServerError;
    let (engine, _guard) = dmi_engine();
    let position = |lon: f64, lat: f64| {
        engine.query_position(&format!("POINT({lon} {lat})"), None, None, None, None)
    };
    let area = |coords: &str| engine.query_area(coords, None, None, None, None);
    let missing = |answer: Result<CoverageResponse, DataServerError>| {
        matches!(answer, Err(DataServerError::LocationNotFound(_)))
    };
    let [west, south, east, north] = engine.get_spatial_extent().unwrap();
    let middle = (west + east) / 2.0;

    assert!(missing(position(-140.0, 12.0)));
    // Along the central column: just inside and just outside the grid.
    let edge = (0..=1000)
        .map(|i| south + (north - south) * f64::from(i) / 1000.0)
        .find(|&lat| position(middle, lat).is_ok())
        .expect("the column crosses the grid");
    let step = (north - south) / 1000.0;
    assert!(missing(position(middle, edge - step)));
    assert!(position(middle, edge + step).is_ok());

    // The bbox's north-west corner is off the grid.
    assert!(missing(position(west + 0.01, north - 0.01)));
    let corner = format!(
        "{},{},{},{}",
        west + 0.01,
        north - 0.02,
        west + 0.02,
        north - 0.01
    );
    assert!(missing(area(&corner)));
    assert!(missing(area("-140,12,-139,13")));
    assert!(area(&format!(
        "{},{},{},{}",
        middle - 0.5,
        south - 1.0,
        middle + 0.5,
        edge + 1.0
    ))
    .is_ok());

    // MULTIPOINT: nulls for the outside point, in input order.
    let points = |points: &[(f64, f64)]| {
        let points: Vec<String> = points
            .iter()
            .map(|(lon, lat)| format!("POINT({lon} {lat})"))
            .collect();
        let mut answers = Vec::new();
        engine
            .query_positions(&points, None, None, None, None, &mut |response| {
                let CoverageResponse::Single(coverage) = response else {
                    panic!("one series per point");
                };
                let DomainDescription::PointSeries { x, .. } = coverage.domain else {
                    panic!("a PointSeries");
                };
                answers.push((x, coverage.ranges["reflectivity"].values.clone()));
                Ok(())
            })
            .map(|()| answers)
    };
    let mixed = points(&[(-140.0, 12.0), (10.5, 56.0), (-141.0, 12.0)]).unwrap();
    assert_eq!(mixed.len(), 3);
    assert_eq!(mixed[0], (-140.0, vec![None]));
    assert_eq!(mixed[1].0, 10.5);
    assert_eq!(mixed[2], (-141.0, vec![None]));
    assert!(matches!(
        points(&[(-140.0, 12.0), (-141.0, 12.0)]),
        Err(DataServerError::LocationNotFound(_))
    ));
}

/// An unknown `parameters` filter is rejected.
#[test]
fn edr_query_position_rejects_unknown_parameter() {
    let (engine, _guard) = dmi_engine();
    let err = engine
        .query_position(
            "POINT(10.5 56.0)",
            None,
            Some(&["temperature".to_string()]),
            None,
            None,
        )
        .unwrap_err();
    assert!(format!("{err}").contains("Unknown parameter"));
}

/// `query_area` over a Denmark bbox returns a `Single` `Grid`
/// coverage whose `NdArray` length equals the product of its shape
/// dimensions (the CoverageJSON NdArray invariant). The one scan it
/// serves is on a `t` axis (#1412), without `datetime`, at its instant,
/// and over an interval around it, by area and by radius.
#[test]
fn edr_query_area_returns_grid() {
    let (engine, _guard) = dmi_engine();
    let scan = engine.get_available_times().expect("one scan")[0];
    let minute = chrono::Duration::minutes(1);
    let area = "9.0,55.0,12.0,57.5";
    for (what, result) in [
        (
            "no datetime",
            engine.query_area(area, None, None, None, None),
        ),
        (
            "instant",
            engine.query_area(area, Some((scan, scan)), None, None, None),
        ),
        (
            "interval",
            engine.query_area(area, Some((scan - minute, scan + minute)), None, None, None),
        ),
        (
            "radius",
            engine.query_radius("POINT(10.5 56)", 50_000.0, None, None, None, None),
        ),
    ] {
        let coverage = match result.expect("area query succeeds") {
            CoverageResponse::Single(qr) => qr,
            CoverageResponse::Collection(_) => panic!("ODIM area query must return Single"),
        };

        let (nx, ny) = match coverage.domain {
            DomainDescription::Grid {
                ref x,
                ref y,
                ref t,
                ..
            } => {
                assert_eq!(t.as_deref(), Some(&[scan][..]), "{what}");
                (x.len(), y.len())
            }
            other => panic!("expected Grid, got {other:?}"),
        };
        assert!(nx > 0 && ny > 0);

        let range = &coverage.ranges["reflectivity"];
        assert_eq!(range.shape, vec![1, ny, nx], "{what}");
        assert_eq!(range.axis_names, vec!["t", "y", "x"], "{what}");
        assert_eq!(
            range.values.len(),
            ny * nx,
            "NdArray length must equal the product of shape dims"
        );
        assert_eq!(range.precision, ValuePrecision::F32);
    }
}

/// An unbounded area query (`datetime = None`) over a catalog with more
/// entries than the shared area budget allows at the composite's
/// resolution (65 timesteps × the native cells ≫ `MAX_AREA_VALUES`, #673)
/// is coarsened evenly to fit and says so (#1436), rather than allocating a
/// hundreds-of-MB coverage cube or refusing a request a coarser grid
/// serves; a narrow window is native again. Builds a 65-file catalog by
/// copying the DMI fixture to distinct 5-minute-spaced timestamps.
#[test]
fn edr_query_area_coarsens_too_many_timesteps_to_fit() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/odim-dmi-fixture.h5")
        .canonicalize()
        .expect("fixture path canonicalises");
    // 65 files at 5-min spacing from 2026-05-14 00:00 — far over the
    // 1M-value budget at the 256 × 256 area grid.
    for i in 0..65 {
        let total_min = i * 5;
        let hh = total_min / 60;
        let mm = total_min % 60;
        let name = format!("dk.com.20260514{hh:02}{mm:02}.500_max.h5");
        std::fs::copy(&src, dir.path().join(name)).expect("copy fixture");
    }

    let config = OdimConfig {
        filename_template: Some("dk.com.%Y%m%d%H%M.500_max.h5".into()),
        filename_pattern: None,
        timestamp_format: None,
        parameter: Some("reflectivity".into()),
        unit: Some("dBZ".into()),
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine = engine_odim::OdimEngine::new(
        "dmi-cap-test",
        Some(dir.path().to_str().expect("utf8 fixture path")),
        &config,
    )
    .expect("engine builds over the 65-file catalog");

    let grid = |datetime| {
        let Ok(CoverageResponse::Single(qr)) =
            engine.query_area("9.0,55.0,12.0,57.5", datetime, None, None, None)
        else {
            panic!("the area is answered");
        };
        let DomainDescription::Grid {
            x, y, t, coarsened, ..
        } = qr.domain
        else {
            panic!("expected a Grid");
        };
        let steps = t.expect("a t axis").len();
        assert_eq!(
            qr.ranges["reflectivity"].shape,
            vec![steps, y.len(), x.len()]
        );
        (steps, x.len() * y.len(), coarsened)
    };

    // A narrow datetime range fits at the composite's resolution.
    use chrono::{TimeZone, Utc};
    let start = Utc.with_ymd_and_hms(2026, 5, 14, 0, 0, 0).unwrap();
    let end = Utc.with_ymd_and_hms(2026, 5, 14, 0, 10, 0).unwrap();
    let (steps, native_cells, coarsened) = grid(Some((start, end)));
    assert_eq!(steps, 3);
    assert!(coarsened.is_none(), "native: {coarsened:?}");
    assert!(65 * native_cells > ds_core::feature::MAX_AREA_VALUES);

    // No datetime filter → all 65 entries → coarsened to fit the budget.
    let (steps, cells, coarsened) = grid(None);
    assert_eq!(steps, 65);
    assert!(steps * cells <= ds_core::feature::MAX_AREA_VALUES);
    assert!(cells < native_cells, "{cells} vs {native_cells}");
    let resolution = coarsened.expect("says it was coarsened");
    for axis in 0..2 {
        assert!(
            resolution.served[axis] > resolution.native[axis],
            "{resolution:?}"
        );
    }
}

/// A `POLYGON(...)` area query masks cells outside the ring to
/// `None`. A degenerate thin triangle leaves most of its bbox grid
/// masked, so the masked-cell count is strictly positive.
#[test]
fn edr_query_area_masks_outside_polygon() {
    let (engine, _guard) = dmi_engine();
    let result = engine
        .query_area(
            "POLYGON((9.0 55.0, 12.0 55.0, 9.0 57.0, 9.0 55.0))",
            None,
            None,
            None,
            None,
        )
        .expect("polygon area query succeeds");
    let coverage = match result {
        CoverageResponse::Single(qr) => qr,
        CoverageResponse::Collection(_) => panic!("expected Single"),
    };
    let range = &coverage.ranges["reflectivity"];
    let masked = range.values.iter().filter(|v| v.is_none()).count();
    assert!(
        masked > 0,
        "a thin triangle must leave some bbox cells outside the polygon"
    );
}

// ---------------------------------------------------------------------------
// PolarVolumeEngine — ODIM polar-volume (PVOL) MapEngine
// ---------------------------------------------------------------------------

/// End-to-end render against the real FMI Vihti polar volume
/// (`testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5`).
///
/// The 15 MB fixture is **not committed to git**, so this test skips
/// gracefully when it is absent — CI stays green; a local checkout
/// with the fixture exercises the full PVOL render pipeline.
#[test]
fn pvol_engine_renders_fmi_vihti_volume() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_engine_renders_fmi_vihti_volume: fixture absent at {fixture:?}");
        return;
    }

    // The PVOL engine scans a directory; point it at the directory the
    // fixture lives in.
    let data_dir = fixture
        .parent()
        .expect("fixture has a parent directory")
        .to_str()
        .expect("utf8 fixture dir");

    // `odim-volume` ignores `parameter`/`unit`; both may be `None`.
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };

    let engine = engine_odim::PolarVolumeEngine::new("fivih-pvol-test", Some(data_dir), &config)
        .expect("PolarVolumeEngine::new over the PVOL directory");

    // The source expands into per-site collections. Take the Vihti
    // site view and render through it.
    let view = engine.site_view("fivih", "fivih-pvol-test-fivih");

    let info = view.raster_info();
    assert_eq!(info.native_crs, "CRS:84");
    assert!(!info.times.is_empty(), "PVOL site must have a timestep");
    assert!(
        info.spatial_extent.is_some(),
        "PVOL site must report a coverage bbox"
    );

    // The FMI Vihti lowest sweep exposes TH (and DBZH); the
    // parameters are **bare quantities** — no `fivih:` prefix.
    let params: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
    assert!(
        !params.is_empty(),
        "expected bare-quantity parameters, got {:?}",
        info.parameters
    );
    assert!(
        params.iter().all(|n| !n.contains(':')),
        "per-site parameters must be bare quantities, got {params:?}"
    );
    // Prefer TH if present (every FMI lowest sweep carries it), else any.
    let render_param = if params.contains(&"TH") {
        "TH"
    } else if params.contains(&"DBZH") {
        "DBZH"
    } else {
        params[0]
    }
    .to_string();

    // Render a tile over the radar's coverage bbox. Vihti sits near
    // 24.50°E, 60.56°N; a ~2° box centred there is well inside the
    // ~250 km sweep, so a real volume must produce some echoes.
    let bbox = [23.4, 59.6, 25.6, 61.5];
    let tile = view
        .get_raster_tile(
            bbox,
            128,
            128,
            view.resolve_time(None, None),
            &OutputCrs::Wgs84,
            Some(&render_param),
            None,
            None,
        )
        .expect("PVOL site get_raster_tile over the coverage bbox");

    assert_eq!(tile.width, 128);
    assert_eq!(tile.height, 128);
    assert_eq!(tile.values.len(), 128 * 128);
    let non_none = tile.values.iter_values().filter(|v| v.is_some()).count();
    assert!(
        non_none > 0,
        "a render over the radar's own coverage bbox must sample some \
         non-None values (parameter {render_param})"
    );
}

/// `VolumeEngine` surface on the real FMI Vihti volume: sample the polar
/// volume into a 3-D point cloud and encode it as a 3D Tiles `.pnts` tile +
/// `tileset.json` via `ds-3dtiles`. Skips when the uncommitted fixture is
/// absent (CI stays green).
#[test]
fn pvol_volume_engine_emits_point_cloud() {
    use ds_core::volume::VolumeEngine;

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_volume_engine_emits_point_cloud: fixture absent at {fixture:?}");
        return;
    }
    let data_dir = fixture
        .parent()
        .expect("fixture has a parent directory")
        .to_str()
        .expect("utf8 fixture dir");

    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine = engine_odim::PolarVolumeEngine::new("fivih-vol-test", Some(data_dir), &config)
        .expect("PolarVolumeEngine::new over the PVOL directory");
    let view = engine.site_view("fivih", "fivih-vol-test-fivih");

    // Metadata surface.
    let vinfo = view.volume_info();
    assert!(
        !vinfo.quantities.is_empty(),
        "PVOL site must advertise quantities"
    );
    assert!(!vinfo.times.is_empty(), "PVOL site must have a valid time");
    assert!(!vinfo.default_quantity.is_empty());

    // Sample the full volume into a point cloud (default quantity, latest
    // time, a 5 dBZ floor).
    let cloud = view
        .read_point_cloud(None, None, Some(5.0), None)
        .expect("read_point_cloud over the real volume");
    assert!(
        !cloud.points.is_empty(),
        "a real volume must yield echo points"
    );

    // RTC center is the antenna's ECEF position (geocentric radius ~6.36e6 m
    // at 60.6°N); the per-point offsets are small and finite.
    let rtc_mag =
        (cloud.rtc_center[0].powi(2) + cloud.rtc_center[1].powi(2) + cloud.rtc_center[2].powi(2))
            .sqrt();
    assert!(
        (6.0e6..6.6e6).contains(&rtc_mag),
        "RTC center near Earth radius, got {rtc_mag}"
    );
    for p in &cloud.points {
        assert!(p.offset.iter().all(|c| c.is_finite()), "finite offsets");
        let d = (p.offset[0].powi(2) + p.offset[1].powi(2) + p.offset[2].powi(2)).sqrt();
        assert!(d < 350_000.0, "point within sweep range, got {d} m");
        assert!(p.value >= 5.0, "min_value floor honoured, got {}", p.value);
    }

    // Region is a sane geodetic box (radians/metres) around Vihti.
    let [w, s, e, n, min_h, max_h] = cloud.region;
    assert!(w < e && s < n, "region ordered: {:?}", cloud.region);
    assert!(
        (0.40..0.60).contains(&e),
        "east edge near ~25-29°E, got {e}"
    );
    assert!(
        (1.00..1.15).contains(&n),
        "north edge near ~58-63°N, got {n}"
    );
    assert!(
        min_h > 0.0 && min_h < max_h && max_h < 25_000.0,
        "heights sane: {min_h}..{max_h}"
    );

    // Encode through ds-3dtiles: a valid .pnts tile + a tileset.json.
    let cmap =
        ds_render::LutColorMap::from_builtin(ds_render::BuiltinColormap::RadarDbz, -32.0, 95.0);
    let pnts = ds_3dtiles::encode_pnts(&cloud, &cmap).expect("encode pnts");
    assert_eq!(&pnts[0..4], b"pnts", "pnts magic");
    let byte_len = u32::from_le_bytes(pnts[8..12].try_into().unwrap()) as usize;
    assert_eq!(
        byte_len,
        pnts.len(),
        "pnts byteLength matches actual length"
    );

    let tileset = ds_3dtiles::tileset_json(&cloud, "content.pnts").expect("tileset json");
    assert!(
        tileset.contains("\"content.pnts\""),
        "tileset names content"
    );
    assert!(
        tileset.contains("\"region\""),
        "tileset has a region bounding volume"
    );

    // An unknown quantity is a clear InvalidParameter (→ 400), not a
    // "no echoes" LocationNotFound (→ 404).
    assert!(
        matches!(
            view.read_point_cloud(Some("NOSUCHQ"), None, None, None),
            Err(ds_core::error::DataServerError::InvalidParameter(_))
        ),
        "unknown quantity must be InvalidParameter"
    );
}

/// `VolumeEngine::read_voxel_grid` on the real FMI Vihti volume: resample the
/// polar volume into a regular cylindrical voxel grid. Skips when the
/// uncommitted fixture is absent.
#[test]
fn pvol_volume_engine_voxel_grid() {
    use ds_core::volume::VolumeEngine;

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_volume_engine_voxel_grid: fixture absent at {fixture:?}");
        return;
    }
    let data_dir = fixture.parent().unwrap().to_str().unwrap();
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine = engine_odim::PolarVolumeEngine::new("fivih-voxel-test", Some(data_dir), &config)
        .expect("PolarVolumeEngine::new");
    let view = engine.site_view("fivih", "fivih-voxel-test-fivih");

    // A modest grid keeps the test quick.
    let dims = [48, 180, 24];
    let grid = view
        .read_voxel_grid(Some("DBZH"), None, Some(dims), None)
        .expect("read_voxel_grid over the real volume");

    assert_eq!(grid.dims, dims);
    assert_eq!(
        grid.values.len(),
        dims[0] * dims[1] * dims[2],
        "values tile the grid"
    );
    assert_eq!(grid.quantity, "DBZH");
    assert_eq!(grid.angle_range, [0.0, std::f64::consts::TAU]);
    assert!(
        grid.radius_range[1] > 100_000.0,
        "coverage radius is ~250 km"
    );
    assert!(grid.height_range[1] > 0.0 && grid.height_range[0] == 0.0);

    // Real echoes are present — cells *above* the clear-air floor (#360 fills
    // clear air with exactly `NO_ECHO_FLOOR_DBZ`, so `valid_count()` alone, which
    // now also counts those floor cells, would no longer prove "has echo"). Uses
    // `>` (not `>=`): an echo measured at exactly the floor is indistinguishable
    // from clear air at the grid level — fine here, precip is well above −32 dBZ.
    let echoes = grid
        .values
        .iter()
        .filter(|v| **v > ds_core::volume::NO_ECHO_FLOOR_DBZ)
        .count();
    assert!(
        echoes > 0,
        "a real volume must yield echo voxels above the floor"
    );
    // …but not every cell is finite — the cone of silence + below the lowest
    // sweep + out-of-range stay NaN (no fabricated data).
    assert!(
        grid.valid_count() < grid.values.len(),
        "expect NaN gaps (cone of silence etc.)"
    );
    // Every sampled value is a finite dBZ in a sane band.
    for v in grid.values.iter().filter(|v| v.is_finite()) {
        assert!((-40.0..100.0).contains(v), "sane dBZ, got {v}");
    }
}

/// `VolumeEngine::read_cells` (#367) on the real FMI Vihti volume, which holds
/// a strong (≈59 dBZ) convective storm: segmentation must find at least one
/// cell with physically sane attributes, and the per-volume cell-set memo must
/// hit on a repeat call. Skips when the uncommitted fixture is absent.
#[test]
fn pvol_volume_engine_read_cells() {
    use ds_core::cells::CellExtractionOptions;
    use ds_core::volume::{CellQuery, VolumeEngine};

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_volume_engine_read_cells: fixture absent at {fixture:?}");
        return;
    }
    let data_dir = fixture.parent().unwrap().to_str().unwrap();
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine = engine_odim::PolarVolumeEngine::new("fivih-cells-test", Some(data_dir), &config)
        .expect("PolarVolumeEngine::new");
    let view = engine.site_view("fivih", "fivih-cells-test-fivih");

    let query = CellQuery {
        quantity: Some("DBZH".into()),
        dims: Some([48, 180, 24]), // modest grid keeps the test quick
        extraction: CellExtractionOptions {
            threshold: 35.0,
            min_volume_km3: 5.0,
            max_cells: 64,
        },
        track_scans: 4, // only one volume retained — window clamps to it
        ..CellQuery::default()
    };

    let m0 = engine_odim::cell_set_cache_metrics().misses;
    let product = view.read_cells(&query).expect("read_cells over the volume");

    // One retained volume ⇒ one scan in the window, even with track_scans=4.
    assert_eq!(product.cell_sets.len(), 1);
    let (time, set) = product.target();
    assert_eq!(set.time, *time);
    assert_eq!(set.quantity, "DBZH");
    assert!(
        !set.cells.is_empty(),
        "the fixture's 59 dBZ storm must segment into at least one cell"
    );
    let strongest = set
        .cells
        .iter()
        .map(|c| c.max_dbz)
        .fold(f64::NEG_INFINITY, f64::max);
    // The native-resolution peak is ≈59 dBZ; cell-centre resampling onto the
    // modest test grid misses it: 43.26 dBZ (45.86 at default dims).
    // This is nearest-gate subsampling, not smoothing; see
    // docs/odim-voxel-validation.md for range/resolution comparisons.
    assert!(
        (40.0..50.0).contains(&strongest),
        "fixture storm peak on this grid ≈43 dBZ, got {strongest}"
    );
    for cell in &set.cells {
        assert!(cell.max_dbz >= 35.0, "member values reach the threshold");
        assert!(
            cell.echo_top_m > cell.base_m && cell.echo_top_m < 20_000.0 + 1_000.0,
            "echo top within the sampled ceiling: {} vs base {}",
            cell.echo_top_m,
            cell.base_m
        );
        assert!(cell.volume_km3 >= 5.0, "speckle floor respected");
        assert!(cell.area_km2 > 0.0);
        assert!(cell.max_vil_kg_m2 > 0.0, "a 59 dBZ storm carries VIL");
        assert!(
            cell.footprint.len() >= 4 && cell.footprint.first() == cell.footprint.last(),
            "closed footprint ring"
        );
        // Footprint and centroid sit within coverage of the Vihti radar.
        for v in &cell.footprint {
            assert!((v[0] - 24.5).abs() < 5.0 && (v[1] - 60.6).abs() < 3.0);
        }
        let [min_e, min_n, min_u, max_e, max_n, max_u] = cell.bbox_enu_m;
        assert!(min_e < max_e && min_n < max_n && min_u < max_u);
    }
    // Single scan ⇒ one single-point track per cell, no motion yet.
    assert_eq!(product.tracks.tracks.len(), set.cells.len());
    assert!(product.tracks.tracks.iter().all(|t| t.motion_ms.is_none()));
    let m1 = engine_odim::cell_set_cache_metrics().misses;
    assert!(m1 > m0, "first segmentation is a cache miss");

    // Repeat: the per-volume memo must serve the second call.
    let h0 = engine_odim::cell_set_cache_metrics().hits;
    let again = view.read_cells(&query).expect("read_cells repeat");
    let h1 = engine_odim::cell_set_cache_metrics().hits;
    assert!(h1 > h0, "repeat segmentation is a cache hit");
    assert_eq!(again.cell_sets[0].1.cells.len(), set.cells.len());

    // A non-reflectivity quantity is a clean 400, not a panic or a bogus run.
    let bad = view.read_cells(&CellQuery {
        quantity: Some("VRADH".into()),
        ..query.clone()
    });
    assert!(
        matches!(
            bad,
            Err(ds_core::error::DataServerError::InvalidParameter(_))
        ),
        "cells on a velocity quantity must be InvalidParameter"
    );
}

/// The derived `CELLS` map layer (#367) on the real FMI Vihti volume: the
/// overlay must be advertised as a WMS/Maps/Tiles parameter (but NOT as an
/// EDR quantity or 3D Tiles quantity), and `get_raster_tile` must paint the
/// storm's outlines/markers/tracks at dBZ values inside the coverage and an
/// empty tile far away. Skips when the uncommitted fixture is absent.
#[test]
fn pvol_cells_raster_layer() {
    use ds_core::map_engine::{MapEngine, OutputCrs};
    use ds_core::volume::VolumeEngine;

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_cells_raster_layer: fixture absent at {fixture:?}");
        return;
    }
    let data_dir = fixture.parent().unwrap().to_str().unwrap();
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine =
        engine_odim::PolarVolumeEngine::new("fivih-cells-wms-test", Some(data_dir), &config)
            .expect("PolarVolumeEngine::new");
    let view = engine.site_view("fivih", "fivih-cells-wms-test-fivih");

    // Advertised on the map-layer list, with the bare quantities still first…
    let info = view.raster_info();
    assert!(
        info.parameters
            .iter()
            .any(|p| p.name == engine_odim::cells::CELLS_PARAMETER && p.title == "Storm cells"),
        "CELLS layer advertised in raster_info().parameters"
    );
    assert_ne!(
        info.parameter,
        engine_odim::cells::CELLS_PARAMETER,
        "default parameter stays a real quantity"
    );
    // …but never as an EDR quantity or a 3D Tiles quantity.
    use ds_core::edr_engine::EdrEngine;
    assert!(
        !EdrEngine::get_parameters(&view)
            .iter()
            .any(|q| q == engine_odim::cells::CELLS_PARAMETER),
        "CELLS must not leak into the EDR quantity list"
    );
    assert!(
        !view
            .volume_info()
            .quantities
            .iter()
            .any(|(q, _)| q == engine_odim::cells::CELLS_PARAMETER),
        "CELLS must not leak into the 3D Tiles quantity menu"
    );

    // Render over the radar's coverage: the storm's outlines/markers/tracks
    // paint dBZ values.
    let tile = view
        .get_raster_tile(
            [19.5, 57.6, 29.5, 63.6],
            512,
            512,
            view.resolve_time(None, None),
            &OutputCrs::Wgs84,
            Some(engine_odim::cells::CELLS_PARAMETER),
            None,
            None,
        )
        .expect("CELLS raster over coverage");
    assert_eq!((tile.width, tile.height), (512, 512));
    let painted: Vec<f64> = tile.values.iter_values().flatten().collect();
    assert!(
        !painted.is_empty(),
        "the fixture storm must paint at least one outline"
    );
    for v in &painted {
        // The code's invariant is only `>= threshold` — an upper bound would
        // pin this fixture's accident and spuriously fail on a hail scan.
        assert!(
            (35.0_f64..).contains(v),
            "painted values are cell max dBZ (>= threshold), got {v}"
        );
    }

    // Same request through Web Mercator paints too (axis-order/projection
    // sanity for the painted path).
    let merc = view
        .get_raster_tile(
            [19.5, 57.6, 29.5, 63.6],
            512,
            512,
            view.resolve_time(None, None),
            &OutputCrs::WebMercator,
            Some(engine_odim::cells::CELLS_PARAMETER),
            None,
            None,
        )
        .expect("CELLS raster in Web Mercator");
    assert!(!merc.is_empty());

    // A viewport far outside coverage renders an empty (transparent) tile.
    let far = view
        .get_raster_tile(
            [-10.0, 40.0, -5.0, 45.0],
            256,
            256,
            view.resolve_time(None, None),
            &OutputCrs::Wgs84,
            Some(engine_odim::cells::CELLS_PARAMETER),
            None,
            None,
        )
        .expect("CELLS raster far away");
    assert!(far.is_empty(), "off-coverage viewport is transparent");
}

/// WMS GetFeatureInfo on the `CELLS` layer (#1100) over the real FMI Vihti
/// storm: picking the pixel a cell's marker is centred on answers that
/// cell, with the track id and attributes of the product the layer draws;
/// a pixel far from every cell answers nothing. Skips when the uncommitted
/// fixture is absent.
#[test]
fn pvol_cells_pick_answers_the_cell_the_layer_draws() {
    use ds_core::feature_pick::FeaturePick;
    use ds_core::volume::{CellQuery, VolumeEngine};
    use engine_odim::cells::CELLS_PARAMETER;

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_cells_pick_answers_the_cell_the_layer_draws: fixture absent");
        return;
    }
    let data_dir = fixture.parent().unwrap().to_str().unwrap();
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine = engine_odim::PolarVolumeEngine::new("fivih-cells-pick", Some(data_dir), &config)
        .expect("PolarVolumeEngine::new");
    let view = engine.site_view("fivih", "fivih-cells-pick-fivih");
    assert!(view.layer_picks_features(CELLS_PARAMETER));
    assert!(!view.layer_picks_features("DBZH"));

    // The product the layer draws: DBZH at the engine's default grid, six
    // scans tracked behind (one volume here).
    let product = view
        .read_cells(&CellQuery {
            quantity: Some("DBZH".into()),
            track_scans: 6,
            ..CellQuery::default()
        })
        .expect("read_cells");
    let (time, set) = product.target();

    // A 512 × 512 CRS:84 map over the coverage, as the layer test draws it.
    let bbox = [19.5, 57.6, 29.5, 63.6];
    let tile = view
        .get_raster_tile(
            bbox,
            512,
            512,
            view.resolve_time(None, None),
            &OutputCrs::Wgs84,
            Some(CELLS_PARAMETER),
            None,
            None,
        )
        .expect("CELLS raster");
    let output_crs = OutputCrs::Wgs84;
    let pick = |(lon, lat): (f64, f64)| {
        let h = 10.0 / 512.0 / 2.0;
        FeaturePick {
            parameter: Some(CELLS_PARAMETER),
            map: ds_core::feature_pick::PickMap {
                output_crs: &output_crs,
                wgs84_bbox: [lon - h, lat - h, lon + h, lat + h],
                width: 1,
                height: 1,
            },
            pixel: (0, 0),
            point: (lon, lat),
            time: Some(*time),
            reference_time: None,
            z: None,
            limit: 5,
        }
    };
    let mut checked = 0;
    for cell in &set.cells {
        // The pixel the layer centres the cell's `+` marker on.
        let i = ((cell.centroid[0] - bbox[0]) / 10.0 * 512.0).round();
        let j = ((bbox[3] - cell.centroid[1]) / 6.0 * 512.0).round();
        let centre = (
            bbox[0] + (i + 0.5) * 10.0 / 512.0,
            bbox[3] - (j + 0.5) * 6.0 / 512.0,
        );
        let outline = Geometry::Polygon {
            exterior: cell.footprint.clone(),
            holes: Vec::new(),
        };
        if !outline.contains(centre.0, centre.1) {
            continue;
        }
        // The layer paints the cell's marker there, at its max dBZ.
        let painted = tile.values.value_at(j as usize * 512 + i as usize);
        assert!(painted.is_some(), "marker of cell {}", cell.label);

        let picked = view.pick_features(&pick(centre)).expect("pick");
        assert_eq!(picked.number_matched, 1, "cell {}", cell.label);
        let feature = &picked.features[0];
        let track = product
            .tracks
            .track_for(*time, cell.label)
            .expect("tracked");
        assert_eq!(feature.id, track.id);
        let max_dbz = feature
            .properties
            .iter()
            .find(|(n, _)| n == "max_dbz")
            .and_then(|(_, v)| v.as_f64())
            .unwrap();
        assert!(
            (max_dbz - cell.max_dbz).abs() <= 0.05,
            "{max_dbz} vs {}",
            cell.max_dbz
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "some cell's centroid pixel lies inside its outline"
    );

    // Far from every cell, inside the coverage: nothing.
    let picked = view.pick_features(&pick((20.0, 58.0))).expect("pick");
    assert_eq!(picked.number_matched, 0);
    // The moments draw values, not features.
    assert!(view
        .pick_features(&FeaturePick {
            parameter: Some("DBZH"),
            ..pick((20.0, 58.0))
        })
        .is_err());
}

/// Regression guard for SMHI signed-integer PVOL: SMHI ships its moments as
/// **signed `i16`** (DBZH `gain=0.01`, sentinels `nodata=-32768` /
/// `undetect=-32767` — only representable as signed), which the original
/// u8→u16→f64 probe chain rejected as `UnsupportedPixelType`. The moment then
/// failed to decode, so every Swedish site returned no data on 3D Tiles / WMS /
/// EDR (the symptom: a 404 with the quantity menu still populated). The added
/// i16 probe fixes it. The 21 MB Kiruna fixture is **not committed to git**, so
/// the test skips gracefully when absent.
#[test]
fn pvol_smhi_signed_i16_moment_decodes() {
    use engine_odim::reader::RawPixels;

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-smhi-pvol/radar_kiruna_qcvol_202606111000.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_smhi_signed_i16_moment_decodes: fixture absent at {fixture:?}");
        return;
    }
    let bytes = ds_storage::bytes::Bytes::from(
        std::fs::read(&fixture).expect("read SMHI PVOL fixture bytes"),
    );
    let volume = engine_odim::pvol::read_polar_volume(&bytes).expect("parse SMHI PVOL fixture");
    assert_eq!(volume.site.nod.as_deref(), Some("sekrn"), "Kiruna NOD");

    // The DBZH moment in the lowest sweep — SMHI's signed scaled-integer
    // encoding (gain 0.01, signed-only sentinels).
    let sweep = volume.sweeps.first().expect("at least one sweep");
    let moment = sweep
        .moments
        .iter()
        .find(|m| m.quantity == "DBZH")
        .expect("DBZH moment present in the lowest sweep");
    // gain is stored f32 in the file, so compare with tolerance; the
    // signed-only sentinels are exact integers.
    assert!(
        (moment.gain - 0.01).abs() < 1e-6,
        "gain ≈ 0.01, got {}",
        moment.gain
    );
    assert_eq!(moment.nodata, -32768.0);
    assert_eq!(moment.undetect, -32767.0);

    // The decode that previously returned `Err(UnsupportedPixelType)`.
    let raw = engine_odim::pvol::read_moment_pixels(
        &bytes,
        &moment.dataset_path,
        sweep.nrays,
        sweep.nbins,
    )
    .expect("decode the signed-i16 DBZH moment");
    assert!(
        matches!(raw, RawPixels::I16(_)),
        "SMHI DBZH must decode as signed i16"
    );
    assert_eq!(raw.shape(), (sweep.nrays, sweep.nbins));

    // The signed sentinels mask (→ None); real cells decode to a sane dBZ band
    // via `raw * gain + offset`. Scan every sweep's DBZH moment so the
    // "has echo" assertion doesn't hinge on a single clear-air sweep.
    let mut finite = 0usize;
    for sweep in &volume.sweeps {
        let Some(m) = sweep.moments.iter().find(|m| m.quantity == "DBZH") else {
            continue;
        };
        let raw = engine_odim::pvol::read_moment_pixels(
            &bytes,
            &m.dataset_path,
            sweep.nrays,
            sweep.nbins,
        )
        .expect("decode i16 DBZH moment");
        let (h, w) = raw.shape();
        for r in 0..h {
            for c in 0..w {
                if let Some(v) = raw.sample(r, c, m.gain, m.offset, m.nodata, Some(m.undetect)) {
                    assert!((-40.0..100.0).contains(&v), "sane dBZ, got {v}");
                    finite += 1;
                }
            }
        }
    }
    assert!(
        finite > 0,
        "the SMHI volume must yield some finite echo cells once i16 decodes"
    );
}

/// End-to-end `FeatureEngine` surface on the real FMI Vihti volume: the
/// owning `PolarVolumeEngine` exposes its sites as a Features collection (one
/// Point Feature per site). Skips when the uncommitted 15 MB fixture is absent.
#[test]
fn pvol_engine_exposes_sites_as_features() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_engine_exposes_sites_as_features: fixture absent at {fixture:?}");
        return;
    }
    let data_dir = fixture
        .parent()
        .expect("fixture has a parent directory")
        .to_str()
        .expect("utf8 fixture dir");

    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };

    let engine =
        engine_odim::PolarVolumeEngine::new("radar-fi-volume-local-h5", Some(data_dir), &config)
            .expect("PolarVolumeEngine::new over the PVOL directory");

    // Inventory page: one Point Feature per site; fivih (Vihti) must be present.
    let page = FeatureEngine::get_features(&engine, &FeatureQuery::default()).unwrap();
    assert!(
        page.number_matched.is_some_and(|n| n >= 1),
        "at least the Vihti site"
    );
    assert_eq!(page.number_returned, page.features.len());
    assert_eq!(
        Some(FeatureEngine::feature_count(&engine)),
        page.number_matched,
        "feature_count agrees with the unpaged match count"
    );
    assert!(
        FeatureEngine::spatial_extent(&engine).is_some(),
        "inventory has a spatial extent"
    );

    let fivih = FeatureEngine::get_feature(&engine, "fivih").expect("fivih site feature");
    assert_eq!(fivih.id, "fivih");
    match fivih.geometry.as_ref() {
        Geometry::Point { x, y } => {
            assert!(
                (23.0..26.0).contains(x) && (59.0..62.0).contains(y),
                "Vihti antenna sits near 24.5E/60.5N, got {x},{y}"
            );
        }
        other => panic!("expected Point geometry, got {other:?}"),
    }
    // `quantities` is a non-empty List of *bare* quantity codes (no `nod:`).
    match fivih.properties.get("quantities") {
        Some(PropertyValue::List(items)) => {
            assert!(!items.is_empty(), "site advertises measured quantities");
            assert!(
                items
                    .iter()
                    .all(|q| matches!(q, PropertyValue::String(s) if !s.contains(':'))),
                "quantities must be bare codes, got {items:?}"
            );
        }
        other => panic!("quantities must be a List, got {other:?}"),
    }
    // `collection` points at the per-site EDR/WMS collection id.
    assert_eq!(
        fivih.properties.get("collection"),
        Some(&PropertyValue::String(
            "radar-fi-volume-local-h5-fivih".into()
        ))
    );

    // Unknown site → FeatureNotFound (→ 404 at the API layer).
    assert!(matches!(
        FeatureEngine::get_feature(&engine, "nope"),
        Err(ds_core::error::DataServerError::FeatureNotFound(_))
    ));

    // A bbox over Vihti's antenna keeps fivih in the result.
    let bbox = Bbox::new(23.4, 59.6, 25.6, 61.5).unwrap();
    let in_box = FeatureEngine::get_features(
        &engine,
        &FeatureQuery {
            bbox: Some(bbox),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        in_box.features.iter().any(|f| f.id == "fivih"),
        "fivih antenna falls inside the query bbox"
    );
}

/// Exercises the PVOL engine's **remote (S3/HTTP) scan** end-to-end
/// without a network: a `ds_storage::DataStore` backed by
/// `object_store`'s `LocalFileSystem` behaves like S3 for `list` /
/// `get`, so building one over `testdata/radar-fmi-pvol/` drives the
/// real remote code path — the same trick PR #182 used for the COMP
/// engine.
///
/// Asserts the Vihti (`fivih`) volume is discovered with its
/// 13 elevation sweeps. The 15 MB fixture is **not committed to git**,
/// so the test skips gracefully when it is absent.
#[test]
fn pvol_engine_remote_scan_discovers_fmi_volume() {
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/radar-fmi-pvol");
    let fixture = fixture_dir.join("202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_engine_remote_scan_discovers_fmi_volume: fixture absent");
        return;
    }

    // A `DataStore` over the fixture directory — `LocalFileSystem`
    // exercises the same `list`/`get` surface the S3 backend does.
    let (store, _base) = ds_storage::build_store(
        fixture_dir
            .canonicalize()
            .expect("fixture dir canonicalises")
            .to_str()
            .expect("utf8 fixture dir"),
    )
    .expect("build a DataStore over the fixture directory");

    // The FMI Vihti polar volume is a multi-sweep elevation stack
    // (9 distinct angles, 0.3°–9°, with low-elevation split cuts) —
    // assert that directly from the parsed fixture so the remote-scan
    // path below is verified against a known volume shape.
    let bytes =
        ds_storage::bytes::Bytes::from(std::fs::read(&fixture).expect("read PVOL fixture bytes"));
    let volume = engine_odim::pvol::read_polar_volume(&bytes).expect("parse PVOL fixture");
    assert_eq!(volume.site.nod.as_deref(), Some("fivih"));
    assert!(
        volume.sweeps.len() >= 9,
        "FMI Vihti volume has ≥9 elevation sweeps, got {}",
        volume.sweeps.len()
    );

    // Empty prefix scans the store root, where the fixture lives.
    let engine =
        engine_odim::PolarVolumeEngine::new_remote_for_test("fivih-remote-test", store, "")
            .expect("PolarVolumeEngine remote scan over the fixture directory");

    // The `fivih` site must surface — view it as a per-site collection.
    assert!(
        engine.sites().iter().any(|(n, _)| n == "fivih"),
        "remote scan must discover the `fivih` site, got {:?}",
        engine.sites()
    );
    let view = engine.site_view("fivih", "fivih-remote-test-fivih");

    let info = view.raster_info();
    assert_eq!(info.native_crs, "CRS:84");
    assert!(
        !info.times.is_empty(),
        "remote scan must discover the volume's timestep"
    );
    assert!(
        info.spatial_extent.is_some(),
        "remote scan must report a coverage bbox"
    );

    // Parameters are bare quantities (no `fivih:` prefix).
    let params: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
    assert!(
        !params.is_empty() && params.iter().all(|n| !n.contains(':')),
        "remote scan must discover bare-quantity parameters, got {:?}",
        info.parameters
    );

    // A render over the radar's coverage bbox proves the
    // streamed-then-parsed volume is intact end-to-end.
    let render_param = params
        .iter()
        .find(|n| **n == "TH")
        .or_else(|| params.iter().find(|n| **n == "DBZH"))
        .copied()
        .unwrap_or(params[0])
        .to_string();
    let tile = view
        .get_raster_tile(
            [23.4, 59.6, 25.6, 61.5],
            64,
            64,
            view.resolve_time(None, None),
            &OutputCrs::Wgs84,
            Some(&render_param),
            None,
            None,
        )
        .expect("render of the remotely-scanned volume succeeds");
    assert_eq!(tile.values.len(), 64 * 64);
    assert!(
        tile.values.iter_values().any(|v| v.is_some()),
        "a render over the radar's own coverage must sample some echoes"
    );
}

/// A `get_raster_tile` call with no `parameter` defaults to the site's
/// primary (first) quantity — a bare `LAYERS={site}` WMS / Maps request
/// renders the primary moment rather than erroring.
#[test]
fn pvol_bare_render_defaults_to_primary_quantity() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/radar-fmi-pvol/202605191050_fivih_PVOL.h5");
    if !fixture.exists() {
        eprintln!("skipping pvol_bare_render_defaults_to_primary_quantity: fixture absent");
        return;
    }
    let data_dir = fixture.parent().unwrap().to_str().unwrap();
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine =
        engine_odim::PolarVolumeEngine::new("fivih-pvol-test", Some(data_dir), &config).unwrap();
    let view = engine.site_view("fivih", "fivih-pvol-test-fivih");

    // No parameter named → render the primary quantity (Ok), not a 400.
    let tile = view
        .get_raster_tile(
            [23.4, 59.6, 25.6, 61.5],
            8,
            8,
            view.resolve_time(None, None),
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .expect("a bare (no-parameter) render must default to the primary quantity");
    assert_eq!(tile.values.len(), 8 * 8);
}

// ---------------------------------------------------------------------------
// PolarVolumeEngine — EdrEngine (M3a: sites as locations + position queries)
// ---------------------------------------------------------------------------

/// Build the per-site `PolarVolumeSiteView` for the Vihti (`fivih`)
/// radar over the local `radar-fmi-pvol` fixture directory, or `None` when
/// the (uncommitted, 15 MB) fixture is absent — so these tests skip
/// gracefully in CI. Each radar site is its own collection,
/// served by such a view; the owning engine may be dropped because the
/// view holds an `Arc` of the shared catalog.
fn pvol_fixture_view() -> Option<engine_odim::PolarVolumeSiteView> {
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/radar-fmi-pvol");
    if !fixture_dir.join("202605191050_fivih_PVOL.h5").exists() {
        return None;
    }
    let config = OdimConfig {
        filename_template: None,
        filename_pattern: None,
        timestamp_format: None,
        parameter: None,
        unit: None,
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };
    let engine = engine_odim::PolarVolumeEngine::new(
        "fivih-edr-test",
        Some(fixture_dir.to_str().expect("utf8 fixture dir")),
        &config,
    )
    .expect("PolarVolumeEngine::new over the PVOL fixture directory");
    Some(engine.site_view("fivih", "fivih-edr-test-fivih"))
}

/// `get_locations` exposes each radar site as an EDR location keyed by
/// its ODIM NOD code, with the antenna position as the point geometry.
#[test]
fn pvol_edr_get_locations_lists_sites() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_get_locations_lists_sites: fixture absent");
        return;
    };
    let locations = EdrEngine::get_locations(&view).expect("get_locations");
    assert!(
        !locations.is_empty(),
        "the PVOL fixture must surface at least one radar site"
    );
    let fivih = locations
        .iter()
        .find(|l| l.id == "fivih")
        .expect("Vihti site keyed by NOD code `fivih`");
    // Vihti sits near 24.50°E, 60.56°N.
    assert!(
        (23.5..25.5).contains(&fivih.longitude) && (60.0..61.0).contains(&fivih.latitude),
        "fivih antenna near 24.50E/60.56N, got {},{}",
        fivih.longitude,
        fivih.latitude
    );
    assert!(!fivih.label.is_empty(), "a location carries a label");
}

/// Collection metadata describes each quantity the way the query results
/// do — the ODIM table's label and unit, not the bare code without a unit
/// that the trait default would give (#273).
#[test]
fn pvol_edr_parameter_descriptions_use_the_quantity_table() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!(
            "skipping pvol_edr_parameter_descriptions_use_the_quantity_table: fixture absent"
        );
        return;
    };
    let descs = EdrEngine::get_parameter_descriptions(&view);
    assert_eq!(descs.len(), EdrEngine::get_parameters(&view).len());
    let dbzh = descs.get("DBZH").expect("the fixture carries DBZH");
    assert_eq!(dbzh.label, "DBZH — Reflectivity (horizontal)");
    assert_eq!(dbzh.unit, "dBZ");
    assert_eq!(dbzh.observed_property, "DBZH");
}

/// A position query with no `z` returns a `CoverageCollection` of
/// A position query for a point far outside the real radar's coverage
/// (Kansas vs a Finnish radar) is `LocationNotFound` (404), not HTTP 200
/// all-null — exercises the coverage-radius guard on real data.
#[test]
fn pvol_edr_position_outside_coverage_is_404() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_position_outside_coverage_is_404: fixture absent");
        return;
    };
    assert!(
        matches!(
            EdrEngine::query_position(&view, "POINT(-100 40)", None, None, None, None),
            Err(ds_core::error::DataServerError::LocationNotFound(_))
        ),
        "a point ~7000 km from the radar must be outside coverage (404)"
    );
}

/// `VerticalProfile`s — one per timestep — sampling every sweep.
#[test]
fn pvol_edr_query_position_returns_vertical_profiles() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_query_position_returns_vertical_profiles: fixture absent");
        return;
    };
    // ~30 km north of Vihti — inside the lowest sweep.
    let response = EdrEngine::query_position(&view, "POINT(24.5 60.85)", None, None, None, None)
        .expect("position query inside radar coverage");
    let coverages = match response {
        CoverageResponse::Collection(c) => c,
        CoverageResponse::Single(_) => panic!("a no-z PVOL query must return a Collection"),
    };
    assert!(!coverages.is_empty(), "fixture has at least one timestep");
    for qr in &coverages {
        match &qr.domain {
            DomainDescription::VerticalProfile { x, y, z, .. } => {
                assert!((*x - 24.5).abs() < 1e-9 && (*y - 60.85).abs() < 1e-9);
                assert!(!z.values.is_empty(), "a profile spans the sweep angles");
                for arr in qr.ranges.values() {
                    assert_eq!(arr.shape, vec![z.values.len()]);
                    assert_eq!(arr.axis_names, vec!["z".to_string()]);
                    assert_eq!(arr.precision, ValuePrecision::F32);
                }
            }
            other => panic!("expected VerticalProfile, got {other:?}"),
        }
        assert!(
            !qr.ranges.is_empty(),
            "a sweep exposes at least one quantity"
        );
    }
}

/// A position query pinned to a single `z` level returns one
/// `PointSeries` (a `Single` coverage).
#[test]
fn pvol_edr_query_position_with_z_returns_point_series() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_query_position_with_z_returns_point_series: fixture absent");
        return;
    };
    let vertical = EdrEngine::get_vertical_extent(&view).expect("PVOL has a vertical extent");
    let level = vertical.levels[0];
    let response =
        EdrEngine::query_position(&view, "POINT(24.5 60.85)", None, None, Some(&[level]), None)
            .expect("z-pinned position query");
    let result = match response {
        CoverageResponse::Single(qr) => qr,
        CoverageResponse::Collection(_) => panic!("a single-z query must return Single"),
    };
    match &result.domain {
        DomainDescription::PointSeries { z, .. } => {
            assert_eq!(z.as_ref().expect("z axis").values, vec![level]);
        }
        other => panic!("expected PointSeries, got {other:?}"),
    }
}

/// `query_location` by NOD code returns the site's vertical profiles;
/// an unknown id is `LocationNotFound` (HTTP 404), not a panic.
#[test]
fn pvol_edr_query_location_by_nod() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_query_location_by_nod: fixture absent");
        return;
    };
    let response = EdrEngine::query_location(&view, "fivih", None, None, None, None)
        .expect("query_location for the fivih site");
    let coverages = match response {
        CoverageResponse::Collection(c) => c,
        CoverageResponse::Single(_) => panic!("a no-z site query must return a Collection"),
    };
    assert!(!coverages.is_empty());
    for qr in &coverages {
        assert!(matches!(
            qr.domain,
            DomainDescription::VerticalProfile { .. }
        ));
    }

    match EdrEngine::query_location(&view, "nosuchsite", None, None, None, None) {
        Err(ds_core::error::DataServerError::LocationNotFound(_)) => {}
        other => panic!("unknown location id must be LocationNotFound, got {other:?}"),
    }
}

/// An area query collects every in-polygon radar site's coverages; a
/// polygon far from any radar is `LocationNotFound`.
#[test]
fn pvol_edr_query_area_collects_sites() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_query_area_collects_sites: fixture absent");
        return;
    };
    // A bbox enclosing Vihti (24.50E, 60.56N).
    let result = EdrEngine::query_area(&view, "23.0,59.0,26.0,62.0", None, None, None, None)
        .expect("area query enclosing the fivih site");
    match result {
        CoverageResponse::Collection(coverages) => {
            assert!(
                !coverages.is_empty(),
                "the polygon encloses fivih, so the collection is non-empty"
            );
            for qr in &coverages {
                assert!(matches!(
                    qr.domain,
                    DomainDescription::VerticalProfile { .. }
                ));
            }
        }
        CoverageResponse::Single(_) => {
            panic!("a point/observation area query must return a Collection")
        }
    }

    // A polygon far from any FMI radar matches nothing.
    match EdrEngine::query_area(&view, "0.0,0.0,1.0,1.0", None, None, None, None) {
        Err(ds_core::error::DataServerError::LocationNotFound(_)) => {}
        other => panic!("an empty area must be LocationNotFound, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// PolarVolumeEngine — EdrEngine (M4: trajectory cross-sections)
// ---------------------------------------------------------------------------

/// The view's advertised sweep angles in `lo..=hi`, as the API layer
/// resolves a `z=lo/hi` interval: a cross-section `z` names sweeps, and an
/// angle between them selects none (EDR 1.2 `/req/edr/z-response` B).
fn sweeps_between(view: &engine_odim::PolarVolumeSiteView, lo: f64, hi: f64) -> Vec<f64> {
    let vertical = EdrEngine::get_vertical_extent(view).expect("PVOL has a vertical extent");
    let band: Vec<f64> = vertical
        .levels
        .into_iter()
        .filter(|l| (lo..=hi).contains(l))
        .collect();
    assert!(!band.is_empty(), "the fixture has sweeps in {lo}..={hi}");
    band
}

/// A trajectory query returns a `Section` coverage whose composite axis
/// has one `(t, lon, lat)` triple per along-path node and whose `z`
/// axis is height above antenna in metres. The range ndarray is
/// `[nodes, z]`, and at least one cell over the radar's own coverage
/// must sample a finite value.
#[test]
fn pvol_edr_query_trajectory_returns_section() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!("skipping pvol_edr_query_trajectory_returns_section: fixture absent");
        return;
    };
    // A radar volume answers with a cross-section, not the gridded
    // engines' along-path sampling (#926): the API layer keeps its 2-D
    // LINESTRING, PNG heatmap and blocking-pool dispatch on this.
    assert_eq!(view.trajectory_shape(), TrajectoryShape::CrossSection);
    // A ~65 km north-bound leg through Vihti (~24.50°E, 60.56°N), so the
    // path crosses the radar's lowest sweep coverage along its length.
    // `z` here selects the sweeps from 0.5° to 5°, as the API layer
    // expands `z=0.5/5` into the advertised angles in range (the
    // cross-section's vertical axis is derived height).
    let coords = "LINESTRING(24.5 60.3, 24.5 60.9)";
    let band = sweeps_between(&view, 0.5, 5.0);
    let response = EdrEngine::query_trajectory(
        &view,
        coords,
        None,
        Some(&["DBZH".to_string()]),
        Some(&band),
        None,
    )
    .expect("trajectory query inside radar coverage");
    let qr = match &response {
        CoverageResponse::Single(q) => q.clone(),
        CoverageResponse::Collection(c) => {
            assert!(!c.is_empty(), "a non-empty fixture yields ≥1 section");
            c[0].clone()
        }
    };

    let (nodes, z, coverage_floor) = match &qr.domain {
        DomainDescription::Section {
            nodes,
            z,
            coverage_floor,
        } => (nodes, z, coverage_floor),
        other => panic!("expected Section domain, got {other:?}"),
    };
    assert!(
        nodes.len() >= 2,
        "Section path must keep ≥2 along-path nodes"
    );
    assert!(z.values.len() >= 2, "Section z axis must have ≥2 levels");

    // Lowest-beam coverage floor (#514): one finite value per node. The
    // path passes over the radar, so the floor is a shallow "V" — both
    // endpoints sit above its minimum.
    let floor = coverage_floor.as_ref().expect("PVOL section carries floor");
    assert_eq!(floor.len(), nodes.len());
    assert!(floor.iter().all(|h| h.is_finite() && *h >= 0.0));
    let fmin = floor.iter().cloned().fold(f64::INFINITY, f64::min);
    assert!(
        floor[0] > fmin && floor[nodes.len() - 1] > fmin,
        "floor must dip near the radar and rise toward both path ends"
    );

    let dbzh = qr.ranges.get("DBZH").expect("DBZH range");
    assert_eq!(dbzh.shape, vec![nodes.len(), z.values.len()]);
    assert_eq!(dbzh.precision, ValuePrecision::F32);
    assert_eq!(
        dbzh.axis_names,
        vec!["composite".to_string(), "z".to_string()]
    );
    let non_none = dbzh.values.iter().filter(|v| v.is_some()).count();
    assert!(
        non_none > 0,
        "a section over the radar's own coverage must sample ≥1 finite value"
    );
}

/// A trajectory whose path lies entirely outside this site's coverage
/// still yields a Section, but every cell is nodata: a per-site view
/// always samples its own radar (no nearest-site pick), so a far-out path
/// produces a Section shaped against this site's z extent with all-None
/// cells.
#[test]
fn pvol_edr_query_trajectory_out_of_coverage_yields_empty_cells() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!(
            "skipping pvol_edr_query_trajectory_out_of_coverage_yields_empty_cells: fixture absent"
        );
        return;
    };
    // A line near the antipode of FMI radars — every sample is out of
    // range. `z` selects the low sweeps.
    let coords = "LINESTRING(-150 -30, -150 -29)";
    let band = sweeps_between(&view, 0.5, 3.0);
    match EdrEngine::query_trajectory(
        &view,
        coords,
        None,
        Some(&["DBZH".to_string()]),
        Some(&band),
        None,
    ) {
        Ok(response) => {
            let qr = match response {
                CoverageResponse::Single(q) => q,
                CoverageResponse::Collection(c) => c.into_iter().next().expect("non-empty fixture"),
            };
            let dbzh = qr.ranges.get("DBZH").expect("DBZH range");
            assert!(
                dbzh.values.iter().all(Option::is_none),
                "out-of-coverage trajectory must produce all-None values"
            );
        }
        Err(ds_core::error::DataServerError::LocationNotFound(_)) => {
            // Acceptable degenerate: every selected volume yielded no
            // Section (e.g. catalog held no sites for the time range).
        }
        Err(e) => panic!("unexpected error for far-from-radar trajectory: {e:?}"),
    }
}

/// LINESTRING parsing failures bubble up as `InvalidParameter` so the
/// API layer can map to HTTP 400.
#[test]
fn pvol_edr_query_trajectory_rejects_malformed_linestring() {
    let Some(view) = pvol_fixture_view() else {
        eprintln!(
            "skipping pvol_edr_query_trajectory_rejects_malformed_linestring: fixture absent"
        );
        return;
    };
    for bad in [
        "POINT(27.1 60.9)",
        "LINESTRING(27.1 60.9)",
        "LINESTRINGZ(27.1 60.9 0, 27.1 61.1 100)",
        "LINESTRING(NaN 60.9, 27.1 61.1)",
    ] {
        match EdrEngine::query_trajectory(&view, bad, None, None, None, None) {
            Err(ds_core::error::DataServerError::InvalidParameter(_)) => {}
            other => panic!("expected InvalidParameter for `{bad}`, got {other:?}"),
        }
    }
}

/// #286 — the COMP engine over a *remote* `DataStore`.
///
/// `object_store`'s `LocalFileSystem` exposes the same `list`/`get`
/// surface an HTTP(S) `HttpStore` (or S3) does, so building one over a
/// tempdir holding the committed DMI fixture drives the exact remote
/// `scan_remote` → seed → render path that an `http(s)://` `data_path`
/// takes — without standing up a WebDAV server. (`build_source`'s URL
/// routing is unit-tested separately in `engine.rs`; this asserts the
/// resulting remote source scans, reports extents, and renders.)
#[test]
fn comp_engine_remote_scan_discovers_and_renders_dmi_fixture() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/odim-dmi-fixture.h5")
        .canonicalize()
        .expect("fixture path canonicalises");
    // Two timesteps so the catalog scan/sort/seed path is non-trivial.
    for name in [
        "dk.com.202601201125.500_max.h5",
        "dk.com.202601201130.500_max.h5",
    ] {
        std::fs::copy(&src, dir.path().join(name)).expect("copy fixture");
    }

    // A `DataStore` over the fixture directory — the same trick the PVOL
    // remote test and the catalog unit tests use to exercise the remote
    // backend offline. `_base` (the store-relative prefix) is empty here.
    let (store, _base) = ds_storage::build_store(
        dir.path()
            .canonicalize()
            .expect("tempdir canonicalises")
            .to_str()
            .expect("utf8 tempdir path"),
    )
    .expect("build a DataStore over the fixture directory");

    let config = OdimConfig {
        filename_template: Some("dk.com.%Y%m%d%H%M.500_max.h5".into()),
        filename_pattern: None,
        timestamp_format: None,
        parameter: Some("reflectivity".into()),
        unit: Some("dBZ".into()),
        nodata: None,
        gain: None,
        offset: None,
        poll_interval_secs: 30,
        max_files: None,
        endpoint: None,
        bucket: None,
        prefix_pattern: None,
        time_window: None,
        discovery: None,
        cadence_secs: None,
        resampling: Default::default(),
        prewarm_sweeps: 1,
        prewarm_quantities: None,
        max_sites: ds_core::config::DEFAULT_MAX_SITES,
        nod_key_pattern: None,
        forget_sites_after: None,
    };

    // Empty prefix scans the store root, where the fixtures live.
    let engine = engine_odim::OdimEngine::new_remote_for_test(
        "dmi-remote-test",
        store,
        "",
        "reflectivity",
        "dBZ",
        &config,
    )
    .expect("OdimEngine remote scan over the fixture directory");

    // Metadata is populated from the remotely-fetched seed composite.
    let info = engine.raster_info();
    assert!(
        info.native_crs.to_lowercase().contains("stere"),
        "remote scan must report the DMI stereographic CRS, got `{}`",
        info.native_crs
    );
    assert_eq!(
        info.times.len(),
        2,
        "both remote timesteps must be cataloged"
    );
    assert!(
        info.spatial_extent.is_some(),
        "remote scan must report a spatial extent"
    );

    // A render proves the streamed-then-parsed composite is intact: the
    // bytes came through `DataStore::get_or_refusal`, not a local
    // `std::fs::read`.
    let tile = engine
        .get_raster_tile(
            [9.5, 55.0, 12.5, 57.0], // over Jylland / Sjælland
            64,
            64,
            None,
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .expect("render of the remotely-scanned composite succeeds");
    assert_eq!(tile.values.len(), 64 * 64);
}

/// #287 — template (listing-free) HTTP discovery.
///
/// `object_store`'s `LocalFileSystem` answers `head` per object exactly
/// like an HTTP `HEAD` (and returns `NotFound` for a missing key), so a
/// `DataStore` over a tempdir drives the real `head_many` probe path
/// offline. The probe builds candidate filenames from the strftime
/// template for timestamps walked back from an **injected** `now`, so the
/// set of discovered files is deterministic. We lay down files for some
/// slots and leave a gap, and assert the probe finds exactly the present
/// ones — never listing the directory.
#[test]
fn comp_template_discovery_probes_present_slots_only() {
    use chrono::{TimeZone, Utc};

    let dir = tempfile::tempdir().expect("create tempdir");
    let template = "composite_hx_%Y%m%d_%H%M-hd5";
    // Aligned reference clock; 5-minute cadence.
    let now = Utc.with_ymd_and_hms(2026, 6, 3, 12, 0, 0).unwrap();
    let cadence_secs = 300;

    // Present: now, now-5m, now-10m, now-20m. Absent: now-15m (a gap), and
    // the older slots the -PT30M window still probes (now-25m, now-30m).
    for back_min in [0i64, 5, 10, 20] {
        let t = now - chrono::Duration::minutes(back_min);
        let name = t.format(template).to_string();
        std::fs::write(dir.path().join(name), b"x").expect("write candidate");
    }
    // A decoy with no parseable slot must never be probed/added.
    std::fs::write(dir.path().join("composite_hx_LATEST-hd5"), b"x").unwrap();

    let (store, _base) = ds_storage::build_store(
        dir.path()
            .canonicalize()
            .expect("tempdir canonicalises")
            .to_str()
            .expect("utf8 tempdir path"),
    )
    .expect("DataStore over the tempdir");

    // Empty base prefix → probe the store root, where the files live.
    let mut prober = engine_odim::OdimEngine::template_prober_for_test(
        "",
        template,
        cadence_secs,
        Some("-PT30M"),
        None,
    )
    .expect("template prober builds");
    let report = prober.poll(&store, now).expect("template probe succeeds");
    assert_eq!(report.heads, 7, "one HEAD per slot of the -PT30M window");

    // Exactly the four present dated slots, ascending; the 11:45 gap and the
    // empty 11:30/11:35 slots are excluded, and `LATEST` is never probed.
    let files = prober.files();
    let times: Vec<String> = files.iter().map(|f| f.time.to_rfc3339()).collect();
    assert_eq!(
        times,
        [
            "2026-06-03T11:40:00+00:00",
            "2026-06-03T11:50:00+00:00",
            "2026-06-03T11:55:00+00:00",
            "2026-06-03T12:00:00+00:00",
        ],
        "probe must discover exactly the present dated slots"
    );
    // Keys are the template-rendered names under the (empty) base prefix.
    assert!(files.iter().all(|f| f.key.starts_with("composite_hx_")));
}

/// #287 — incremental polling: a slot already found is carried forward
/// WITHOUT being re-probed (radar files are immutable), so only
/// genuinely-new slots cost a `HEAD`.
///
/// Proven by deleting the found slots' files from disk: if the probe
/// re-`HEAD`-ed them they'd 404 and drop out; their survival proves they
/// were carried forward, not re-probed. Meanwhile a new slot that *does*
/// exist on disk is discovered.
#[test]
fn comp_template_discovery_carries_forward_known_without_reprobe() {
    use chrono::{TimeZone, Utc};

    let dir = tempfile::tempdir().expect("create tempdir");
    let template = "composite_hx_%Y%m%d_%H%M-hd5";
    let now = Utc.with_ymd_and_hms(2026, 6, 3, 12, 0, 0).unwrap();
    let slot = |back: i64| {
        (now - chrono::Duration::minutes(back))
            .format(template)
            .to_string()
    };
    for back in [5, 10] {
        std::fs::write(dir.path().join(slot(back)), b"x").unwrap();
    }

    let (store, _base) = ds_storage::build_store(
        dir.path()
            .canonicalize()
            .unwrap()
            .to_str()
            .expect("utf8 path"),
    )
    .unwrap();
    let mut prober =
        engine_odim::OdimEngine::template_prober_for_test("", template, 300, Some("-PT30M"), None)
            .unwrap();
    // Five minutes ago: 11:50 and 11:55 are found.
    prober
        .poll(&store, now - chrono::Duration::minutes(5))
        .expect("first probe succeeds");
    assert_eq!(prober.files().len(), 2);

    // Both files vanish from disk; the freshest slot (now) arrives.
    for back in [5, 10] {
        std::fs::remove_file(dir.path().join(slot(back))).unwrap();
    }
    std::fs::write(dir.path().join(slot(0)), b"x").unwrap();

    let report = prober
        .poll(&store, now)
        .expect("incremental probe succeeds");
    assert_eq!(
        report.heads, 5,
        "the 7 slots of the window less the 2 already found"
    );
    // All three present: the two carried-forward (file-less) known slots and
    // the one freshly-probed slot — proving known slots were NOT re-HEADed.
    let times: Vec<String> = prober.files().iter().map(|f| f.time.to_rfc3339()).collect();
    assert_eq!(
        times,
        [
            "2026-06-03T11:50:00+00:00", // carried forward (no file on disk)
            "2026-06-03T11:55:00+00:00", // carried forward (no file on disk)
            "2026-06-03T12:00:00+00:00", // freshly discovered by HEAD
        ],
        "known slots must be carried forward without re-probing"
    );
}

/// #1237: the DMI composite reports its stereographic grid as its projdef
/// and corners state it: the outer pixel edges, square cells, no EPSG
/// code (the projdef names none), so the description's
/// `meteocore:nativeGrid` member carries the WKT2 and no `storageCrs` grid.
#[test]
fn raster_info_reports_the_dmi_native_grid() {
    let (engine, _guard) = dmi_engine();
    let info = engine.raster_info();
    let grid = info.native_grid.as_ref().expect("a native grid");
    assert_eq!(Some(grid.size()), info.grid_size);
    assert!(matches!(
        grid.crs(),
        ds_core::geo::Crs::Stereographic { .. }
    ));
    assert_eq!(grid.epsg(), None);
    let [dx, dy] = grid.spacing();
    assert!(
        (dx - 500.0).abs() < 1.0 && (dy - 500.0).abs() < 1.0,
        "{dx} {dy}"
    );
    assert_eq!(
        ds_core::native_grid::wkt_name(grid.crs_ref()),
        Some("Stereographic")
    );
    let spatial = ds_core::ogc_extent::build_extent(
        info.spatial_extent,
        info.grid_size,
        &info.native_crs,
        info.native_grid.as_ref(),
        &info.times,
        None,
    )
    .unwrap()
    .spatial
    .unwrap();
    assert!(spatial.storage_crs_bbox.is_none() && spatial.grid.is_none());
    assert_eq!(spatial.native_grid.unwrap().crs, grid.crs_ref());
}
