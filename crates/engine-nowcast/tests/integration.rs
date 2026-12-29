//! End-to-end engine tests against a synthetic translating-echo source.
//!
//! The mock source is the truth generator: a hard disc of reflectivity
//! translating at a constant pixel velocity, rendered for ANY requested time
//! from a closed-form position. That lets the tests verify the engine's
//! extrapolation against the source's actual future — the phase-0 gate wired
//! through the full `MapEngine` surface.

use std::sync::{Arc, RwLock};

use chrono::{DateTime, Duration, Utc};

use ds_core::config::NowcastConfig;
use ds_core::error::DataServerError;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterInfo, RasterTile, RasterValues};
use engine_nowcast::NowcastEngine;

const W: u32 = 200;
const H: u32 = 200;
/// WGS84 extent of the mock grid: 10°×10°.
const EXTENT: [f64; 4] = [0.0, 50.0, 10.0, 60.0];
/// Disc translation in pixels per 5-minute frame interval.
const DX_PER_FRAME: f64 = 2.0;
/// Raw byte for ~40 dBZ under gain 0.4 / offset −30.
const ECHO_RAW: u8 = 175;
const NODATA: u8 = 255;

fn t0() -> DateTime<Utc> {
    "2026-07-20T12:00:00Z".parse().unwrap()
}

/// Disc centre (px) at time `t`: starts at (60, 100), moves +x only.
fn disc_center(t: DateTime<Utc>) -> (f64, f64) {
    let intervals = (t - t0()).num_seconds() as f64 / 300.0;
    (60.0 + DX_PER_FRAME * intervals, 100.0)
}

/// Render the truth frame for time `t` as raw bytes (0 = clear, 175 = echo).
fn truth_frame(t: DateTime<Utc>) -> Vec<u8> {
    let (cx, cy) = disc_center(t);
    let mut data = vec![0u8; (W * H) as usize];
    for (i, cell) in data.iter_mut().enumerate() {
        let x = (i % W as usize) as f64 + 0.5;
        let y = (i / W as usize) as f64 + 0.5;
        if (x - cx).powi(2) + (y - cy).powi(2) <= 15.0 * 15.0 {
            *cell = ECHO_RAW;
        }
    }
    data
}

/// Mock raster source: advertises a mutable frame catalog and renders the
/// closed-form disc for whatever time the engine asks.
struct MockSource {
    times: RwLock<Vec<DateTime<Utc>>>,
}

impl MapEngine for MockSource {
    fn get_raster_tile(
        &self,
        _bbox: [f64; 4],
        width: u32,
        height: u32,
        time: Option<DateTime<Utc>>,
        _output_crs: &OutputCrs,
        _parameter: Option<&str>,
        _z: Option<f64>,
        _reference_time: Option<DateTime<Utc>>,
    ) -> Result<RasterTile, DataServerError> {
        assert_eq!((width, height), (W, H), "engine must fetch the native grid");
        let t = time.ok_or_else(|| DataServerError::Engine("mock needs a time".into()))?;
        Ok(RasterTile {
            width,
            height,
            values: RasterValues::U8 {
                data: truth_frame(t),
                nodata: Some(NODATA),
                gain: 0.4,
                offset: -30.0,
            },
        })
    }

    fn raster_info(&self) -> RasterInfo {
        RasterInfo {
            native_crs: "CRS:84".into(),
            spatial_extent: Some(EXTENT),
            times: self.times.read().unwrap().clone(),
            parameter: "reflectivity".into(),
            unit: "dBZ".into(),
            parameters: vec![],
            vertical: None,
            grid_size: Some([W, H]),
            layer_subtitle: None,
            reference_times: Vec::new(),
            native_grid: None,
        }
    }
}

/// Beam geometry (#642): a mock radar-site source must surface the
/// nearest-radar group on every cell, an engine WITHOUT a source must not
/// emit the keys at all, and a source that advertises no sites yet serves
/// the group as null rather than absent.
#[test]
fn radar_source_exposes_beam_geometry() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use ds_core::radar_sites::{RadarSiteInfo, RadarSiteSource};

    struct Sites(Vec<RadarSiteInfo>);
    impl RadarSiteSource for Sites {
        fn radar_sites(&self) -> Vec<RadarSiteInfo> {
            self.0.clone()
        }
    }
    // One radar at the grid's centre, 250 km range, 0.3° lowest tilt.
    let centre_lon = (EXTENT[0] + EXTENT[2]) / 2.0;
    let centre_lat = (EXTENT[1] + EXTENT[3]) / 2.0;
    let site = RadarSiteInfo {
        id: "mock1".into(),
        name: Some("Mockville".into()),
        lon: centre_lon,
        lat: centre_lat,
        antenna_height_m: 120.0,
        max_range_m: Some(250_000.0),
        lowest_sweep_range_m: Some(250_000.0),
        lowest_elevation_deg: Some(0.3),
        lowest_beamwidth_v_deg: None,
    };
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: Some("mock-pvol".into()),
    };
    let anchor1 = t0() + Duration::minutes(5);

    // Wired, sites present.
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let engine = NowcastEngine::new("rs-nowcast", "mock", source, &config)
        .expect("engine builds")
        .with_radar_source(Arc::new(Sites(vec![site.clone()])));
    engine.poll_once();
    assert!(engine.sortables().iter().any(|s| s.name == "beam_height_m"));
    assert!(engine
        .sortables()
        .iter()
        .any(|s| s.name == "nearest_radar_distance_km"));
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    for key in engine.sortables() {
        let served = f.properties.get(key.name).unwrap();
        assert!(key.value_type.admits(served), "{key:?}: {served:?}");
    }
    assert_eq!(
        f.properties.get("nearest_radar_id"),
        Some(&PropertyValue::String("mock1".into()))
    );
    assert_eq!(
        f.properties.get("nearest_radar_name"),
        Some(&PropertyValue::String("Mockville".into()))
    );
    assert_eq!(
        f.properties.get("in_radar_coverage"),
        Some(&PropertyValue::Bool(true))
    );
    let dist = match f.properties.get("nearest_radar_distance_km") {
        Some(PropertyValue::Float(d)) => *d,
        other => panic!("distance must be a number, got {other:?}"),
    };
    assert!((0.0..250.0).contains(&dist), "distance {dist}");
    let beam = match f.properties.get("beam_height_m") {
        Some(PropertyValue::Float(h)) => *h,
        other => panic!("beam height must be a number in coverage, got {other:?}"),
    };
    assert!(
        beam >= 120.0,
        "beam height {beam} must sit above the antenna"
    );
    assert_eq!(
        f.properties.get("beam_elevation_deg"),
        Some(&PropertyValue::Float(0.3))
    );

    // Wired, but the source advertises no sites yet: the group is null,
    // not absent — "join skipped", distinguishable from "not measured".
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let engine = NowcastEngine::new("rs-empty", "mock", source, &config)
        .expect("engine builds")
        .with_radar_source(Arc::new(Sites(Vec::new())));
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert_eq!(
        f.properties.get("nearest_radar_id"),
        Some(&PropertyValue::Null)
    );
    assert_eq!(
        f.properties.get("in_radar_coverage"),
        Some(&PropertyValue::Null)
    );
    assert_eq!(
        f.properties.get("beam_height_m"),
        Some(&PropertyValue::Null)
    );

    // Not wired: no keys at all, and no radar sortables advertised.
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let unwired = NowcastConfig {
        radar_source: None,
        ..config.clone()
    };
    let engine = NowcastEngine::new("rs-none", "mock", source, &unwired).expect("engine builds");
    engine.poll_once();
    assert!(!engine.sortables().iter().any(|s| s.name == "beam_height_m"));
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert!(!f.properties.contains_key("nearest_radar_id"));
    assert!(!f.properties.contains_key("beam_height_m"));
}

/// Lightning join (#549): a mock event source dropping a fixed burst on
/// the disc each window must surface flash properties on the cell —
/// and an engine WITHOUT a source must not emit them at all.
#[test]
fn lightning_join_exposes_flash_properties() {
    use ds_core::events::{EventPoint, EventSource};
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    struct DiscStrikes;
    impl EventSource for DiscStrikes {
        fn covers(&self, _bbox: [f64; 4]) -> Option<bool> {
            Some(true)
        }
        fn recent_events(
            &self,
            _start: DateTime<Utc>,
            end: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<EventPoint>, ds_core::error::DataServerError> {
            // disc_center is in grid PIXELS; strikes arrive in WGS84.
            let (cx, cy) = disc_center(end);
            let lon = EXTENT[0] + cx / f64::from(W) * (EXTENT[2] - EXTENT[0]);
            let lat = EXTENT[3] - cy / f64::from(H) * (EXTENT[3] - EXTENT[1]);
            Ok(vec![
                EventPoint {
                    time: end,
                    lon,
                    lat,
                    attrs: Default::default(),
                };
                30
            ])
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: Some("mock-lightning".into()),
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let engine = NowcastEngine::new("lj-nowcast", "mock", source.clone(), &config)
        .expect("engine builds")
        .with_lightning_source(Arc::new(DiscStrikes));
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert!(matches!(
        f.properties.get("flash_count"),
        Some(PropertyValue::Integer(30))
    ));
    // 30 strikes over the 5-min window = 6 flashes/min — measured, but
    // under the 10/min jump floor: never a jump, even with a baseline.
    assert!(matches!(
        f.properties.get("flash_rate_per_min"),
        Some(PropertyValue::Float(r)) if (r - 6.0).abs() < 1e-6
    ));
    // Null after ONE generation: the jump test needs a baseline of at least
    // two, so no jump has been ruled out yet. It becomes `false` below, once
    // a second generation gives it something to compare against — the two
    // states are different claims and the payload distinguishes them.
    assert_eq!(
        f.properties.get("lightning_jump"),
        Some(&PropertyValue::Null)
    );

    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert!(matches!(
        f.properties.get("flash_count"),
        Some(PropertyValue::Integer(30))
    ));
    // Still null: the baseline is built from PRIOR generations, so after two
    // there is exactly one historical rate — not enough spread to test.
    assert_eq!(
        f.properties.get("lightning_jump"),
        Some(&PropertyValue::Null)
    );

    // Third generation: two prior rates now exist, the test can run, and it
    // says no — 6 flashes/min is under the 10/min operational floor. This is
    // the transition that matters: "not testable" became "tested, no jump",
    // and those are different claims about the same cell.
    let anchor3 = anchor2 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor3);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert_eq!(
        f.properties.get("lightning_jump"),
        Some(&PropertyValue::Bool(false)),
        "with a baseline the flag becomes a measurement"
    );

    // No source wired ⇒ the flash properties do not exist (absent, not
    // null — "not measured" is a different statement than "no strikes").
    let (_s2, plain) = build("PT30M", &[t0(), anchor1]);
    plain.poll_once();
    let page = plain.get_features(&FeatureQuery::default()).unwrap();
    assert!(!page.features[0].properties.contains_key("flash_count"));
    assert!(!page.features[0].properties.contains_key("lightning_jump"));
}

/// #616 part 2 end-to-end: a network that reports the discriminator columns
/// produces per-cell IC/CG counts and a positive-CG share, and every property
/// the engine advertises as sortable is actually present on the feature.
#[test]
fn lightning_attributes_reach_the_feature_and_match_the_sortables() {
    use ds_core::events::{EventAttrs, EventPoint, EventSource};
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    /// 30 strikes: 20 CG (5 of them positive) and 10 IC.
    struct MixedStrikes;
    impl EventSource for MixedStrikes {
        fn covers(&self, _bbox: [f64; 4]) -> Option<bool> {
            Some(true)
        }
        fn recent_events(
            &self,
            _start: DateTime<Utc>,
            end: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<EventPoint>, ds_core::error::DataServerError> {
            let (cx, cy) = disc_center(end);
            let lon = EXTENT[0] + cx / f64::from(W) * (EXTENT[2] - EXTENT[0]);
            let lat = EXTENT[3] - cy / f64::from(H) * (EXTENT[3] - EXTENT[1]);
            let mk = |cloud, current| EventPoint {
                time: end,
                lon,
                lat,
                attrs: EventAttrs {
                    cloud_indicator: Some(cloud),
                    peak_current_ka: Some(current),
                },
            };
            let mut v = vec![mk(0, -20.0); 15];
            v.extend(vec![mk(0, 35.0); 5]);
            v.extend(vec![mk(1, -8.0); 10]);
            Ok(v)
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: Some("mock-lightning".into()),
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let engine = NowcastEngine::new("attr-nowcast", "mock", source, &config)
        .expect("engine builds")
        .with_lightning_source(Arc::new(MixedStrikes));
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];

    assert!(matches!(
        f.properties.get("flash_count"),
        Some(PropertyValue::Integer(30))
    ));
    assert!(matches!(
        f.properties.get("cg_count"),
        Some(PropertyValue::Integer(20))
    ));
    assert!(matches!(
        f.properties.get("ic_count"),
        Some(PropertyValue::Integer(10))
    ));
    // 5 of 20 CG are positive — a share of the CG flashes, NOT of all 30.
    assert!(
        matches!(
            f.properties.get("positive_cg_fraction"),
            Some(PropertyValue::Float(v)) if (v - 0.25).abs() < 1e-9
        ),
        "got {:?}",
        f.properties.get("positive_cg_fraction")
    );
    assert!(f.properties.get("first_flash").is_some());

    // Drift catcher: advertising a sortable the features don't carry makes
    // `sortby` a silent no-op, which is the failure this surface exists to
    // remove. Part 1 shipped three properties without extending the list.
    for key in engine.sortables() {
        assert!(
            f.properties
                .get(key.name)
                .is_some_and(|v| key.value_type.admits(v)),
            "advertised sortable {key:?} is not a property of that type: {:?}",
            f.properties.get(key.name)
        );
    }
}

/// A failing event source degrades to null flash fields for that
/// generation — the generation itself, and the properties' presence,
/// survive (#549 contract: present-but-null = "join skipped").
#[test]
fn lightning_source_error_degrades_to_null_fields() {
    use ds_core::events::{EventPoint, EventSource};
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlakyStrikes {
        fail: AtomicBool,
    }
    impl EventSource for FlakyStrikes {
        fn covers(&self, _bbox: [f64; 4]) -> Option<bool> {
            Some(true)
        }
        fn recent_events(
            &self,
            _start: DateTime<Utc>,
            end: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<EventPoint>, ds_core::error::DataServerError> {
            if self.fail.load(Ordering::Relaxed) {
                return Err(ds_core::error::DataServerError::Engine(
                    "lightning db unreachable".into(),
                ));
            }
            let (cx, cy) = disc_center(end);
            let lon = EXTENT[0] + cx / f64::from(W) * (EXTENT[2] - EXTENT[0]);
            let lat = EXTENT[3] - cy / f64::from(H) * (EXTENT[3] - EXTENT[1]);
            Ok(vec![
                EventPoint {
                    time: end,
                    lon,
                    lat,
                    attrs: Default::default(),
                };
                10
            ])
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: Some("mock-lightning".into()),
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let strikes = Arc::new(FlakyStrikes {
        fail: AtomicBool::new(false),
    });
    let engine = NowcastEngine::new("flaky-nowcast", "mock", source.clone(), &config)
        .expect("engine builds")
        .with_lightning_source(strikes.clone());

    // Healthy generation: measured values.
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert!(matches!(
        page.features[0].properties.get("flash_count"),
        Some(PropertyValue::Integer(10))
    ));

    // Source down for the next generation: it still completes, the track
    // persists, and every flash field reads null — including the jump
    // flag (unknown ≠ false).
    strikes.fail.store(true, Ordering::Relaxed);
    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert!(matches!(
        f.properties.get("track_age"),
        Some(PropertyValue::Integer(3))
    ));
    assert_eq!(
        f.properties.get("age_minutes"),
        Some(&PropertyValue::Float(10.0))
    );
    assert!(matches!(
        f.properties.get("flash_count"),
        Some(PropertyValue::Null)
    ));
    assert!(matches!(
        f.properties.get("flash_rate_per_min"),
        Some(PropertyValue::Null)
    ));
    assert!(matches!(
        f.properties.get("lightning_jump"),
        Some(PropertyValue::Null)
    ));
}

fn build(horizon: &str, source_times: &[DateTime<Utc>]) -> (Arc<MockSource>, NowcastEngine) {
    build_with_history(horizon, source_times, 2)
}

fn build_with_history(
    horizon: &str,
    source_times: &[DateTime<Utc>],
    history_frames: usize,
) -> (Arc<MockSource>, NowcastEngine) {
    let source = Arc::new(MockSource {
        times: RwLock::new(source_times.to_vec()),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: horizon.into(),
        step: None,
        history_frames,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let engine =
        NowcastEngine::new("mock-nowcast", "mock", source.clone(), &config).expect("engine builds");
    (source, engine)
}

/// Multi-pair motion (#524): a three-frame history must extrapolate the
/// translating source just as accurately end to end.
#[test]
fn multi_pair_history_tracks_the_source() {
    let anchor = t0() + Duration::minutes(10);
    let (_source, engine) =
        build_with_history("PT1H", &[t0(), t0() + Duration::minutes(5), anchor], 3);
    engine.poll_once();
    assert!(engine.has_data());

    let lead_time = anchor + Duration::minutes(30);
    let forecast = render_raw(&engine, lead_time);
    let truth = truth_frame(lead_time);
    let (mut inter, mut union) = (0u32, 0u32);
    for (f, o) in forecast.iter().zip(&truth) {
        let (fe, oe) = (*f == ECHO_RAW, *o == ECHO_RAW);
        if fe && oe {
            inter += 1;
        }
        if fe || oe {
            union += 1;
        }
    }
    let iou = inter as f64 / union as f64;
    assert!(iou > 0.8, "multi-pair extrapolation must track (IoU {iou})");
}

/// Raw bytes of a full-extent render at `time`.
fn render_raw(engine: &NowcastEngine, time: DateTime<Utc>) -> Vec<u8> {
    let tile = engine
        .get_raster_tile(
            EXTENT,
            W,
            H,
            Some(time),
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .expect("render succeeds");
    match tile.values {
        RasterValues::U8 { data, nodata, .. } => {
            assert_eq!(nodata, Some(NODATA), "nodata byte must survive end to end");
            data
        }
        RasterValues::F64(_) | RasterValues::F32 { .. } => {
            panic!("U8 source must stay on the raw-byte path")
        }
    }
}

/// #475: an `F32` source (e.g. a GRIB collection) enters the f32 frame path
/// directly — its sentinel and NaN stay transparent and the echo value
/// survives exactly.
#[test]
fn f32_source_keeps_nodata_and_values() {
    const SENTINEL: f32 = -9999.0;
    struct F32Source(Vec<DateTime<Utc>>);
    impl MapEngine for F32Source {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let t = time.ok_or_else(|| DataServerError::Engine("mock needs a time".into()))?;
            // Echo at 40 dBZ; background alternates sentinel and NaN.
            let data = truth_frame(t)
                .into_iter()
                .enumerate()
                .map(|(i, raw)| match (raw == ECHO_RAW, i % 2) {
                    (true, _) => 40.0,
                    (false, 0) => SENTINEL,
                    (false, _) => f32::NAN,
                })
                .collect();
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::F32 {
                    data,
                    nodata: Some(SENTINEL),
                },
            })
        }

        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.0.clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    let anchor = t0() + Duration::minutes(5);
    let source = Arc::new(F32Source(vec![t0(), anchor]));
    let engine =
        NowcastEngine::new("f32-nowcast", "mock", source, &base_config()).expect("engine builds");
    engine.poll_once();
    assert!(engine.has_data(), "an F32 source must produce a generation");

    let tile = engine
        .get_raster_tile(
            EXTENT,
            W,
            H,
            Some(anchor),
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .expect("render succeeds");
    let truth = truth_frame(anchor);
    assert_eq!(tile.values.len(), truth.len());
    for (i, raw) in truth.iter().enumerate() {
        let expected = (*raw == ECHO_RAW).then_some(40.0);
        assert_eq!(tile.values.value_at(i), expected, "pixel {i}");
    }
}

/// #1375: the expected interval is the spacing of the newest generations'
/// anchor frames, the timeline `catalog_age` is measured on: none for one
/// generation, the source's cadence once more follow.
#[test]
fn expected_interval_is_the_spacing_of_the_generation_anchors() {
    let anchor = t0() + Duration::minutes(5);
    let (source, engine) = build("PT1H", &[t0(), anchor]);
    engine.poll_once();
    assert!(engine.has_data());
    assert_eq!(engine.expected_interval(), None, "one generation");
    for minutes in [10, 15] {
        let next = t0() + Duration::minutes(minutes);
        source.times.write().unwrap().push(next);
        engine.poll_once();
    }
    assert_eq!(engine.expected_interval(), Some(Duration::minutes(5)));
}

#[test]
fn generation_produces_future_frames_and_instances_contract() {
    let anchor = t0() + Duration::minutes(5);
    let (_source, engine) = build("PT1H", &[t0(), anchor]);
    assert!(!engine.has_data(), "no generation before the first poll");

    engine.poll_once();
    assert!(engine.has_data());

    let info = engine.raster_info();
    // Analysis frame + 12 five-minute leads over PT1H.
    assert_eq!(info.times.len(), 13);
    assert_eq!(info.times[0], anchor);
    assert_eq!(*info.times.last().unwrap(), anchor + Duration::hours(1));
    assert_eq!(info.reference_times, vec![anchor]);
    assert_eq!(info.grid_size, Some([W, H]));

    // #521 contract: None resolves to the concrete latest generation.
    assert_eq!(engine.resolve_reference_time(None, None), Some(anchor));
    // #507 contract: latest-not-after snapping onto the generated steps.
    assert_eq!(
        engine.resolve_time(Some(anchor + Duration::minutes(17)), None),
        Some(anchor + Duration::minutes(15))
    );
}

#[test]
fn extrapolation_tracks_the_translating_source() {
    let anchor = t0() + Duration::minutes(5);
    let (_source, engine) = build("PT1H", &[t0(), anchor]);
    engine.poll_once();

    // +30 minutes: compare the engine's extrapolation against the source's
    // actual (closed-form) future frame. Pure translation should recover
    // nearly the exact disc; require IoU well above what a stationary
    // (persistence) disc could score.
    let lead_time = anchor + Duration::minutes(30);
    let forecast = render_raw(&engine, lead_time);
    let truth = truth_frame(lead_time);
    let (mut inter, mut union) = (0u32, 0u32);
    for (f, o) in forecast.iter().zip(&truth) {
        let (fe, oe) = (*f == ECHO_RAW, *o == ECHO_RAW);
        if fe && oe {
            inter += 1;
        }
        if fe || oe {
            union += 1;
        }
    }
    let iou = inter as f64 / union as f64;
    assert!(
        iou > 0.8,
        "extrapolated disc must track the truth (IoU {iou})"
    );

    // Persistence baseline for context: the disc moved 12 px over 6
    // intervals; a stationary 15 px-radius disc overlaps ~55% — the gate
    // ensures we beat that by a wide margin.
    let persistence = truth_frame(anchor);
    let (mut p_inter, mut p_union) = (0u32, 0u32);
    for (f, o) in persistence.iter().zip(&truth) {
        let (fe, oe) = (*f == ECHO_RAW, *o == ECHO_RAW);
        if fe && oe {
            p_inter += 1;
        }
        if fe || oe {
            p_union += 1;
        }
    }
    let p_iou = p_inter as f64 / p_union as f64;
    assert!(
        iou > p_iou,
        "extrapolation (IoU {iou}) must beat persistence (IoU {p_iou})"
    );
}

/// The #507 contract wired end to end: rendering at a raw between-steps
/// instant produces byte-identical output to rendering at the resolved step.
#[test]
fn resolve_time_and_render_share_one_selection() {
    let anchor = t0() + Duration::minutes(5);
    let (_source, engine) = build("PT1H", &[t0(), anchor]);
    engine.poll_once();

    let raw = anchor + Duration::minutes(23);
    let resolved = engine.resolve_time(Some(raw), None).unwrap();
    assert_eq!(resolved, anchor + Duration::minutes(20));
    assert_eq!(
        render_raw(&engine, raw),
        render_raw(&engine, resolved),
        "raw-instant render must serve the resolved step's frame"
    );
}

#[test]
fn new_source_frame_rolls_a_new_generation() {
    let anchor1 = t0() + Duration::minutes(5);
    let (source, engine) = build("PT30M", &[t0(), anchor1]);
    engine.poll_once();
    assert_eq!(engine.raster_info().reference_times, vec![anchor1]);

    // Re-polling without new source data must not add generations.
    let shared = engine.raster_info_shared();
    engine.poll_once();
    assert_eq!(engine.raster_info().reference_times.len(), 1);
    assert!(
        Arc::ptr_eq(&shared, &engine.raster_info_shared()),
        "requests share one metadata snapshot between generations"
    );

    // A new source frame lands → new generation, ascending reference_times,
    // and the run axis resolves to the new one (#521).
    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    let info = engine.raster_info();
    assert_eq!(info.reference_times, vec![anchor1, anchor2]);
    assert_eq!(
        engine.raster_info_shared().reference_times,
        info.reference_times
    );
    assert!(!Arc::ptr_eq(&shared, &engine.raster_info_shared()));
    assert_eq!(engine.resolve_reference_time(None, None), Some(anchor2));
    // Pinning the previous generation still serves it.
    assert_eq!(
        engine.resolve_reference_time(None, Some(anchor1)),
        Some(anchor1)
    );
    assert_eq!(
        engine.resolve_time(None, Some(anchor1)),
        Some(anchor1 + Duration::minutes(30))
    );

    // An unretained pin is the 404 shape (ReferenceTimeNotFound), matching
    // the GRIB/QueryData convention — not a generic engine error.
    let gone = anchor1 - Duration::hours(6);
    let err = match engine.get_raster_tile(
        EXTENT,
        W,
        H,
        None,
        &OutputCrs::Wgs84,
        None,
        None,
        Some(gone),
    ) {
        Err(e) => e,
        Ok(_) => panic!("unretained generation must error"),
    };
    assert!(
        matches!(
            err,
            ds_core::error::DataServerError::ReferenceTimeNotFound(_)
        ),
        "expected ReferenceTimeNotFound, got: {err}"
    );
}

/// #337: a map naming an older generation selects its time on that
/// generation's own frames, `run_times`: its analysis frame first, which the
/// advertised axis, the latest generation's, no longer has. A generation the
/// engine does not retain has none.
#[test]
fn an_older_generation_keeps_its_own_frames_for_a_map_naming_it() {
    let anchor1 = t0() + Duration::minutes(5);
    let (source, engine) = build("PT30M", &[t0(), anchor1]);
    engine.poll_once();
    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    let info = engine.raster_info();
    assert_eq!(info.reference_times, vec![anchor1, anchor2]);
    assert_eq!(info.times.first(), Some(&anchor2));

    let older = engine.run_times(None, anchor1).expect("retained");
    assert_eq!(older.first(), Some(&anchor1), "its analysis frame");
    assert_eq!(older.last(), Some(&(anchor1 + Duration::minutes(30))));
    assert!(older.windows(2).all(|w| w[0] < w[1]));
    assert!(!info.times.contains(&anchor1));
    // The analysis frame draws from the older generation itself.
    assert_eq!(
        engine.resolve_time(Some(anchor1), Some(anchor1)),
        Some(anchor1)
    );
    assert_eq!(
        engine.run_times(None, anchor2).as_deref(),
        Some(info.times.as_slice())
    );
    assert_eq!(engine.run_times(None, anchor1 - Duration::hours(6)), None);
}

/// No silent caps: a horizon/step pair exceeding the per-generation lead cap
/// is a config error at construction, not a silently shortened horizon.
#[test]
fn excessive_lead_count_is_rejected_at_construction() {
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT2H".into(),
        step: Some("PT1M".into()), // 120 leads > cap
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let err = NowcastEngine::new("mock-nowcast", "mock", source, &config)
        .err()
        .expect("must reject a lead count over the cap");
    assert!(
        err.to_string().contains("exceeds the cap"),
        "error should name the cap: {err}"
    );
}

/// Sub-second source cadence must fail the generation cleanly instead of
/// producing Infinity lead intervals (which would explode advection's
/// substep count and wedge the poll runtime).
#[test]
fn sub_second_cadence_fails_generation_cleanly() {
    let t1 = t0() + Duration::milliseconds(500);
    let (_source, engine) = build("PT1H", &[t0(), t1]);
    engine.poll_once();
    assert!(!engine.has_data(), "sub-second cadence must not generate");
    let (generations, failures, ..) = engine.metrics();
    assert_eq!(generations, 0);
    assert_eq!(failures, 1, "the failure must be counted, not hidden");
}

/// history_frames is bounded: each frame is a blocking source fetch per
/// generation, so an oversized value is a config error, not a silent cap.
#[test]
fn oversized_history_frames_is_rejected() {
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT1H".into(),
        step: None,
        history_frames: 24,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let err = NowcastEngine::new("mock-nowcast", "mock", source, &config)
        .err()
        .expect("must reject oversized history_frames");
    assert!(err.to_string().contains("exceeds the cap"), "got: {err}");
}

/// V2.1 (#542): each new generation scores the previous one's prediction for
/// the fresh analysis against persistence. On a pure translation the
/// extrapolation reconstructs the truth almost exactly, so its realized CSI
/// must be high and at least match persistence.
#[test]
fn per_generation_skill_is_scored_against_persistence() {
    let anchor1 = t0() + Duration::minutes(5);
    let (source, engine) = build("PT1H", &[t0(), anchor1]);
    engine.poll_once();
    assert!(
        engine.skill_permille().is_none(),
        "no skill before a second generation exists"
    );

    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    let (csi, persistence) = engine
        .skill_permille()
        .expect("second generation must produce a skill measurement");
    assert!(
        csi >= persistence,
        "translation nowcast CSI ({csi}) must be >= persistence ({persistence})"
    );
    assert!(csi > 900, "near-perfect reconstruction expected, got {csi}");
}

/// Strict lead-1 gauge semantics (#543 round 3): when a generation is
/// skipped (source cadence gap), the previous generation's match for the
/// new anchor sits at a deeper lead — the lead1 gauges must then stay
/// unset rather than mislabel the measurement.
#[test]
fn skipped_generation_does_not_mislabel_lead1_skill() {
    let anchor1 = t0() + Duration::minutes(5);
    let (source, engine) = build("PT1H", &[t0(), anchor1]);
    engine.poll_once();

    // Source skips 12:10 entirely; next frame is 12:15 — the previous
    // generation's prediction for it is lead 2, not lead 1.
    let anchor3 = anchor1 + Duration::minutes(10);
    source.times.write().unwrap().push(anchor3);
    engine.poll_once();
    assert!(engine.has_data());
    assert_eq!(
        engine.skill_permille(),
        None,
        "a lead-2 match must not populate the lead-1 gauges"
    );
}

/// CSI x1000 of persisting the truth frame at `issued` to `valid`: the
/// intersection over the union of the two discs.
fn persistence_permille(issued: DateTime<Utc>, valid: DateTime<Utc>) -> u64 {
    let (a, b) = (truth_frame(issued), truth_frame(valid));
    let (mut both, mut either) = (0u64, 0u64);
    for (x, y) in a.iter().zip(&b) {
        let (x, y) = (*x == ECHO_RAW, *y == ECHO_RAW);
        both += u64::from(x && y);
        either += u64::from(x || y);
    }
    (both as f64 / either as f64 * 1000.0).round() as u64
}

/// Skill at fixed leads (#648): the +30 and +60 min forecasts outlive
/// their generation's retention and are scored when their analysis
/// arrives, next to persistence at the SAME lead: the analysis they were
/// issued from, which on the moving disc is exactly the truth frames'
/// overlap. The extrapolation must beat it at both leads and thresholds.
#[test]
fn deeper_leads_are_scored_against_persistence_at_the_same_lead() {
    let first = t0() + Duration::minutes(5);
    let (source, engine) = build("PT1H", &[t0(), first]);
    engine.poll_once();
    let unscored = *engine.lead_skill();
    assert!(unscored
        .iter()
        .all(|l| l.scored_pairs == 0 && l.csi_permille == [None, None]));
    for m in (10..=65).step_by(5) {
        source
            .times
            .write()
            .unwrap()
            .push(t0() + Duration::minutes(m));
        engine.poll_once();
    }
    let (_, failures, _, _, retained, frames) = engine.metrics();
    assert_eq!((failures, retained, frames), (0, 4, 13));

    let [lead30, lead60] = *engine.lead_skill();
    assert_eq!((lead30.lead_minutes, lead60.lead_minutes), (30, 60));
    // +30 issued at 12:05 and 12:35, verified at 12:35 and 13:05; +60
    // issued at 12:05 — eight generations before the four retained ones.
    assert_eq!((lead30.scored_pairs, lead60.scored_pairs), (2, 1));
    let valid = t0() + Duration::minutes(65);
    for (lead, issued) in [(lead30, valid - Duration::minutes(30)), (lead60, first)] {
        assert_eq!(
            (lead.skipped_no_analysis, lead.skipped_grid_mismatch),
            (0, 0)
        );
        let expected = persistence_permille(issued, valid);
        // The disc is 40 dBZ on a -30 dBZ background: both thresholds see
        // the same event.
        for (i, scored) in lead.csi_permille.iter().enumerate() {
            let (nowcast, persistence) = scored.expect("the disc is an event at both thresholds");
            assert_eq!(
                persistence, expected,
                "+{} min persistence at threshold {i}",
                lead.lead_minutes
            );
            assert!(
                nowcast > 800 && nowcast > persistence + 300,
                "+{} min nowcast CSI {nowcast} vs persistence {persistence}",
                lead.lead_minutes
            );
        }
    }
    assert!(
        lead60.csi_permille[0].unwrap().1 < lead30.csi_permille[0].unwrap().1,
        "persistence decays with the lead"
    );

    // The ring's frames count with the retained ones: both leads were
    // issued by the 13:05 generation, so two forecasts and one analysis.
    assert_eq!(engine.frame_bytes(), (4 * 13 + 3) * u64::from(W * H));
}

/// A valid time the source never delivers drops that lead's pair as
/// skipped (`no_analysis`), and the lead is issued again at once.
#[test]
fn a_missing_verifying_analysis_counts_a_skipped_pair() {
    let (source, engine) = build("PT1H", &[t0(), t0() + Duration::minutes(5)]);
    engine.poll_once();
    // The source skips 12:35, the +30 forecast's valid time.
    for m in [10, 15, 20, 25, 30, 40, 45] {
        source
            .times
            .write()
            .unwrap()
            .push(t0() + Duration::minutes(m));
        engine.poll_once();
    }
    let [lead30, lead60] = *engine.lead_skill();
    assert_eq!(
        (
            lead30.scored_pairs,
            lead30.skipped_no_analysis,
            lead30.skipped_grid_mismatch
        ),
        (0, 1, 0)
    );
    assert_eq!(lead30.csi_permille, [None, None]);
    assert_eq!((lead60.scored_pairs, lead60.skipped_no_analysis), (0, 0));
}

/// The skill gauges update as a pair from one frame comparison (#543 round
/// 4): a scene with no scoreable echo must leave both unset — never one
/// updated against the other's stale value.
#[test]
fn dry_scene_leaves_both_skill_gauges_unset() {
    // Frames whose echo (~ -14 dBZ raw 40) never reaches min_echo = 10 dBZ:
    // every contingency denominator is 0 on both sides.
    struct DrySource {
        times: RwLock<Vec<DateTime<Utc>>>,
    }
    impl MapEngine for DrySource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data: vec![40u8; (width * height) as usize],
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }
        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(DrySource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let engine =
        NowcastEngine::new("dry-nowcast", "mock", source.clone(), &config).expect("engine builds");
    engine.poll_once();
    source
        .times
        .write()
        .unwrap()
        .push(anchor1 + Duration::minutes(5));
    engine.poll_once();
    assert!(engine.has_data());
    assert_eq!(
        engine.skill_permille(),
        None,
        "a dry scene must leave the gauge pair unset"
    );

    // Quiet generations are still frames a history walk steps through
    // (#646): an empty snapshot carries no cell to name its instant, so the
    // frame list is the only place it shows up.
    use ds_core::feature::{DatetimeInterval, FeatureQuery};
    use ds_core::feature_engine::FeatureEngine;
    let frames = engine.available_times();
    assert_eq!(frames, vec![anchor1, anchor1 + Duration::minutes(5)]);
    for t in frames {
        let page = engine
            .get_features(&FeatureQuery {
                datetime: Some(DatetimeInterval {
                    start: Some(t),
                    end: Some(t),
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.number_matched, Some(0), "dry frame {t}");
    }
}

/// V2.2 (#544): after a generation, tracked cells serve as Point features
/// with severity/motion/deviant properties; ids persist across generations.
#[test]
fn cell_features_are_served_and_tracks_persist() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    let anchor1 = t0() + Duration::minutes(5);
    let (source, engine) = build("PT30M", &[t0(), anchor1]);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(page.number_matched, Some(1), "one disc, one cell");
    let f = &page.features[0];
    assert!(matches!(
        f.properties.get("severity"),
        Some(PropertyValue::String(s)) if s == "moderate"
    ));
    // Bootstrap observed the retained source frame before this generation,
    // so this cell already has measured motion.
    assert_eq!(
        f.properties.get("deviant_mover"),
        Some(&PropertyValue::Bool(false))
    );
    let id1 = f.id.clone();

    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];
    assert_eq!(f.id, id1, "track id persists across generations");
    for name in f.properties.keys() {
        // A list of `{term, value}` records has no exact-match form; it is
        // the one served property deliberately not filterable (#650).
        if name == "significance_contributions" {
            continue;
        }
        assert!(engine.filterables().contains(name), "{name}");
    }
    assert!(f.properties.contains_key("significance_contributions"));
    assert!(!engine.filterables().contains("significance_contributions"));
    assert!(!engine.filterables().contains("lightning_jump"));
    let mut filtered = FeatureQuery {
        property_filters: vec![
            ("track_age".into(), "3".into()),
            ("likely_clutter".into(), "false".into()),
        ],
        limit: 1,
        ..Default::default()
    };
    assert_eq!(
        engine.get_features(&filtered).unwrap().number_matched,
        Some(1)
    );
    filtered.offset = 1;
    assert_eq!(engine.get_features(&filtered).unwrap().number_returned, 0);
    filtered.offset = 0;
    filtered.property_filters[0].1 = "2".into();
    assert_eq!(
        engine.get_features(&filtered).unwrap().number_matched,
        Some(0)
    );
    filtered.datetime = Some(ds_core::feature::DatetimeInterval {
        start: Some(anchor1),
        end: Some(anchor1),
    });
    assert_eq!(
        engine.get_features(&filtered).unwrap().number_matched,
        Some(1)
    );

    assert!(matches!(
        f.properties.get("track_age"),
        Some(PropertyValue::Integer(3))
    ));
    // Observed at t0 (startup replay), anchor1 and anchor2: three frames,
    // ten minutes since first detection (#650).
    assert_eq!(
        f.properties.get("age_minutes"),
        Some(&PropertyValue::Float(10.0))
    );
    assert!(engine.get_feature(&id1).is_ok());
    assert!(engine.get_feature("9999").is_err());

    // Precision contract: values are emitted at meaningful precision,
    // not f64 bit depth (speed 0.1 m/s, bearing whole degrees in
    // [0, 360), area 0.1 km², coordinates 1e-5 deg).
    let frac_ok = |v: f64, f: f64| (v * f - (v * f).round()).abs() < 1e-9;
    match f.properties.get("speed_ms") {
        Some(PropertyValue::Float(v)) => assert!(frac_ok(*v, 10.0), "speed {v}"),
        other => panic!("age-2 cell must report speed, got {other:?}"),
    }
    match f.properties.get("bearing_deg") {
        Some(PropertyValue::Float(b)) => {
            assert!(frac_ok(*b, 1.0) && (0.0..360.0).contains(b), "bearing {b}")
        }
        other => panic!("age-2 cell must report bearing, got {other:?}"),
    }
    match f.properties.get("area_km2") {
        Some(PropertyValue::Float(a)) => assert!(frac_ok(*a, 10.0), "area {a}"),
        other => panic!("missing area, got {other:?}"),
    }
    let ds_core::feature::Geometry::Point { x, y } = *f.geometry else {
        panic!("cell geometry must be a Point");
    };
    assert!(frac_ok(x, 1e5) && frac_ok(y, 1e5), "coords {x},{y}");

    // History (#548): an interval before the latest snapshot selects the
    // OLDER retained snapshot (age-1 cells, observed at anchor1); an
    // interval before all snapshots matches nothing.
    use ds_core::feature::{DatetimeInterval, PropertyValue as PV};
    let hist = engine
        .get_features(&FeatureQuery {
            datetime: Some(DatetimeInterval {
                start: None,
                end: Some(anchor2 - Duration::minutes(1)),
            }),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        hist.number_matched,
        Some(1),
        "older snapshot must serve history"
    );
    assert!(matches!(
        hist.features[0].properties.get("track_age"),
        Some(PV::Integer(2))
    ));
    assert_eq!(
        hist.features[0].properties.get("age_minutes"),
        Some(&PV::Float(5.0))
    );
    let none = engine
        .get_features(&FeatureQuery {
            datetime: Some(DatetimeInterval {
                start: None,
                end: Some(t0() - Duration::minutes(1)),
            }),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        none.number_matched,
        Some(0),
        "before all snapshots: nothing"
    );
    assert_eq!(engine.feature_count(), 1);
}

/// #646: the retained snapshots are enumerable, and a track is addressable
/// by id in each one — the two things the MCP track walk steps through
/// instead of probing instants and paging whole frames.
#[test]
fn cell_history_is_enumerable_and_addressable_by_id() {
    use ds_core::feature::{DatetimeInterval, FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    let anchor1 = t0() + Duration::minutes(5);
    let (source, engine) = build("PT30M", &[t0(), anchor1]);
    assert!(engine.available_times().is_empty(), "nothing retained yet");
    engine.poll_once();
    let anchor2 = anchor1 + Duration::minutes(5);
    source.times.write().unwrap().push(anchor2);
    engine.poll_once();
    assert_eq!(engine.available_times(), vec![anchor1, anchor2]);

    let id = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features[0]
        .id
        .clone();
    let at = |t| DatetimeInterval {
        start: Some(t),
        end: Some(t),
    };
    // Each snapshot's own version of the track, not the latest one's.
    for (t, age) in [(anchor1, 2), (anchor2, 3)] {
        let f = engine.get_feature_at(&id, &at(t)).unwrap();
        assert_eq!(f.id, id);
        assert_eq!(
            f.properties.get("track_age"),
            Some(&PropertyValue::Integer(age)),
            "{t}"
        );
    }
    // Same selection as `get_features`: an open start picks the newest
    // snapshot at or before the end.
    let f = engine
        .get_feature_at(
            &id,
            &DatetimeInterval {
                start: None,
                end: Some(anchor2 - Duration::minutes(1)),
            },
        )
        .unwrap();
    assert_eq!(
        f.properties.get("track_age"),
        Some(&PropertyValue::Integer(2))
    );
    assert!(matches!(
        engine.get_feature_at("9999", &at(anchor2)),
        Err(DataServerError::FeatureNotFound(_))
    ));
    // No snapshot selected: not found, whatever the id.
    assert!(matches!(
        engine.get_feature_at(&id, &at(t0())),
        Err(DataServerError::FeatureNotFound(_))
    ));
}

/// Geometry-change reset (#545 round 3/4): a source that changes its
/// advertised extent mid-run must restart tracks as newborns instead of
/// matching centroids reinterpreted on the new grid.
#[test]
fn geometry_change_resets_cell_tracks() {
    struct MovableSource {
        times: RwLock<Vec<DateTime<Utc>>>,
        extent: RwLock<[f64; 4]>,
    }
    impl MapEngine for MovableSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data: truth_frame(time.unwrap()),
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }
        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(*self.extent.read().unwrap()),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(MovableSource {
        times: RwLock::new(vec![t0(), anchor1]),
        extent: RwLock::new(EXTENT),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let engine =
        NowcastEngine::new("mv-nowcast", "mock", source.clone(), &config).expect("engine builds");
    engine.poll_once();

    // Extent shifts (source footprint change) before the next frame.
    *source.extent.write().unwrap() = [1.0, 51.0, 11.0, 61.0];
    source
        .times
        .write()
        .unwrap()
        .push(anchor1 + Duration::minutes(5));
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(page.number_matched, Some(1));
    assert!(
        matches!(
            page.features[0].properties.get("track_age"),
            Some(PropertyValue::Integer(1))
        ),
        "track must restart as newborn after a geometry change"
    );
    // The reset retired one live track and issued one newborn; both must
    // reach the counters (#643 review: an empty `previous` cannot report
    // the deaths itself).
    let (births, deaths, _, _, _) = engine.track_metrics();
    assert_eq!(births, 1, "bootstrap births are not production telemetry");
    assert_eq!(deaths, 1, "the discarded track is a death");
}

/// Growth/decay application (#546): a source whose echo fades every frame
/// must produce dimmer lead frames than pure advection when enabled.
#[test]
fn growth_decay_dims_decaying_echo() {
    struct FadingSource {
        times: RwLock<Vec<DateTime<Utc>>>,
    }
    impl MapEngine for FadingSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            // Static disc fading 1 dBZ (2.5 raw) per 5-min frame.
            let t = time.unwrap();
            let steps = ((t - t0()).num_seconds() / 300) as f64;
            let raw_val = (175.0 - 2.5 * steps).max(100.0) as u8;
            let data: Vec<u8> = truth_frame(t0())
                .into_iter()
                .map(|r| if r == ECHO_RAW { raw_val } else { r })
                .collect();
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }
        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }
    let run = |growth_decay: bool| -> f32 {
        let anchor = t0() + Duration::minutes(5);
        let source = Arc::new(FadingSource {
            times: RwLock::new(vec![t0(), anchor]),
        });
        let config = NowcastConfig {
            source: "mock".into(),
            horizon: "PT1H".into(),
            step: None,
            history_frames: 2,
            poll_interval_secs: 30,
            max_generations: 4,
            max_pixels: 4_000_000,
            min_echo: 10.0,
            growth_decay,
            lightning_source: None,
            significance: Default::default(),
            impact_source: None,
            impact_name_property: "name".into(),
            impact_weight_property: None,
            radar_source: None,
        };
        let engine = NowcastEngine::new("fade", "mock", source.clone(), &config).expect("builds");
        engine.poll_once();
        // Per-cell tendencies need a matched predecessor: second generation.
        let anchor2 = anchor + Duration::minutes(5);
        source.times.write().unwrap().push(anchor2);
        engine.poll_once();
        let raw = render_raw(&engine, anchor2 + Duration::minutes(30));
        raw.iter()
            .filter(|&&r| r != NODATA && r > 0)
            .map(|&r| r as f32 * 0.4 - 30.0)
            .fold(f32::MIN, f32::max)
    };
    let plain = run(false);
    let adjusted = run(true);
    assert!(
        adjusted < plain - 1.0,
        "growth/decay must dim a fading echo at +30 min: {adjusted} vs {plain}"
    );
}

/// Significance ranking: a scene with two very different cells must serve
/// both, rank the dangerous one first, and say WHY.
///
/// The scene is the operationally interesting one — a big intense core and a
/// small weak blob — because a ranking that cannot separate those is not
/// worth serving.
#[test]
fn cells_are_ranked_by_significance_with_reasons() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    /// Raw byte for ~57 dBZ under gain 0.4 / offset −30 (crosses all three
    /// severity steps); `ECHO_RAW` is ~40 dBZ and crosses none.
    const STRONG_RAW: u8 = 218;

    struct TwoCellSource {
        times: RwLock<Vec<DateTime<Utc>>>,
    }

    impl MapEngine for TwoCellSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let mut data = vec![0u8; (width * height) as usize];
            for (i, cell) in data.iter_mut().enumerate() {
                let x = (i % width as usize) as f64 + 0.5;
                let y = (i / width as usize) as f64 + 0.5;
                // Weak, small.
                if (x - 40.0).powi(2) + (y - 50.0).powi(2) <= 8.0 * 8.0 {
                    *cell = ECHO_RAW;
                }
                // Intense, large — and far enough away to stay a separate
                // connected component.
                if (x - 140.0).powi(2) + (y - 140.0).powi(2) <= 20.0 * 20.0 {
                    *cell = STRONG_RAW;
                }
            }
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }

        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(TwoCellSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let engine = NowcastEngine::new("ranked", "mock", source, &base_config())
        .expect("engine builds with default weights");
    engine.poll_once();

    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(page.number_matched, Some(2), "two discs, two cells");

    let cell = |severity: &str| {
        page.features
            .iter()
            .find(|f| {
                matches!(f.properties.get("severity"),
                    Some(PropertyValue::String(s)) if s == severity)
            })
            .unwrap_or_else(|| panic!("no {severity} cell in {:?}", page.features))
    };
    let strong = cell("very_severe");
    let weak = cell("moderate");

    let score = |f: &ds_core::feature::Feature| match f.properties.get("significance") {
        Some(PropertyValue::Float(v)) => *v,
        other => panic!("missing significance, got {other:?}"),
    };
    let rank = |f: &ds_core::feature::Feature| match f.properties.get("significance_rank") {
        Some(PropertyValue::Integer(v)) => *v,
        other => panic!("missing significance_rank, got {other:?}"),
    };

    assert_eq!(rank(strong), 1, "the intense cell must rank first");
    assert_eq!(rank(weak), 2);
    assert!(
        score(strong) > score(weak),
        "scores must order the same way as ranks: {} vs {}",
        score(strong),
        score(weak)
    );
    for f in &page.features {
        let s = score(f);
        assert!((0.0..=1.0).contains(&s), "significance out of range: {s}");
    }

    // A ranking nobody can argue with is one nobody can tune.
    match strong.properties.get("significance_reasons") {
        Some(PropertyValue::List(reasons)) => {
            assert!(!reasons.is_empty(), "ranked cell must explain itself");
            assert!(
                reasons.len() <= 3,
                "reasons are a summary, not the whole table"
            );
            assert!(reasons
                .iter()
                .all(|r| matches!(r, PropertyValue::String(_))));
        }
        other => panic!("missing significance_reasons, got {other:?}"),
    }
    // #650: the signed breakdown behind every score, biggest first; it adds
    // up to the served score and its leading terms are the reasons.
    for f in &page.features {
        let Some(PropertyValue::List(entries)) = f.properties.get("significance_contributions")
        else {
            panic!("missing significance_contributions: {:?}", f.properties);
        };
        let pairs: Vec<(String, f64)> = entries
            .iter()
            .map(|e| match e {
                PropertyValue::Object(fields) => match fields.as_slice() {
                    [(t, PropertyValue::String(term)), (v, PropertyValue::Float(value))]
                        if t == "term" && v == "value" =>
                    {
                        (term.clone(), *value)
                    }
                    other => panic!("expected {{term, value}}, got {other:?}"),
                },
                other => panic!("expected a record, got {other:?}"),
            })
            .collect();
        let sum: f64 = pairs.iter().map(|(_, v)| v).sum();
        assert!(
            (sum - score(f)).abs() < 1e-3,
            "contributions sum {sum} vs significance {}",
            score(f)
        );
        assert!(pairs.windows(2).all(|w| w[0].1.abs() >= w[1].1.abs()));
        let Some(PropertyValue::List(reasons)) = f.properties.get("significance_reasons") else {
            panic!("missing reasons");
        };
        let leading: Vec<_> = pairs
            .iter()
            .take(3)
            .map(|(t, _)| PropertyValue::String(t.clone()))
            .collect();
        assert_eq!(reasons, &leading);
    }
}

/// A frame holding more cells than the tracking cap tracks the largest by
/// exceedance volume and drops the rest before association, so association
/// never sees more cells than the cap. A cap of 3 stands in for
/// `MAX_TRACKED_CELLS`.
#[test]
fn a_frame_over_the_cell_cap_tracks_only_its_largest_cells() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    /// Four discs of one intensity in separate corners, radii 12, 9, 6 and 3
    /// px: the r = 3 disc has the smallest volume.
    struct FourCellSource {
        times: RwLock<Vec<DateTime<Utc>>>,
    }

    impl MapEngine for FourCellSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let discs = [
                (40.0, 40.0, 12.0),
                (140.0, 40.0, 9.0),
                (40.0, 140.0, 6.0),
                (140.0, 140.0, 3.0),
            ];
            let mut data = vec![0u8; (width * height) as usize];
            for (i, cell) in data.iter_mut().enumerate() {
                let x = (i % width as usize) as f64 + 0.5;
                let y = (i / width as usize) as f64 + 0.5;
                if discs
                    .iter()
                    .any(|&(cx, cy, r)| (x - cx).powi(2) + (y - cy).powi(2) <= r * r)
                {
                    *cell = ECHO_RAW;
                }
            }
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }

        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    let source = Arc::new(FourCellSource {
        times: RwLock::new(vec![t0(), t0() + Duration::minutes(5)]),
    });
    let engine = NowcastEngine::new("capped", "mock", source.clone(), &base_config())
        .expect("engine builds")
        .with_max_tracked_cells(3);
    // Startup replay at t0, then generations at +5 and +10 minutes.
    engine.poll_once();
    source
        .times
        .write()
        .unwrap()
        .push(t0() + Duration::minutes(10));
    engine.poll_once();

    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(page.number_matched, Some(3), "{:?}", page.features);
    // The r = 3 disc covers about 600 km² of this grid, the r = 6 one
    // about 2100 km².
    for feature in &page.features {
        match feature.properties.get("area_km2") {
            Some(PropertyValue::Float(area)) => {
                assert!(*area > 1000.0, "the smallest disc is tracked: {area} km²")
            }
            other => panic!("missing area_km2, got {other:?}"),
        }
        assert_eq!(
            feature.properties.get("track_age"),
            Some(&PropertyValue::Integer(3)),
            "a kept cell keeps its track: {:?}",
            feature.properties
        );
    }
}

/// A typo in a `[nowcast.significance]` weight name must fail the collection
/// at load, not silently rank by defaults the operator never chose.
/// Zeroing every graded term the tracker always emits leaves nothing for
/// the bonus terms to scale (#645): every cell would score 0 with no reasons
/// and rank by id, silently. That is a load error, not a ranking.
#[test]
fn zeroing_every_graded_weight_fails_the_collection() {
    let mut config = base_config();
    for term in ["severity", "max_dbz", "area"] {
        config.significance.insert(term.into(), 0.0);
    }
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    let err = match NowcastEngine::new("zeroed", "mock", source, &config) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("an all-zero graded table must be rejected"),
    };
    assert!(
        err.contains("severity") && err.contains("area"),
        "error should name the graded terms: {err}"
    );

    // Zeroing two of the three is a legitimate single-term ranking.
    let mut one_left = base_config();
    one_left.significance.insert("max_dbz".into(), 0.0);
    one_left.significance.insert("area".into(), 0.0);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    assert!(NowcastEngine::new("one-graded", "mock", source, &one_left).is_ok());
}

#[test]
fn unknown_significance_weight_fails_the_collection() {
    let mut config = base_config();
    config.significance.insert("max_dbzz".into(), 2.0);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    let err = match NowcastEngine::new("bad-weights", "mock", source, &config) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("a misspelled weight must be rejected"),
    };
    assert!(
        err.contains("max_dbzz"),
        "error should name the typo: {err}"
    );
    assert!(
        err.contains("max_dbz"),
        "error should list valid names: {err}"
    );

    // And the correctly spelled one is accepted.
    let mut good = base_config();
    good.significance.insert("max_dbz".into(), 2.0);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    assert!(NowcastEngine::new("good-weights", "mock", source, &good).is_ok());
}

/// Shared default config for the ranking tests.
fn base_config() -> NowcastConfig {
    NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: None,
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    }
}

/// Impact context (Phase 2): a weaker cell over a populated area must
/// outrank a stronger one over nothing.
///
/// This is the whole point of the impact term — radar attributes answer "how
/// intense", only impact answers "does anyone care". If this inverts, the
/// ranking has regressed to sorting by reflectivity.
#[test]
fn impact_context_lifts_a_populated_cell_above_a_stronger_one() {
    use ds_core::feature::{Feature, FeaturePage, FeatureQuery, Geometry, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use std::collections::HashMap;

    /// ~57 dBZ under gain 0.4 / offset −30; `ECHO_RAW` is ~40 dBZ.
    const STRONG_RAW: u8 = 218;

    struct TwoCellSource;
    impl MapEngine for TwoCellSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let mut data = vec![0u8; (width * height) as usize];
            for (i, cell) in data.iter_mut().enumerate() {
                let x = (i % width as usize) as f64 + 0.5;
                let y = (i / width as usize) as f64 + 0.5;
                // Weak cell at px (40, 50) => lon 2.0, lat 57.5.
                if (x - 40.0).powi(2) + (y - 50.0).powi(2) <= 8.0 * 8.0 {
                    *cell = ECHO_RAW;
                }
                // Strong cell at px (140, 140) => lon 7.0, lat 53.0.
                if (x - 140.0).powi(2) + (y - 140.0).powi(2) <= 20.0 * 20.0 {
                    *cell = STRONG_RAW;
                }
            }
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }
        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: vec![t0(), t0() + Duration::minutes(5)],
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    /// One populated area, covering the WEAK cell only.
    struct Areas;
    impl FeatureEngine for Areas {
        fn get_features(&self, _q: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            let mut props = HashMap::new();
            props.insert("name".to_string(), PropertyValue::String("Bigtown".into()));
            props.insert("population".to_string(), PropertyValue::Integer(694_392));
            let f = Feature {
                id: "1".into(),
                geometry: Arc::new(Geometry::Polygon {
                    exterior: vec![
                        [1.0, 57.0],
                        [3.0, 57.0],
                        [3.0, 58.0],
                        [1.0, 58.0],
                        [1.0, 57.0],
                    ],
                    holes: vec![],
                }),
                properties: Arc::new(props),
                related: Vec::new(),
            };
            Ok(FeaturePage {
                number_matched: Some(1),
                number_returned: 1,
                features: vec![f],
                next_offset: None,
                next_cursor: None,
            })
        }
        fn get_feature(&self, _id: &str) -> Result<Feature, DataServerError> {
            unreachable!("impact index only calls get_features")
        }
    }

    let severity_of = |f: &Feature| match f.properties.get("severity") {
        Some(PropertyValue::String(s)) => s.clone(),
        other => panic!("missing severity: {other:?}"),
    };
    let rank_of = |f: &Feature| match f.properties.get("significance_rank") {
        Some(PropertyValue::Integer(v)) => *v,
        other => panic!("missing significance_rank: {other:?}"),
    };

    // Baseline: no impact source at all. Intensity wins, as it must.
    let plain = NowcastEngine::new("plain", "mock", Arc::new(TwoCellSource), &base_config())
        .expect("engine builds");
    plain.poll_once();
    let page = plain.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(page.number_matched, Some(2));
    let strong = page
        .features
        .iter()
        .find(|f| severity_of(f) == "very_severe")
        .unwrap();
    assert_eq!(
        rank_of(strong),
        1,
        "without impact context, the strongest cell ranks first"
    );
    for key in ["impact_over", "impact_exposure"] {
        assert!(
            strong.properties.get(key).is_none(),
            "impact properties must be ABSENT when no source is wired, not null: {key}"
        );
    }

    // Same scene, with a populated area over the WEAK cell only.
    let mut config = base_config();
    config.impact_source = Some("areas".into());
    config.impact_weight_property = Some("population".into());
    let engine = NowcastEngine::new("impacted", "mock", Arc::new(TwoCellSource), &config)
        .expect("engine builds")
        .with_impact_source(Arc::new(Areas), "name", Some("population"));
    engine.poll_once();

    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(page.number_matched, Some(2));
    let weak = page
        .features
        .iter()
        .find(|f| severity_of(f) == "moderate")
        .unwrap();
    let strong = page
        .features
        .iter()
        .find(|f| severity_of(f) == "very_severe")
        .unwrap();

    assert!(matches!(
        weak.properties.get("impact_over"),
        Some(PropertyValue::String(s)) if s == "Bigtown"
    ));
    assert!(
        matches!(
            strong.properties.get("impact_over"),
            Some(PropertyValue::Null)
        ),
        "a cell over nothing reports null, not a missing key"
    );
    // #650: the exposure behind the heaviest-weighted term is served, and it
    // is a number whenever the join ran — 0 for the cell over nothing, which
    // is what tells its null `impact_over` from a skipped join.
    let exposure_of = |f: &Feature| match f.properties.get("impact_exposure") {
        Some(PropertyValue::Float(v)) => *v,
        other => panic!("a joined cell must serve its exposure, got {other:?}"),
    };
    assert!(exposure_of(weak) > 0.0, "over Bigtown");
    assert_eq!(exposure_of(strong), 0.0, "over nothing, measured");
    assert_eq!(
        rank_of(weak),
        1,
        "a moderate cell over a city must outrank a very severe cell over nothing"
    );
    assert_eq!(rank_of(strong), 2);

    // Same scene, impact source DOWN for the generation: the group keeps its
    // keys, all null — the encoding a skipped lightning or radar join uses
    // (#650). It used to vanish, so a model could not tell "impact context
    // unavailable" from "this server has none".
    struct FailingAreas;
    impl FeatureEngine for FailingAreas {
        fn get_features(&self, _q: &FeatureQuery) -> Result<FeaturePage, DataServerError> {
            Err(DataServerError::Engine("areas unavailable".into()))
        }
        fn get_feature(&self, _id: &str) -> Result<Feature, DataServerError> {
            unreachable!("impact index only calls get_features")
        }
    }
    let engine = NowcastEngine::new("skipped", "mock", Arc::new(TwoCellSource), &config)
        .expect("engine builds")
        .with_impact_source(Arc::new(FailingAreas), "name", Some("population"));
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(
        page.number_matched,
        Some(2),
        "a failed join never fails the generation"
    );
    for f in &page.features {
        for key in [
            "impact_over",
            "impact_approaching",
            "impact_boundary_eta_minutes",
            "impact_eta_minutes",
            "impact_exposure",
        ] {
            assert_eq!(
                f.properties.get(key),
                Some(&PropertyValue::Null),
                "a skipped join is present-and-null: {key}"
            );
        }
    }
}

/// #605 / review: an unwired collection must not advertise properties its
/// features don't carry — sorting on one would return 200 in id order.
#[test]
fn unwired_sources_are_not_advertised_as_sortable() {
    use ds_core::feature_engine::FeatureEngine;

    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0()]),
    });
    let plain = NowcastEngine::new("plain", "mock", source, &base_config()).unwrap();
    let base: Vec<&str> = plain.sortables().iter().map(|s| s.name).collect();

    // Not wired ⇒ the conditional properties must NOT be advertised. A
    // property absent from every feature sorts to a no-op, so advertising it
    // would return 200 in id order — the silent-ignore this surface removes.
    for absent in [
        "flash_count",
        "flash_rate_per_min",
        "flash_density_per_km2",
        "jump_sigma",
        "first_flash",
        "cg_count",
        "ic_count",
        "positive_cg_fraction",
        "impact_boundary_eta_minutes",
        "impact_eta_minutes",
    ] {
        assert!(
            !base.contains(&absent),
            "{absent} must not be sortable without its source"
        );
    }
    assert!(base.contains(&"significance"));
}

/// Wiring a source makes exactly its properties sortable, and nothing else.
#[test]
fn wiring_a_source_adds_exactly_its_sortables() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use std::collections::HashMap;

    struct Areas;
    impl FeatureEngine for Areas {
        fn get_features(
            &self,
            _q: &FeatureQuery,
        ) -> Result<ds_core::feature::FeaturePage, DataServerError> {
            let mut props = HashMap::new();
            props.insert("name".to_string(), PropertyValue::String("X".into()));
            Ok(ds_core::feature::FeaturePage {
                features: vec![ds_core::feature::Feature {
                    id: "1".into(),
                    geometry: Arc::new(ds_core::feature::Geometry::Polygon {
                        exterior: vec![
                            [0.0, 50.0],
                            [10.0, 50.0],
                            [10.0, 60.0],
                            [0.0, 60.0],
                            [0.0, 50.0],
                        ],
                        holes: vec![],
                    }),
                    properties: Arc::new(props),
                    related: Vec::new(),
                }],
                number_matched: Some(1),
                number_returned: 1,
                next_offset: None,
                next_cursor: None,
            })
        }
        fn get_feature(&self, _id: &str) -> Result<ds_core::feature::Feature, DataServerError> {
            unreachable!()
        }
    }

    let mk = || {
        Arc::new(MockSource {
            times: RwLock::new(vec![t0()]),
        })
    };
    let plain = NowcastEngine::new("p", "mock", mk(), &base_config()).unwrap();
    let n = plain.sortables().len();

    let with_impact = NowcastEngine::new("i", "mock", mk(), &base_config())
        .unwrap()
        .with_impact_source(Arc::new(Areas), "name", None);
    assert_eq!(with_impact.sortables().len(), n + 2);
    for name in ["impact_boundary_eta_minutes", "impact_eta_minutes"] {
        assert!(
            with_impact.sortables().iter().any(|s| s.name == name),
            "{name}"
        );
    }
    assert!(
        !with_impact
            .sortables()
            .iter()
            .any(|s| s.name == "flash_count"),
        "an impact source must not advertise lightning properties"
    );
}

/// #614: a fixed echo (wind turbine clutter) outranked real weather on a
/// quiet day. A stationary source produces a cell that never moves, so after
/// enough frames it must be flagged and demoted — while a moving cell of the
/// same intensity is untouched.
#[test]
fn a_stationary_echo_is_flagged_and_demoted() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    /// Same disc every frame, never moving — a mast or turbine farm.
    struct FixedEchoSource {
        times: RwLock<Vec<DateTime<Utc>>>,
    }
    impl MapEngine for FixedEchoSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let mut data = vec![0u8; (width * height) as usize];
            for (i, cell) in data.iter_mut().enumerate() {
                let x = (i % width as usize) as f64 + 0.5;
                let y = (i / width as usize) as f64 + 0.5;
                if (x - 100.0).powi(2) + (y - 100.0).powi(2) <= 9.0 * 9.0 {
                    *cell = 218; // ~57 dBZ: bright, like real clutter
                }
            }
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }
        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    let source = Arc::new(FixedEchoSource {
        times: RwLock::new(vec![t0(), t0() + Duration::minutes(5)]),
    });
    let engine =
        NowcastEngine::new("fixed", "mock", source.clone(), &base_config()).expect("builds");

    // Walk enough generations for the track to become persistent.
    let mut t = t0() + Duration::minutes(5);
    for _ in 0..8 {
        engine.poll_once();
        t += Duration::minutes(5);
        source.times.write().unwrap().push(t);
    }
    engine.poll_once();

    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = page.features.first().expect("the fixed echo is tracked");
    let p = &f.properties;

    // It never moved, so it is not weather.
    match p.get("speed_ms") {
        Some(PropertyValue::Float(v)) => assert!(*v < 3.0, "should be stationary, got {v}"),
        other => panic!("expected a measured speed by now, got {other:?}"),
    }
    assert!(
        matches!(p.get("likely_clutter"), Some(PropertyValue::Bool(true))),
        "a persistent stationary echo must be flagged: {p:?}"
    );

    // Flagged, but still present and inspectable — never silently dropped.
    assert_eq!(page.number_matched, Some(1));
    assert!(matches!(p.get("max_dbz"), Some(PropertyValue::Float(_))));

    // And the demotion actually applied.
    match p.get("significance_reasons") {
        Some(PropertyValue::List(r)) => assert!(
            r.iter()
                .any(|x| matches!(x, PropertyValue::String(s) if s == "clutter")),
            "clutter should be among the top reasons: {r:?}"
        ),
        other => panic!("missing reasons: {other:?}"),
    }
    // ...and its served value says it pulled the cell DOWN (#650): a bare
    // name in the reasons read as one more reason the cell ranked high.
    let Some(PropertyValue::List(entries)) = p.get("significance_contributions") else {
        panic!("missing contributions: {p:?}");
    };
    let clutter = entries.iter().find_map(|e| match e {
        PropertyValue::Object(fields)
            if fields.contains(&("term".into(), PropertyValue::String("clutter".into()))) =>
        {
            fields.iter().find_map(|(k, v)| match v {
                PropertyValue::Float(x) if k == "value" => Some(*x),
                _ => None,
            })
        }
        _ => None,
    });
    assert!(
        clutter.is_some_and(|v| v < 0.0),
        "the clutter contribution must be negative: {entries:?}"
    );
}

/// Reported by a model consuming the live `/mcp` surface on 2026-08-24:
/// every `track_age: 1` cell carried `speed_ms: null` and `bearing_deg: null`
/// but `deviant_mover: false` — asserting non-deviance from unknown motion —
/// and `significance_reasons` could name `deviant_mover` while it was false.
#[test]
fn a_newborn_asserts_nothing_it_cannot_know() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    // The older frame has no disc in the domain: this is a true birth,
    // even with startup replay enabled.
    let (_s, engine) = build("PT30M", &[t0() - Duration::minutes(240), t0()]);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = page.features.first().expect("a cell was tracked");

    assert_eq!(
        f.properties.get("track_age"),
        Some(&PropertyValue::Integer(1)),
        "precondition: this is a newborn"
    );
    assert_eq!(f.properties.get("speed_ms"), Some(&PropertyValue::Null));
    assert_eq!(f.properties.get("bearing_deg"), Some(&PropertyValue::Null));
    // The point of the test: unknown motion cannot yield a motion verdict.
    assert_eq!(
        f.properties.get("deviant_mover"),
        Some(&PropertyValue::Null),
        "false would claim the cell was shown to move with the flow"
    );

    // And no reason may name a term that contributed nothing.
    let Some(PropertyValue::List(reasons)) = f.properties.get("significance_reasons") else {
        panic!("reasons must be a list");
    };
    for r in reasons {
        let PropertyValue::String(name) = r else {
            panic!("reason must be a string")
        };
        assert_ne!(
            name, "deviant_mover",
            "an explanation must not cite a flag that is null or false"
        );
    }
}

/// A quiet cell reports a zero split, but still declines to invent a
/// positive-CG share (#623 follow-up / D10).
///
/// From the 2026-08-24 deploy: cells carried `flash_count: 0` beside
/// `cg_count: null`, claiming ignorance about a total the same response said
/// was zero. The split of zero flashes is zero — but 0 of 0 CG flashes has no
/// positive share, so that one field must stay null.
#[test]
fn a_quiet_cell_reports_a_zero_split_but_no_positive_share() {
    use ds_core::events::{EventPoint, EventSource};
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;

    struct NoStrikes;
    impl EventSource for NoStrikes {
        fn covers(&self, _bbox: [f64; 4]) -> Option<bool> {
            Some(true)
        }
        fn recent_events(
            &self,
            _start: DateTime<Utc>,
            _end: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<EventPoint>, ds_core::error::DataServerError> {
            Ok(vec![])
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let config = NowcastConfig {
        source: "mock".into(),
        horizon: "PT30M".into(),
        step: None,
        history_frames: 2,
        poll_interval_secs: 30,
        max_generations: 4,
        max_pixels: 4_000_000,
        min_echo: 10.0,
        growth_decay: false,
        lightning_source: Some("mock-lightning".into()),
        significance: Default::default(),
        impact_source: None,
        impact_name_property: "name".into(),
        impact_weight_property: None,
        radar_source: None,
    };
    let engine = NowcastEngine::new("quiet", "mock", source, &config)
        .expect("engine builds")
        .with_lightning_source(Arc::new(NoStrikes));
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let f = &page.features[0];

    assert_eq!(
        f.properties.get("flash_count"),
        Some(&PropertyValue::Integer(0)),
        "the join ran and attributed nothing"
    );
    for k in ["cg_count", "ic_count", "cg_polarity_known"] {
        assert_eq!(
            f.properties.get(k),
            Some(&PropertyValue::Integer(0)),
            "{k} must be a known zero, not null, when the total is a known zero"
        );
    }
    assert_eq!(
        f.properties.get("positive_cg_fraction"),
        Some(&PropertyValue::Null),
        "0 of 0 CG flashes has no positive share — this one stays null"
    );
}

/// Rank and serving order must break ties identically (#635 / spec D14).
///
/// Reported 2026-09-04: two cells shared `significance: 0.2595`; the page
/// returned them in one order while their ranks ran the other way, so a
/// `limit: 30` request came back holding ranks 1-29 and 31 — a hole where
/// nothing had been skipped. Ties are common because the score is published to
/// four decimals over a narrow range, so this is routine, not exotic.
///
/// **The fixture must produce an actual tie.** Review on #637 caught the first
/// version of this test using the single-disc mock: with one cell `ranks` is
/// `[1]` whatever the code does, so it passed with and without the fix. Two
/// IDENTICAL discs give identical terms, hence identical scores, hence a real
/// tie for the two comparators to disagree about.
#[test]
fn ranks_are_monotonic_in_the_order_cells_are_served() {
    use ds_core::feature::{FeatureQuery, PropertyValue, SortDirection, SortKey};
    use ds_core::feature_engine::FeatureEngine;

    /// A grid of identical discs — same size, same intensity, far enough apart
    /// to stay separate connected components. Same area, same max dBZ, same
    /// age, same everything the scorer reads, so their significance is equal
    /// by construction rather than by luck.
    struct TwinCellSource {
        times: RwLock<Vec<DateTime<Utc>>>,
    }

    impl MapEngine for TwinCellSource {
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _output_crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _reference_time: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            let mut data = vec![0u8; (width * height) as usize];
            for (i, cell) in data.iter_mut().enumerate() {
                let x = (i % width as usize) as f64 + 0.5;
                let y = (i / width as usize) as f64 + 0.5;
                // TWELVE identical discs, not two. Ten is the threshold that
                // matters: with ids 1 and 2 the string order and the insertion
                // order agree, so the two comparators cannot disagree and the
                // bug stays invisible. Once id 10 exists, "10" sorts before
                // "2" while being inserted after it — which is exactly the
                // divergence #635 was about.
                let hit = [25.0f64, 70.0, 115.0, 160.0].iter().any(|&cx| {
                    [40.0f64, 100.0, 160.0]
                        .iter()
                        .any(|&cy| (x - cx).powi(2) + (y - cy).powi(2) <= 8.0 * 8.0)
                });
                if hit {
                    *cell = ECHO_RAW;
                }
            }
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }

        fn raster_info(&self) -> RasterInfo {
            RasterInfo {
                native_crs: "CRS:84".into(),
                spatial_extent: Some(EXTENT),
                times: self.times.read().unwrap().clone(),
                parameter: "reflectivity".into(),
                unit: "dBZ".into(),
                parameters: vec![],
                vertical: None,
                grid_size: Some([W, H]),
                layer_subtitle: None,
                reference_times: Vec::new(),
                native_grid: None,
            }
        }
    }

    let anchor1 = t0() + Duration::minutes(5);
    let source = Arc::new(TwinCellSource {
        times: RwLock::new(vec![t0(), anchor1]),
    });
    let engine = NowcastEngine::new("twins", "mock", source, &base_config()).expect("builds");
    engine.poll_once();

    let page = engine
        .get_features(&FeatureQuery {
            sortby: vec![SortKey {
                property: "significance".into(),
                direction: SortDirection::Descending,
            }],
            limit: 1000,
            ..Default::default()
        })
        .unwrap();

    let scores: Vec<f64> = page
        .features
        .iter()
        .map(|f| match f.properties.get("significance") {
            Some(PropertyValue::Float(v)) => *v,
            other => panic!("significance must be a float, got {other:?}"),
        })
        .collect();
    // Two preconditions, and BOTH are needed. Review on #637 caught the first
    // version using a single-cell mock, where `ranks` was `[1]` whatever the
    // code did. The second version used two tied cells and STILL passed with
    // the fix removed: with ids "1" and "2", string order and insertion order
    // agree, so the comparators had nothing to disagree about.
    assert!(
        scores.len() >= 10,
        "PRECONDITION: need enough cells for a two-digit id, since the bug is \
         that \"10\" sorts before \"2\" while being inserted after it; got {}",
        scores.len()
    );
    assert!(
        scores.windows(2).all(|w| w[0] == w[1]),
        "PRECONDITION: every cell must tie, or there is no tie to break: {scores:?}"
    );

    let ranks: Vec<i64> = page
        .features
        .iter()
        .map(|f| match f.properties.get("significance_rank") {
            Some(PropertyValue::Integer(r)) => *r,
            other => panic!("rank must be an integer, got {other:?}"),
        })
        .collect();

    // The bug: served order and rank order disagreed, so a prefix of the page
    // was not a prefix of the ranking and `limit` produced a hole.
    let expected: Vec<i64> = (1..=ranks.len() as i64).collect();
    assert_eq!(
        ranks, expected,
        "ranks must run 1..=n down the served page with no holes, got {ranks:?}"
    );
}

/// #661: the motion field as an EDR product. The mock disc moves +x only
/// (DX_PER_FRAME px per 5-min frame), so the served eastward component
/// must be positive and about the disc speed, the northward one ~0, the
/// grid must be a `[t, y, x]` CoverageJSON Grid at the anchor, and the
/// instance/datetime contracts must hold.
#[test]
fn edr_area_serves_the_motion_field_in_m_per_s() {
    use ds_core::edr_engine::EdrEngine;
    use ds_core::model::{CoverageResponse, DomainDescription};

    let anchor = t0() + Duration::minutes(10);
    let (_source, engine) =
        build_with_history("PT1H", &[t0(), t0() + Duration::minutes(5), anchor], 3);
    engine.poll_once();
    assert!(engine.has_data());

    // Instances = generations, with the product's single valid time.
    let instances = engine.get_instances();
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].reference_time, anchor);
    assert_eq!(instances[0].valid_times, vec![anchor]);
    assert!(engine.has_instances());
    // The run axis without valid times names the same generations (#1006).
    assert_eq!(engine.instance_reference_times(), vec![anchor]);
    // The newest generation, O(1) from the same state (#1500).
    assert_eq!(engine.latest_reference_time(), Some(anchor));
    assert_eq!(
        engine.find_instance(anchor).map(|r| r.valid_times),
        Some(vec![anchor])
    );
    assert_eq!(engine.get_temporal_extent(), Some((anchor, anchor)));
    assert_eq!(
        engine.supported_query_types(),
        vec!["area".to_string(), "radius".to_string()]
    );

    let coords = format!(
        "POLYGON(({w} {s},{e} {s},{e} {n},{w} {n},{w} {s}))",
        w = EXTENT[0],
        s = EXTENT[1],
        e = EXTENT[2],
        n = EXTENT[3]
    );
    let CoverageResponse::Single(cov) = engine
        .query_area(&coords, None, None, None, None)
        .expect("area query")
    else {
        panic!("expected a single coverage");
    };
    let DomainDescription::Grid { x, y, t, z, .. } = &cov.domain else {
        panic!("expected a Grid domain");
    };
    assert_eq!(t.as_deref(), Some(&[anchor][..]));
    assert!(z.is_none());
    assert!(!x.is_empty() && !y.is_empty());
    // Served coordinates never leave the collection extent (trailing
    // partial block clamped).
    assert!(x.iter().all(|v| (EXTENT[0]..=EXTENT[2]).contains(v)));
    assert!(y.iter().all(|v| (EXTENT[1]..=EXTENT[3]).contains(v)));
    // y ascends south→north, the GRIB convention a particle client already
    // consumes for 10u/10v.
    assert!(y.windows(2).all(|w| w[0] < w[1]));
    for name in ["motion_u", "motion_v", "motion_quality"] {
        let r = &cov.ranges[name];
        assert_eq!(r.shape, vec![1, y.len(), x.len()]);
        assert_eq!(r.axis_names, vec!["t", "y", "x"]);
        assert_eq!(r.values.len(), x.len() * y.len());
    }
    assert_eq!(cov.parameters["motion_u"].unit, "m/s");
    assert!(cov.parameters["motion_u"]
        .label
        .contains("Precipitation motion"));

    // Units + sign: the disc moves east at DX_PER_FRAME px per 300 s on a
    // grid EXTENT wide over W px. Measured blocks must agree.
    let dlon = (EXTENT[2] - EXTENT[0]) / W as f64;
    let mid_lat = (EXTENT[1] + EXTENT[3]) / 2.0;
    let expect_u =
        DX_PER_FRAME * dlon * engine_nowcast::KM_PER_DEG * 1000.0 * mid_lat.to_radians().cos()
            / 300.0;
    let q = &cov.ranges["motion_quality"].values;
    let u = &cov.ranges["motion_u"].values;
    let v = &cov.ranges["motion_v"].values;
    let measured: Vec<usize> = (0..q.len()).filter(|&i| q[i] == Some(1.0)).collect();
    assert!(!measured.is_empty(), "the disc must yield measured blocks");
    for &i in &measured {
        let (ui, vi) = (u[i].unwrap(), v[i].unwrap());
        assert!(
            (ui - expect_u).abs() < 0.35 * expect_u,
            "eastward {ui} vs expected ~{expect_u} m/s"
        );
        assert!(vi.abs() < 0.35 * expect_u, "northward {vi} should be ~0");
    }

    // Parameter subset + unknown parameter.
    let CoverageResponse::Single(sub) = engine
        .query_area(&coords, None, Some(&["motion_v".to_string()]), None, None)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(sub.ranges.len(), 1);
    assert!(matches!(
        engine.query_area(&coords, None, Some(&["wind_u".to_string()]), None, None),
        Err(DataServerError::InvalidParameter(_))
    ));

    // Pinned instance: exact, and to the minute; a datetime excluding the
    // anchor has no data (404, which a datetime list skips, #1500), one
    // containing it is fine; an unretained pin is no run.
    assert!(engine
        .query_area(&coords, None, None, None, Some(anchor))
        .is_ok());
    assert!(engine
        .query_area(
            &coords,
            None,
            None,
            None,
            Some(anchor + Duration::seconds(30))
        )
        .is_ok());
    assert!(matches!(
        engine.query_area(&coords, None, None, None, Some(anchor + Duration::hours(1))),
        Err(DataServerError::ReferenceTimeNotFound(_))
    ));
    assert!(matches!(
        engine.query_area(
            &coords,
            Some((
                anchor + Duration::minutes(5),
                anchor + Duration::minutes(10)
            )),
            None,
            None,
            Some(anchor)
        ),
        Err(DataServerError::LocationNotFound(_))
    ));
    assert!(engine
        .query_area(
            &coords,
            Some((anchor, anchor + Duration::minutes(10))),
            None,
            None,
            Some(anchor)
        )
        .is_ok());

    // Unpinned datetime honours BOTH bounds (the #548 rule); none anchored
    // inside is no data, a 404 a datetime list skips (#1500).
    assert!(engine
        .query_area(
            &coords,
            Some((anchor - Duration::minutes(1), anchor)),
            None,
            None,
            None
        )
        .is_ok());
    assert!(matches!(
        engine.query_area(
            &coords,
            Some((anchor + Duration::minutes(1), anchor + Duration::hours(2))),
            None,
            None,
            None
        ),
        Err(DataServerError::LocationNotFound(_))
    ));
    // A datetime list's instants one by one, as api-edr's `datetime_list`
    // runs them: the anchor answers, the minute after it is skipped. Both
    // routes, latest and the pinned instance.
    for pin in [None, Some(anchor)] {
        let instant = |t: DateTime<Utc>| engine.query_area(&coords, Some((t, t)), None, None, pin);
        assert!(instant(anchor).is_ok(), "{pin:?}");
        assert!(
            matches!(
                instant(anchor + Duration::minutes(1)),
                Err(DataServerError::LocationNotFound(_))
            ),
            "{pin:?}"
        );
    }

    // A polygon off the motion grid has no data there: a 404, as on the
    // other gridded engines, never a 400 failing a list.
    let off_grid = format!(
        "POLYGON(({w} {s},{e} {s},{e} {n},{w} {n},{w} {s}))",
        w = EXTENT[2] + 5.0,
        s = EXTENT[1],
        e = EXTENT[2] + 6.0,
        n = EXTENT[3]
    );
    assert!(matches!(
        engine.query_area(&off_grid, None, None, None, None),
        Err(DataServerError::LocationNotFound(_))
    ));

    // Sub-block bbox inside the grid still gets a block.
    let tiny = format!(
        "POLYGON(({w} {s},{e} {s},{e} {n},{w} {n},{w} {s}))",
        w = 5.001,
        s = 55.001,
        e = 5.002,
        n = 55.002
    );
    assert!(engine.query_area(&tiny, None, None, None, None).is_ok());

    // #671: a non-rectangular polygon masks the blocks outside it. Right
    // triangle with the right angle at the south-west corner of the extent.
    let tri = format!(
        "POLYGON(({w} {s},{e} {s},{w} {n},{w} {s}))",
        w = EXTENT[0],
        s = EXTENT[1],
        e = EXTENT[2],
        n = EXTENT[3]
    );
    let CoverageResponse::Single(tri_cov) = engine
        .query_area(&tri, None, None, None, None)
        .expect("triangle area query")
    else {
        panic!("expected a single coverage");
    };
    let DomainDescription::Grid { x: tx, y: ty, .. } = &tri_cov.domain else {
        panic!("expected a Grid domain");
    };
    let tu = &tri_cov.ranges["motion_u"].values;
    // y ascends: the NE corner is the last row's last column.
    assert!(
        tu[tu.len() - 1].is_none(),
        "NE block outside the triangle must be null"
    );
    assert!(
        tu[0].is_some(),
        "SW block inside the triangle must have a value"
    );
    let inside = tu.iter().filter(|v| v.is_some()).count();
    assert!(
        inside > 0 && inside * 3 < tx.len() * ty.len() * 2,
        "about half the bbox masked: {inside}/{}",
        tx.len() * ty.len()
    );

    // #966: a rectangle keeps every block whose footprint meets it, a block
    // centred just outside included; only the padding blocks wholly outside
    // the bbox are on the axes without values.
    let (w, s, e, n) = (2.5, 52.5, 7.5, 57.5);
    let rect = format!("POLYGON(({w} {s},{e} {s},{e} {n},{w} {n},{w} {s}))");
    let CoverageResponse::Single(rect_cov) = engine
        .query_area(&rect, None, None, None, None)
        .expect("rectangle area query")
    else {
        panic!("expected a single coverage");
    };
    let DomainDescription::Grid { x: rx, y: ry, .. } = &rect_cov.domain else {
        panic!("expected a Grid domain");
    };
    assert!(rx[0] < w && rx[rx.len() - 1] > e, "padded x axis {rx:?}");
    let (hx, hy) = ((rx[1] - rx[0]) / 2.0, (ry[1] - ry[0]) / 2.0);
    let ru = &rect_cov.ranges["motion_u"].values;
    let (mut valued_outside, mut null_padding) = (0, 0);
    for (iy, &lat) in ry.iter().enumerate() {
        for (ix, &lon) in rx.iter().enumerate() {
            let meets = lon - hx <= e && lon + hx >= w && lat - hy <= n && lat + hy >= s;
            let valued = ru[iy * rx.len() + ix].is_some();
            assert_eq!(valued, meets, "block centred at ({lon}, {lat})");
            let centre_in = (w..=e).contains(&lon) && (s..=n).contains(&lat);
            valued_outside += usize::from(valued && !centre_in);
            null_padding += usize::from(!valued);
        }
    }
    assert!(valued_outside > 0 && null_padding > 0);
}

#[test]
fn startup_replays_cells_without_publishing_old_forecasts() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    let times: Vec<_> = (0..8).map(|i| t0() + Duration::minutes(i * 5)).collect();
    let (_, engine) = build("PT30M", &times);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(
        page.features[0].properties.get("track_age"),
        Some(&PropertyValue::Integer(8))
    );
    assert_eq!(engine.raster_info().reference_times, vec![times[7]]);
    assert_eq!(engine.track_metrics().0, 0, "no replay births in telemetry");
    engine.poll_once();
    assert_eq!(
        engine
            .get_features(&FeatureQuery::default())
            .unwrap()
            .features[0]
            .id,
        page.features[0].id
    );
}

#[test]
fn unknown_and_outside_lightning_coverage_are_not_measured_quiet() {
    use ds_core::events::{EventPoint, EventSource};
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    struct EmptyNetwork(Option<bool>);
    impl EventSource for EmptyNetwork {
        fn covers(&self, _: [f64; 4]) -> Option<bool> {
            self.0
        }
        fn recent_events(
            &self,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
            _: usize,
        ) -> Result<Vec<EventPoint>, DataServerError> {
            Ok(Vec::new())
        }
    }
    for coverage in [None, Some(false), Some(true)] {
        let (_, engine) = build("PT30M", &[t0(), t0() + Duration::minutes(5)]);
        let engine = engine.with_lightning_source(Arc::new(EmptyNetwork(coverage)));
        engine.poll_once();
        let page = engine.get_features(&FeatureQuery::default()).unwrap();
        let props = &page.features[0].properties;
        assert_eq!(
            props.get("lightning_coverage"),
            Some(
                &coverage
                    .map(PropertyValue::Bool)
                    .unwrap_or(PropertyValue::Null)
            )
        );
        for field in ["flash_count", "cg_count", "ic_count"] {
            assert_eq!(
                props.get(field),
                Some(&if coverage == Some(true) {
                    PropertyValue::Integer(0)
                } else {
                    PropertyValue::Null
                })
            );
        }
        for name in props.keys() {
            if name == "significance_contributions" {
                continue;
            }
            assert!(engine.filterables().contains(name), "{name}");
        }
    }
}

#[test]
fn startup_replay_caps_io_even_with_a_long_source_history() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    let times: Vec<_> = (0..40).map(|i| t0() + Duration::minutes(i * 5)).collect();
    let (_, engine) = build("PT30M", &times);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    assert_eq!(
        page.features[0].properties.get("track_age"),
        Some(&PropertyValue::Integer(9)),
        "eight replay observations plus the published analysis, not forty serial reads"
    );
}

#[test]
fn physical_cell_area_reaches_served_facts_and_bootstrap_uses_same_floor() {
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    struct Rows;
    impl MapEngine for Rows {
        fn raster_info(&self) -> RasterInfo {
            let mut info = MockSource {
                times: RwLock::new(vec![
                    t0(),
                    t0() + Duration::minutes(5),
                    t0() + Duration::minutes(10),
                ]),
            }
            .raster_info();
            info.spatial_extent = Some([20.0, 56.0, 21.0, 72.0]);
            info.grid_size = Some([128, 128]);
            info
        }
        fn get_raster_tile(
            &self,
            _bbox: [f64; 4],
            width: u32,
            height: u32,
            _time: Option<DateTime<Utc>>,
            _crs: &OutputCrs,
            _parameter: Option<&str>,
            _z: Option<f64>,
            _run: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            assert_eq!((width, height), (128, 128));
            let mut data = vec![0; (width * height) as usize];
            for row in [4, 123] {
                for x in 40..50 {
                    data[row * 128 + x] = ECHO_RAW;
                }
            }
            data[123 * 128 + 90] = ECHO_RAW; // < 10 px but > 2.5 km²
            Ok(RasterTile {
                width,
                height,
                values: RasterValues::U8 {
                    data,
                    nodata: Some(NODATA),
                    gain: 0.4,
                    offset: -30.0,
                },
            })
        }
    }
    let engine = NowcastEngine::new("physical", "rows", Arc::new(Rows), &base_config()).unwrap();
    engine.poll_once();
    let features = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features;
    assert_eq!(features.len(), 3);
    let mut areas = Vec::new();
    for feature in features {
        assert_eq!(
            feature.properties["track_age"],
            PropertyValue::Integer(3),
            "bootstrap must retain the same small cell as live segmentation"
        );
        let PropertyValue::Float(area) = feature.properties["area_km2"] else {
            panic!("missing area")
        };
        areas.push(area);
        let severity = if area >= 50.0 { "moderate" } else { "weak" };
        assert_eq!(
            feature.properties["severity"],
            PropertyValue::String(severity.into())
        );
    }
    areas.sort_by(f64::total_cmp);
    let expected = |row: f64, count: f64| {
        count * engine_nowcast::KM_PER_DEG.powi(2) / 128.0
            * (16.0 / 128.0)
            * (72.0 - (row + 0.5) * 16.0 / 128.0).to_radians().cos()
    };
    for (actual, expected) in areas.into_iter().zip([
        expected(123.0, 1.0),
        expected(4.0, 10.0),
        expected(123.0, 10.0),
    ]) {
        assert!((actual - expected).abs() < 0.051, "{actual} != {expected}");
    }
}

/// The public motion product must match the helper used by skill_spike over
/// consecutive generations, including history truncation and a skipped frame.
#[test]
fn served_motion_matches_harness_pipeline_across_irregular_generations() {
    use ds_core::edr_engine::EdrEngine;
    use ds_core::model::CoverageResponse;
    use engine_nowcast::motion_grid::{motion_grid, GridSpec};
    use engine_nowcast::motion_pipeline::{estimate_production_motion, MotionEstimate};
    use engine_nowcast::Grid;

    let times: Vec<_> = [0, 5, 10, 20]
        .into_iter()
        .map(|m| t0() + Duration::minutes(m))
        .collect();
    let frames: Vec<_> = times
        .iter()
        .map(|t| {
            Grid::new(
                W as usize,
                H as usize,
                truth_frame(*t)
                    .into_iter()
                    .map(|v| (v as f64 * 0.4 - 30.0) as f32)
                    .collect(),
            )
        })
        .collect();
    let (source, engine) = build_with_history("PT30M", &times[..2], 3);
    let (px_km, _) = engine_nowcast::lonlat_grid_km_per_px(EXTENT, W, H);
    let spec = GridSpec {
        west: EXTENT[0],
        north: EXTENT[3],
        dlon: (EXTENT[2] - EXTENT[0]) / W as f64,
        dlat: (EXTENT[3] - EXTENT[1]) / H as f64,
        width: W,
        height: H,
    };
    let coords = "POLYGON((0 50,10 50,10 60,0 60,0 50))";
    let mut previous: Option<MotionEstimate> = None;
    for i in 1..times.len() {
        *source.times.write().unwrap() = times[..=i].to_vec();
        engine.poll_once();
        let start = (i + 1).saturating_sub(3);
        let refs: Vec<_> = frames[start..=i].iter().collect();
        let intervals: Vec<_> = times[start..=i]
            .windows(2)
            .map(|p| (p[1] - p[0]).num_seconds() as f32)
            .collect();
        let estimate = estimate_production_motion(
            &refs,
            &intervals,
            px_km * 1000.0,
            10.0,
            previous.as_ref().map(|p| (&p.field, p.interval_secs)),
        );
        let expected = motion_grid(
            &estimate.field,
            &spec,
            estimate.interval_secs as f64,
            EXTENT,
        )
        .unwrap();
        let CoverageResponse::Single(actual) =
            engine.query_area(coords, None, None, None, None).unwrap()
        else {
            panic!("expected a single motion coverage");
        };
        for (name, values) in [
            ("motion_u", expected.u),
            ("motion_v", expected.v),
            ("motion_quality", expected.quality),
        ] {
            assert_eq!(
                actual.ranges[name].values,
                values
                    .into_iter()
                    .map(|v| Some((v * 100.0).round() / 100.0))
                    .collect::<Vec<_>>(),
                "{name} at generation {i}"
            );
        }
        previous = Some(estimate);
    }
}

/// A whole-grid named area for the reload regressions.
struct ReloadAreas(&'static str);
impl ds_core::feature_engine::FeatureEngine for ReloadAreas {
    fn get_features(
        &self,
        _: &ds_core::feature::FeatureQuery,
    ) -> Result<ds_core::feature::FeaturePage, DataServerError> {
        use ds_core::feature::*;
        Ok(FeaturePage {
            features: vec![Feature {
                id: "area".into(),
                geometry: Arc::new(Geometry::Polygon {
                    exterior: vec![[0., 50.], [10., 50.], [10., 60.], [0., 60.], [0., 50.]],
                    holes: vec![],
                }),
                properties: Arc::new(
                    [("name".into(), PropertyValue::String(self.0.into()))]
                        .into_iter()
                        .collect(),
                ),
                related: Vec::new(),
            }],
            number_matched: Some(1),
            number_returned: 1,
            next_offset: None,
            next_cursor: None,
        })
    }
    fn get_feature(&self, _: &str) -> Result<ds_core::feature::Feature, DataServerError> {
        unreachable!()
    }
}

#[test]
fn compatible_reload_preserves_runs_history_ids_and_updates_impact_next_generation() {
    use ds_core::edr_engine::EdrEngine;
    use ds_core::feature::{DatetimeInterval, FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    let a1 = t0() + Duration::minutes(5);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), a1]),
    });
    let mut cfg = base_config();
    cfg.impact_source = Some("areas".into());
    let build = |name| {
        NowcastEngine::new("nc", "mock", source.clone(), &cfg)
            .unwrap()
            .with_impact_source(Arc::new(ReloadAreas(name)), "name", None)
    };
    let engine = Arc::new(build("Old area"));
    engine.poll_once();
    source
        .times
        .write()
        .unwrap()
        .push(a1 + Duration::minutes(5));
    engine.poll_once();
    let history_query = FeatureQuery {
        datetime: Some(DatetimeInterval {
            start: Some(a1),
            end: Some(a1),
        }),
        ..Default::default()
    };
    let history = engine.get_features(&history_query).unwrap().features;
    let latest = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features;
    let runs = engine.raster_info().reference_times;
    let pixels = render_raw(&engine, a1 + Duration::minutes(10));
    let counters = engine.track_metrics();
    let update = engine
        .prepare_dependency_update(&build("New area"))
        .unwrap();
    assert_eq!(
        engine.get_features(&history_query).unwrap().features[0].properties,
        history[0].properties
    );
    update.apply();
    assert!(engine.has_data());
    assert_eq!(engine.raster_info().reference_times, runs);
    assert_eq!(engine.get_instances().len(), 2);
    assert_eq!(render_raw(&engine, a1 + Duration::minutes(10)), pixels);
    assert_eq!(engine.track_metrics(), counters);
    engine.poll_once(); // same anchor: never double-advance tracks or rewrite a run
    assert_eq!(engine.metrics().0, 2);
    let a3 = a1 + Duration::minutes(10);
    source.times.write().unwrap().push(a3);
    engine.poll_once();
    let current = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features;
    assert_eq!(current[0].id, latest[0].id);
    assert_eq!(
        current[0].properties.get("track_age"),
        Some(&PropertyValue::Integer(4))
    );
    assert_eq!(
        current[0].properties.get("impact_over"),
        Some(&PropertyValue::String("New area".into()))
    );
    assert_eq!(
        engine.get_features(&history_query).unwrap().features[0].properties,
        history[0].properties
    );
    assert_eq!(
        history[0].properties.get("impact_over"),
        Some(&PropertyValue::String("Old area".into()))
    );
    assert_eq!(engine.get_instances().len(), 3);

    // A rejected load can drop its staged update without touching the live engine.
    drop(
        engine
            .prepare_dependency_update(&build("Rejected area"))
            .unwrap(),
    );
    source
        .times
        .write()
        .unwrap()
        .push(a3 + Duration::minutes(5));
    engine.poll_once();
    assert_eq!(
        engine
            .get_features(&FeatureQuery::default())
            .unwrap()
            .features[0]
            .properties
            .get("impact_over"),
        Some(&PropertyValue::String("New area".into()))
    );
    // Equal geometry is insufficient to prove that another source has the same data.
    let replacement = NowcastEngine::new(
        "nc",
        "mock",
        Arc::new(MockSource {
            times: RwLock::new(vec![t0(), a1]),
        }),
        &cfg,
    )
    .unwrap()
    .with_impact_source(Arc::new(ReloadAreas("New area")), "name", None);
    assert!(engine.prepare_dependency_update(&replacement).is_none());
    let mut changed = cfg.clone();
    changed.min_echo += 1.;
    let replacement = NowcastEngine::new("nc", "mock", source, &changed)
        .unwrap()
        .with_impact_source(Arc::new(ReloadAreas("New area")), "name", None);
    assert!(engine.prepare_dependency_update(&replacement).is_none());
}

#[test]
fn reload_during_generation_uses_one_dependency_snapshot_and_resets_lightning_baseline() {
    use ds_core::events::{EventPoint, EventSource};
    use ds_core::feature::{FeatureQuery, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex,
    };
    struct Strikes {
        block: AtomicBool,
        entered: mpsc::SyncSender<()>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
        count: usize,
    }
    impl EventSource for Strikes {
        fn covers(&self, _: [f64; 4]) -> Option<bool> {
            Some(true)
        }
        fn recent_events(
            &self,
            _: DateTime<Utc>,
            end: DateTime<Utc>,
            _: usize,
        ) -> Result<Vec<EventPoint>, DataServerError> {
            if self.block.swap(false, Ordering::SeqCst) {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .unwrap();
            }
            let (x, y) = disc_center(end);
            Ok(vec![
                EventPoint {
                    time: end,
                    lon: x / W as f64 * 10.,
                    lat: 60. - y / H as f64 * 10.,
                    attrs: Default::default()
                };
                self.count
            ])
        }
    }
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let release = Arc::new(Mutex::new(release_rx));
    let a1 = t0() + Duration::minutes(5);
    let source = Arc::new(MockSource {
        times: RwLock::new(vec![t0(), a1]),
    });
    let mut cfg = base_config();
    cfg.lightning_source = Some("lightning".into());
    cfg.impact_source = Some("areas".into());
    let old = Arc::new(Strikes {
        block: AtomicBool::new(false),
        entered: entered.clone(),
        release: release.clone(),
        count: 30,
    });
    let engine = Arc::new(
        NowcastEngine::new("nc", "mock", source.clone(), &cfg)
            .unwrap()
            .with_lightning_source(old.clone())
            .with_impact_source(Arc::new(ReloadAreas("Old")), "name", None),
    );
    // Establish a usable jump baseline before replacing the events source.
    for i in 1..=3 {
        if i > 1 {
            source
                .times
                .write()
                .unwrap()
                .push(t0() + Duration::minutes(i * 5));
        }
        engine.poll_once();
    }
    let before = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features
        .remove(0);
    assert_eq!(
        before.properties.get("lightning_jump"),
        Some(&PropertyValue::Bool(false))
    );
    old.block.store(true, Ordering::SeqCst);
    source
        .times
        .write()
        .unwrap()
        .push(t0() + Duration::minutes(20));
    std::thread::scope(|scope| {
        scope.spawn(|| engine.poll_once());
        // Generation has captured old sources and entered its lightning fetch.
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        let new = Arc::new(Strikes {
            block: AtomicBool::new(false),
            entered: entered.clone(),
            release: release.clone(),
            count: 300,
        });
        let replacement = NowcastEngine::new("nc", "mock", source.clone(), &cfg)
            .unwrap()
            .with_lightning_source(new)
            .with_impact_source(Arc::new(ReloadAreas("New")), "name", None);
        engine
            .prepare_dependency_update(&replacement)
            .unwrap()
            .apply();
        release_tx.send(()).unwrap();
    });
    let old_generation = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features
        .remove(0);
    assert_eq!(
        old_generation.properties.get("impact_over"),
        Some(&PropertyValue::String("Old".into()))
    );
    assert_eq!(
        old_generation.properties.get("flash_count"),
        Some(&PropertyValue::Integer(30))
    );
    source
        .times
        .write()
        .unwrap()
        .push(t0() + Duration::minutes(25));
    engine.poll_once();
    let new_generation = engine
        .get_features(&FeatureQuery::default())
        .unwrap()
        .features
        .remove(0);
    assert_eq!(new_generation.id, before.id);
    assert_eq!(
        new_generation.properties.get("impact_over"),
        Some(&PropertyValue::String("New".into()))
    );
    assert_eq!(
        new_generation.properties.get("flash_count"),
        Some(&PropertyValue::Integer(300))
    );
    assert_eq!(
        new_generation.properties.get("lightning_jump"),
        Some(&PropertyValue::Null),
        "new network must not appear to jump against old network rates"
    );
    assert_eq!(
        new_generation.properties.get("jump_sigma"),
        Some(&PropertyValue::Null)
    );
}

#[test]
fn reload_rejects_geometry_and_product_changes_even_with_the_same_source_arc() {
    struct MutableInfo {
        inner: MockSource,
        info: RwLock<RasterInfo>,
    }
    impl MapEngine for MutableInfo {
        fn get_raster_tile(
            &self,
            bbox: [f64; 4],
            width: u32,
            height: u32,
            time: Option<DateTime<Utc>>,
            crs: &OutputCrs,
            parameter: Option<&str>,
            z: Option<f64>,
            rt: Option<DateTime<Utc>>,
        ) -> Result<RasterTile, DataServerError> {
            self.inner
                .get_raster_tile(bbox, width, height, time, crs, parameter, z, rt)
        }
        fn raster_info(&self) -> RasterInfo {
            self.info.read().unwrap().clone()
        }
    }
    let inner = MockSource {
        times: RwLock::new(vec![t0(), t0() + Duration::minutes(5)]),
    };
    let original = inner.raster_info();
    let source = Arc::new(MutableInfo {
        inner,
        info: RwLock::new(original.clone()),
    });
    let engine =
        Arc::new(NowcastEngine::new("nc", "mock", source.clone(), &base_config()).unwrap());
    engine.poll_once();
    let candidate = || NowcastEngine::new("nc", "mock", source.clone(), &base_config()).unwrap();
    assert!(engine.prepare_dependency_update(&candidate()).is_some());
    let mut changes = vec![];
    let mut changed = original.clone();
    changed.spatial_extent = Some([1., 50., 11., 60.]);
    changes.push(changed);
    let mut changed = original.clone();
    changed.grid_size = Some([100, 100]);
    changes.push(changed);
    let mut changed = original.clone();
    changed.parameter = "rainfall".into();
    changes.push(changed);
    let mut changed = original.clone();
    changed.unit = "mm/h".into();
    changes.push(changed);
    let mut changed = original.clone();
    changed.native_crs = "EPSG:3857".into();
    changes.push(changed);
    let mut changed = original.clone();
    changed.parameters = vec![ds_core::map_engine::ParameterInfo {
        name: "other".into(),
        title: "Other product".into(),
        unit: "".into(),
    }];
    changes.push(changed);
    let mut changed = original.clone();
    changed.vertical = Some(ds_core::vertical::VerticalDimension {
        kind: ds_core::vertical::VerticalKind::Height,
        levels: vec![100.],
    });
    changes.push(changed);
    for changed in changes {
        *source.info.write().unwrap() = changed;
        assert!(
            engine.prepare_dependency_update(&candidate()).is_none(),
            "changed source contract must reset on reload"
        );
    }
    *source.info.write().unwrap() = original.clone();
    assert!(engine.prepare_dependency_update(&candidate()).is_some());
    // If a live source already generated under a changed contract, restoring
    // its old metadata must not make that mixed history eligible for reuse.
    source.info.write().unwrap().unit = "mm/h".into();
    source
        .info
        .write()
        .unwrap()
        .times
        .push(t0() + Duration::minutes(10));
    engine.poll_once();
    *source.info.write().unwrap() = original;
    assert!(engine.prepare_dependency_update(&candidate()).is_none());
}

/// A tracked cell as an EDR item (#970): its radius query is the cell's
/// area as a disc at the frame it was observed in, and the query answers
/// motion vectors. A circle far narrower than a motion block answers too
/// (the #671 mask fallback), which is why the radius has no floor.
#[test]
fn a_cell_item_names_a_radius_query_that_answers() {
    use ds_core::edr_engine::EdrEngine;
    use ds_core::feature::{FeatureQuery, Geometry, PropertyValue};
    use ds_core::feature_engine::FeatureEngine;
    use ds_core::model::CoverageResponse;

    let anchor = t0() + Duration::minutes(5);
    let (_source, engine) = build("PT30M", &[t0(), anchor]);
    engine.poll_once();
    let page = engine.get_features(&FeatureQuery::default()).unwrap();
    let cell = &page.features[0];
    let Some(&PropertyValue::Float(area)) = cell.properties.get("area_km2") else {
        panic!("a cell has an area");
    };
    let Some(PropertyValue::String(observed)) = cell.properties.get("observed") else {
        panic!("a cell has an observation time");
    };
    let radius = engine.item_radius(cell).expect("a cell has a radius query");
    let disc = (area / std::f64::consts::PI).sqrt();
    assert!(
        (radius.within_km - disc).abs() < 1e-9,
        "{radius:?} vs {disc}"
    );
    assert_eq!(radius.datetime, Some(observed.parse().unwrap()));

    let Geometry::Point { x, y } = *cell.geometry else {
        panic!("a cell is a point");
    };
    // The cell's circle and a 10 m one, far inside one motion block.
    for within_m in [radius.within_km * 1000.0, 10.0] {
        let CoverageResponse::Single(cov) = engine
            .query_radius(&format!("POINT({x} {y})"), within_m, None, None, None, None)
            .expect("the cell's radius query answers")
        else {
            panic!("expected a single coverage");
        };
        assert!(
            cov.ranges["motion_u"].values.iter().any(Option::is_some),
            "{within_m} m"
        );
    }

    // Not a cell: no area, no radius query.
    let mut plain = cell.clone();
    plain.properties = Arc::new(Default::default());
    assert!(engine.item_radius(&plain).is_none());
}
