//! Vertical selection for the pressure and model-level collection views.

use super::*;
use ds_core::vertical::{in_axis_order, VerticalDimension, VerticalKind};

impl GribEngine {
    pub(crate) fn vertical_kind(&self) -> Option<VerticalKind> {
        match self.family {
            Some(GribLevelType::Pressure) => Some(VerticalKind::Pressure),
            Some(GribLevelType::Model) => Some(VerticalKind::ModelLevel),
            _ => None,
        }
    }

    pub(crate) fn vertical_extent(&self, catalog: &Catalog) -> Option<VerticalDimension> {
        self.vertical_kind()
            .filter(|_| !catalog.vertical_levels.is_empty())
            .map(|kind| VerticalDimension::new(kind, catalog.vertical_levels.clone()))
    }

    /// Exact discrete selection; unavailable levels never silently snap to a
    /// different surface. Missing fields at a valid level remain missing.
    ///
    /// A requested list (`z=850,700`, or the levels `Rn/min/step` expands
    /// to) keeps the run's levels it names, as an interval keeps those
    /// inside it (`/req/edr/z-response` B, D, E): a level the run lacks is
    /// dropped, and only a request naming none of them is a 400. They come
    /// in the run's order, bottom first as without `z`, each once, whatever
    /// the list's order (`in_axis_order`, #1434: a CoverageJSON axis is
    /// monotonic), and every query builds its values level by level in it.
    pub(crate) fn selected_levels(
        &self,
        catalog: &Catalog,
        run: DateTime<Utc>,
        z: Option<&[f64]>,
    ) -> Result<Vec<Option<f64>>, DataServerError> {
        if self.vertical_kind().is_none() {
            if z.is_some() {
                return Err(DataServerError::InvalidParameter(
                    "This collection has no vertical axis".into(),
                ));
            }
            return Ok(vec![None]);
        }
        let available = catalog
            .levels
            .get(&run)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let levels: Vec<Option<f64>> = match z {
            Some(z) => in_axis_order(z, available)
                .into_iter()
                .filter(|value| available.contains(value))
                .map(Some)
                .collect(),
            None => available.iter().copied().map(Some).collect(),
        };
        if levels.is_empty() {
            return Err(DataServerError::InvalidParameter(format!(
                "The requested vertical levels select none of the levels available in this \
                 run; available levels: {available:?}"
            )));
        }
        Ok(levels)
    }

    pub(crate) fn keys_at_level(keys: &ParameterKeys, level: Option<f64>) -> ParameterKeys {
        let mut keys = keys.clone();
        for key in keys.values_mut() {
            key.level = Self::key_level(key, level);
        }
        keys
    }

    /// The level [`Self::keys_at_level`] moves `key` to: `level`, else the
    /// key's own.
    pub(crate) fn key_level(key: &ParameterKey, level: Option<f64>) -> Option<u32> {
        level.map_or(key.level, |level| Some(level as u32))
    }

    pub(crate) fn validate_parameters(
        &self,
        keys: &ParameterKeys,
        params: &[String],
    ) -> Result<(), DataServerError> {
        for name in params {
            if !keys.contains_key(name) {
                return Err(DataServerError::InvalidParameter(format!(
                    "Parameter '{name}' is unavailable in this collection and run"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{message, TestSource};

    fn split_config(source: &TestSource) -> GribConfig {
        let mut config = source.config();
        config.level_types = Some(vec![
            GribLevelType::Single,
            GribLevelType::Pressure,
            GribLevelType::Model,
        ]);
        config
    }

    #[test]
    fn metadata_fallback_preserves_type_name_and_exact_level_identity() {
        let source = TestSource::new();
        let owner = GribEngine::new("metadata", &source.config()).unwrap();
        let view = |family: GribLevelType| GribEngine {
            collection_id: format!("metadata-{}", family.suffix()),
            family: Some(family),
            source: owner.source.clone(),
        };
        let pressure = view(GribLevelType::Pressure);
        let model = view(GribLevelType::Model);
        let single = view(GribLevelType::Single);
        let key = |name: &str, levtype: &str, level| ParameterKey {
            param: name.into(),
            levtype: levtype.into(),
            level: Some(level),
        };
        let lookup = |engine: &GribEngine, key: ParameterKey| {
            engine.param_metadata_for(
                &[(key.param.clone(), key.clone())].into_iter().collect(),
                &key.param,
            )
        };
        let mut grid =
            reader::decode_message(&message(0, 280.0, [0; 4], 100, 50000), "FIELD").unwrap();
        owner.populate_metadata(
            &key("FIELD", "pl", 500),
            &grid,
            wgrib2_index::StepKind::Average {
                start: Step::ZERO,
                end: Step::hours(6),
            },
        );
        // Distinct WMO units under the same provider name must not leak
        // between the pressure and model indexes.
        grid.triple = (0, 2, 2); // u-component of wind
        grid.first_surface_type = 105;
        grid.first_surface_value = Some(1.0);
        owner.populate_metadata(
            &key("FIELD", "ml", 1),
            &grid,
            wgrib2_index::StepKind::Instant,
        );

        let fallback = lookup(&pressure, key("FIELD", "pl", 850));
        assert_eq!(fallback.source_unit, SourceUnit::Kelvin);
        assert!((fallback.display.convert(280.0) - 6.85).abs() < 1e-9);
        assert!(fallback.label().contains("6 h average"));
        assert_eq!(fallback.first_surface_type, None);
        assert_eq!(fallback.first_surface_value, None);
        let model_meta = lookup(&model, key("FIELD", "ml", 137));
        assert_eq!(model_meta.source_unit, SourceUnit::MetresPerSecond);
        assert_eq!(model_meta.window_qualifier, None);
        for missing in [key("OTHER", "pl", 500), key("FIELD", "sol", 500)] {
            let meta = lookup(&pressure, missing.clone());
            assert_eq!(meta.label(), missing.param);
            assert_eq!(meta.display.display_unit, "");
        }

        // Once the exact level is decoded its own metadata takes precedence,
        // without changing the representative used for other unprobed levels.
        grid.triple = (0, 3, 0); // pressure
        grid.first_surface_type = 100;
        grid.first_surface_value = Some(85000.0);
        owner.populate_metadata(
            &key("FIELD", "pl", 850),
            &grid,
            wgrib2_index::StepKind::Instant,
        );
        assert_eq!(
            lookup(&pressure, key("FIELD", "pl", 850)).source_unit,
            SourceUnit::Pascal
        );
        assert_eq!(
            lookup(&pressure, key("FIELD", "pl", 700)).source_unit,
            SourceUnit::Kelvin
        );

        grid.triple = (0, 0, 0);
        grid.first_surface_type = 103;
        grid.first_surface_value = Some(2.0);
        owner.populate_metadata(
            &key("FIELD", "hag", 2),
            &grid,
            wgrib2_index::StepKind::Instant,
        );
        for engine in [&single, &owner] {
            assert!(lookup(engine, key("FIELD", "hag", 2))
                .label()
                .contains("2 m above ground"));
            assert_eq!(
                lookup(engine, key("FIELD", "hag", 10)).display.display_unit,
                ""
            );
        }
        assert_eq!(
            owner.storage_bytes_read(),
            0,
            "metadata lookup must not fetch data"
        );
    }

    #[test]
    fn render_version_follows_late_default_levels_without_churning_other_families() {
        for (family, surface, first, first_encoded, later, later_encoded) in [
            (
                GribLevelType::Pressure,
                100,
                "500 mb",
                50000,
                "850 mb",
                85000,
            ),
            (
                GribLevelType::Model,
                105,
                "1 hybrid level",
                1,
                "137 hybrid level",
                137,
            ),
        ] {
            let source = TestSource::new();
            source.write(
                "single",
                &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
                0,
            );
            source.write(
                "first",
                &[(
                    "TMP",
                    first,
                    message(0, 250.0, [0; 4], surface, first_encoded),
                )],
                0,
            );
            let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
            let views = engine.level_collections();
            let view = views
                .iter()
                .find(|view| view.family == Some(family))
                .unwrap();
            let single = views
                .iter()
                .find(|view| view.family == Some(GribLevelType::Single))
                .unwrap();
            let reference = "2026-04-05T00:00:00Z".parse().unwrap();
            // Map tiles store f32 (#475): compare at f32 precision.
            let render = |z| {
                view.get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    Some(reference),
                    &OutputCrs::Wgs84,
                    Some("TMP"),
                    z,
                    Some(reference),
                )
                .unwrap()
                .values
                .iter_values()
                .next()
                .unwrap()
                .unwrap()
            };
            let version = view.content_version();
            let single_version = single.content_version();
            assert_ne!(version, 0, "explicit-TIME responses must revalidate");
            assert_eq!(render(None) as f32, -23.15);
            // The version the map caches key one frame on (#1334).
            let frame = |engine: &GribEngine, z| {
                engine.content_version_for(Some("TMP"), Some(reference), Some(reference), z)
            };
            let drawn = frame(view, None);
            let single_frame = frame(single, None);
            assert_ne!(drawn, 0, "explicit-TIME responses must revalidate");

            source.write(
                "later",
                &[(
                    "TMP",
                    later,
                    message(0, 270.0, [0; 4], surface, later_encoded),
                )],
                0,
            );
            engine.scan_once().unwrap();
            // Both resolved times and the omitted z are unchanged. The content
            // version must invalidate rendered tiles and WMS metatiles instead.
            assert_eq!(
                view.resolve_time(Some(reference), Some(reference)),
                Some(reference)
            );
            assert_eq!(
                view.resolve_reference_time(Some(reference), Some(reference)),
                Some(reference)
            );
            assert_eq!(render(None) as f32, -3.15);
            let first_level = if family == GribLevelType::Pressure {
                500.0
            } else {
                1.0
            };
            assert_eq!(render(Some(first_level)) as f32, -23.15);
            assert_ne!(view.content_version(), version);
            assert_eq!(single.content_version(), single_version);
            // The frame without z draws the late level now, and its version
            // moves with it; the first level's frame still draws its message.
            let later_level = if family == GribLevelType::Pressure {
                850.0
            } else {
                137.0
            };
            assert_ne!(frame(view, None), drawn);
            assert_eq!(frame(view, None), frame(view, Some(later_level)));
            assert_eq!(frame(view, Some(first_level)), drawn);
            assert_eq!(frame(single, None), single_frame);

            let updated = view.content_version();
            // A new file in another family forces catalog rebuilding, but
            // must preserve the already rendered upper-air tiles.
            source.write(
                "single-later",
                &[("OTHER", "surface", message(0, 280.0, [0; 4], 1, 0))],
                0,
            );
            engine.scan_once().unwrap();
            assert_eq!(view.content_version(), updated);
            assert_ne!(single.content_version(), single_version);
            // The single view's frame does not draw the new product.
            assert_eq!(frame(single, None), single_frame);
            engine.scan_once().unwrap();
            assert_eq!(view.content_version(), updated);
        }
    }

    #[test]
    fn render_version_follows_late_canonical_level_in_single_and_legacy_collections() {
        for split in [false, true] {
            let source = TestSource::new();
            source.write(
                "skin",
                &[("TMP", "surface", message(0, 280.0, [0; 4], 1, 0))],
                0,
            );
            let config = if split {
                split_config(&source)
            } else {
                source.config()
            };
            let engine = GribEngine::new("forecast", &config).unwrap();
            let views = engine.level_collections();
            let view = if split { &views[0] } else { &engine };
            // Map tiles store f32 (#475): compare at f32 precision.
            let render = || {
                view.get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    None,
                    &OutputCrs::Wgs84,
                    Some("TMP"),
                    None,
                    None,
                )
                .unwrap()
                .values
                .iter_values()
                .next()
                .unwrap()
                .unwrap()
            };
            let version = view.content_version();
            // One frame's version, at the time and run the API layers
            // resolve and render (#1334).
            let frame = || {
                let run = view.resolve_parameter_reference_time(Some("TMP"), None, None);
                let time = view.resolve_parameter_time(Some("TMP"), None, run);
                view.content_version_for(Some("TMP"), time, run, None)
            };
            let drawn = frame();
            assert_eq!(render() as f32, 6.85);
            source.write(
                "air",
                &[("TMP", "2 m above ground", message(0, 290.0, [0; 4], 103, 2))],
                0,
            );
            engine.scan_once().unwrap();
            assert_eq!(render() as f32, 16.85);
            assert_ne!(view.content_version(), version);
            assert_ne!(frame(), drawn, "the frame draws the new canonical level");
        }
    }

    #[test]
    fn separate_files_share_one_source_and_keep_vertical_families_separate() {
        let source = TestSource::new();
        source.write(
            "surface",
            &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
            0,
        );
        source.write(
            "pressure",
            &[
                ("TMP", "850 mb", message(0, 270.0, [0; 4], 100, 85000)),
                ("TMP", "500 mb", message(0, 250.0, [0; 4], 100, 50000)),
            ],
            0,
        );
        source.write(
            "model",
            &[
                ("TMP", "1 hybrid level", message(0, 210.0, [0; 4], 105, 1)),
                ("TMP", "2 hybrid level", message(0, 220.0, [0; 4], 105, 2)),
            ],
            0,
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        assert_eq!(views.len(), 3);
        for view in &views {
            assert!(Arc::ptr_eq(&engine.source, &view.source));
        }
        let [single, pressure, model] = views.as_slice() else {
            panic!()
        };
        assert_eq!(single.collection_id(), "forecast-single");
        assert_eq!(pressure.collection_id(), "forecast-pressure");
        assert_eq!(model.collection_id(), "forecast-model");
        assert_eq!(single.get_vertical_extent(), None);
        assert_eq!(single.raster_info().vertical, None);
        for (view, kind, levels) in [
            (pressure, VerticalKind::Pressure, vec![850.0, 500.0]),
            (model, VerticalKind::ModelLevel, vec![2.0, 1.0]),
        ] {
            let vertical = view.get_vertical_extent().unwrap();
            assert_eq!(vertical.kind, kind);
            assert_eq!(vertical.levels, levels);
            assert_eq!(view.raster_info().vertical, Some(vertical));
            assert_eq!(view.get_parameters(), ["TMP"]);
            assert_eq!(
                view.get_parameter_descriptions()["TMP"].label,
                "Temperature"
            );
        }
        assert!(single.get_parameter_descriptions()["TMP"]
            .label
            .contains("2 m above ground"));
        let tile = |view: &GribEngine, z| {
            view.get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                1,
                1,
                None,
                &OutputCrs::Wgs84,
                Some("TMP"),
                z,
                None,
            )
            .unwrap()
            .values
            .iter_values()
            .next()
            .unwrap()
            .unwrap()
        };
        // Map tiles store f32 (#475): exact to f32 precision.
        assert_eq!(tile(single, None) as f32, 6.85);
        assert_eq!(tile(pressure, Some(500.0)) as f32, -23.15);
        assert_eq!(tile(model, Some(1.0)) as f32, -63.15);
        assert_eq!(tile(pressure, None) as f32, -3.15);
        let bytes = engine.storage_bytes_read();
        tile(pressure, Some(500.0));
        assert_eq!(
            engine.storage_bytes_read(),
            bytes,
            "view reads reuse the source cache"
        );
        assert!(single
            .query_position("POINT(0.5 0.5)", None, None, Some(&[2.0]), None)
            .is_err());
        assert!(pressure
            .query_position("POINT(0.5 0.5)", None, None, Some(&[2.0]), None)
            .is_err());
        assert!(model
            .query_position("POINT(0.5 0.5)", None, None, Some(&[850.0]), None)
            .is_err());
        assert!(pressure
            .query_position(
                "POINT(0.5 0.5)",
                None,
                Some(&["missing".into()]),
                None,
                None
            )
            .is_err());

        // A no-change scan must not append already-known messages again.
        engine.scan_once().unwrap();
        assert_eq!(
            engine.catalog().latest_run().unwrap().steps[&Step::ZERO]
                .messages
                .len(),
            5
        );
    }

    #[test]
    fn profiles_and_area_preserve_levels_and_missing_fields() {
        let source = TestSource::new();
        source.write(
            "f000",
            &[
                ("TMP", "850 mb", message(0, 270.0, [0; 4], 100, 85000)),
                ("TMP", "500 mb", message(0, 250.0, [0; 4], 100, 50000)),
                ("OTHER", "850 mb", message(0, 260.0, [0; 4], 100, 85000)),
            ],
            0,
        );
        source.write(
            "f001",
            &[("TMP", "850 mb", message(0, 271.0, [0; 4], 100, 85000))],
            1,
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        assert_eq!(views.len(), 1, "absent families are not collections");
        let pressure = &views[0];
        let CoverageResponse::Collection(profiles) = pressure
            .query_position("POINT(0.5 0.5)", None, Some(&["TMP".into()]), None, None)
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(profiles.len(), 2);
        for profile in &profiles {
            let DomainDescription::VerticalProfile { z, .. } = &profile.domain else {
                panic!()
            };
            assert_eq!(z.values, [850.0, 500.0]);
            assert_eq!(profile.ranges["TMP"].shape, [2]);
            assert_eq!(profile.ranges["TMP"].axis_names, ["z"]);
        }
        assert_eq!(profiles[1].ranges["TMP"].values[1], None);
        let CoverageResponse::Single(series) = pressure
            .query_position(
                "POINT(0.5 0.5)",
                None,
                Some(&["TMP".into()]),
                Some(&[500.0]),
                None,
            )
            .unwrap()
        else {
            panic!()
        };
        let DomainDescription::PointSeries { z: Some(z), .. } = &series.domain else {
            panic!()
        };
        assert_eq!(z.values, [500.0]);
        assert_eq!(series.ranges["TMP"].values[1], None);
        let reference: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
        let CoverageResponse::Single(area) = pressure
            .query_area(
                "0,0,1,1",
                Some((reference, reference)),
                Some(&["TMP".into(), "OTHER".into()]),
                None,
                None,
            )
            .unwrap()
        else {
            panic!()
        };
        let DomainDescription::Grid {
            t: Some(t),
            z: Some(z),
            ..
        } = &area.domain
        else {
            panic!()
        };
        assert_eq!(t, &[reference]);
        assert_eq!(z.values, [850.0, 500.0]);
        assert_eq!(area.ranges["TMP"].shape, [1, 2, 2, 2]);
        assert_eq!(area.ranges["TMP"].axis_names, ["t", "z", "y", "x"]);
        assert!(area.ranges["OTHER"].values[4..].iter().all(Option::is_none));
        assert!((area.ranges["TMP"].values[4].unwrap() + 23.15).abs() < 1e-9);
    }

    /// `/req/edr/z-response` B, D, E: a `z` list, or the levels a recurring
    /// interval expands to, keeps the run's levels it names, as an interval
    /// does; only a list naming none of them is a 400.
    #[test]
    fn z_lists_keep_the_available_levels_and_reject_only_none() {
        let source = TestSource::new();
        source.write(
            "f000",
            &[
                ("TMP", "850 mb", message(0, 270.0, [0; 4], 100, 85000)),
                ("TMP", "500 mb", message(0, 250.0, [0; 4], 100, 50000)),
            ],
            0,
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        let pressure = &views[0];
        let tmp = ["TMP".to_string()];
        let position =
            |z: &[f64]| pressure.query_position("POINT(0.5 0.5)", None, Some(&tmp), Some(z), None);
        let profile_levels = |z: &[f64]| match position(z).unwrap() {
            CoverageResponse::Collection(profiles) => match &profiles[0].domain {
                DomainDescription::VerticalProfile { z, .. } => z.values.clone(),
                other => panic!("{other:?}"),
            },
            CoverageResponse::Single(series) => match &series.domain {
                DomainDescription::PointSeries { z: Some(z), .. } => z.values.clone(),
                other => panic!("{other:?}"),
            },
        };
        // Unavailable members drop out; the run's order holds, repeats once.
        assert_eq!(
            profile_levels(&[500.0, 200.0, 850.0, 500.0]),
            [850.0, 500.0]
        );
        // `R4/1000/-150` = 1000, 850, 700, 550: only 850 is in the run.
        assert_eq!(profile_levels(&[1000.0, 850.0, 700.0, 550.0]), [850.0]);
        let CoverageResponse::Single(area) = pressure
            .query_area("0,0,1,1", None, Some(&tmp), Some(&[925.0, 500.0]), None)
            .unwrap()
        else {
            panic!()
        };
        let DomainDescription::Grid { z: Some(z), .. } = &area.domain else {
            panic!()
        };
        assert_eq!(z.values, [500.0]);
        // Naming none of the run's levels is a 400 listing the ones there are.
        for z in [&[925.0][..], &[925.0, 200.0]] {
            match position(z) {
                Err(DataServerError::InvalidParameter(m)) => {
                    assert!(m.contains("[850.0, 500.0]"), "{m}")
                }
                other => panic!("{z:?}: {other:?}"),
            }
        }
    }

    /// #1434: CoverageJSON 1.0 §9.6.1.1 requires a monotonic axis. A `z`
    /// list in any order answers bottom first, as the profile without `z`
    /// does, and each level's values move with it, on position and area.
    #[test]
    fn z_lists_answer_in_the_axis_order_with_their_values() {
        let source = TestSource::new();
        source.write(
            "f000",
            &[
                ("TMP", "1000 mb", message(0, 280.0, [0; 4], 100, 100000)),
                ("TMP", "850 mb", message(0, 270.0, [0; 4], 100, 85000)),
                ("TMP", "500 mb", message(0, 250.0, [0; 4], 100, 50000)),
            ],
            0,
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        let pressure = &views[0];
        let tmp = ["TMP".to_string()];
        let request = [500.0, 1000.0, 850.0];
        // 280 K, 270 K and 250 K in °C, bottom first.
        let celsius = [6.85, -3.15, -23.15];
        let close = |got: Option<f64>, want: f64| (got.unwrap() - want).abs() < 1e-9;

        let profile = match pressure
            .query_position("POINT(0.5 0.5)", None, Some(&tmp), Some(&request), None)
            .unwrap()
        {
            CoverageResponse::Collection(mut profiles) => profiles.remove(0),
            CoverageResponse::Single(profile) => profile,
        };
        let DomainDescription::VerticalProfile { z, .. } = &profile.domain else {
            panic!("{:?}", profile.domain)
        };
        assert_eq!(z.values, [1000.0, 850.0, 500.0]);
        let values = &profile.ranges["TMP"].values;
        for (got, want) in values.iter().zip(celsius) {
            assert!(close(*got, want), "{values:?}");
        }
        // Without `z` the same order: a listed subset reads like the whole.
        let CoverageResponse::Collection(all) = pressure
            .query_position("POINT(0.5 0.5)", None, Some(&tmp), None, None)
            .unwrap()
        else {
            panic!()
        };
        let DomainDescription::VerticalProfile { z: every, .. } = &all[0].domain else {
            panic!()
        };
        assert_eq!(every.values, z.values);

        let CoverageResponse::Single(area) = pressure
            .query_area("0,0,1,1", None, Some(&tmp), Some(&request), None)
            .unwrap()
        else {
            panic!()
        };
        let DomainDescription::Grid { z: Some(z), .. } = &area.domain else {
            panic!()
        };
        assert_eq!(z.values, [1000.0, 850.0, 500.0]);
        let range = &area.ranges["TMP"];
        assert_eq!(range.axis_names, ["t", "z", "y", "x"]);
        assert_eq!(range.shape, [1, 3, 2, 2]);
        for (level, want) in celsius.into_iter().enumerate() {
            let cells = &range.values[level * 4..(level + 1) * 4];
            assert!(cells.iter().all(|v| close(*v, want)), "{level}: {cells:?}");
        }
    }

    #[test]
    fn family_instances_and_run_selection_follow_only_that_familys_files() {
        let source = TestSource::new();
        for (name, step) in [("pressure0", 0), ("pressure12", 12)] {
            source.write(
                name,
                &[("TMP", "850 mb", message(0, 270.0, [0; 4], 100, 85000))],
                step,
            );
        }
        source.write(
            "surface6",
            &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
            0,
        );
        let index_path = source.dir.join("surface6.idx");
        let index = std::fs::read_to_string(&index_path)
            .unwrap()
            .replace("d=2026040500", "d=2026040506");
        std::fs::write(index_path, index).unwrap();
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        let [single, pressure] = views.as_slice() else {
            panic!()
        };
        let old: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
        let new = old + chrono::Duration::hours(6);
        let valid = old + chrono::Duration::hours(12);
        assert_eq!(single.get_instances()[0].reference_time, new);
        assert_eq!(pressure.get_instances()[0].reference_time, old);
        // The run axis read without valid times is each view's own (#1006).
        for view in [single, pressure] {
            let runs: Vec<_> = view
                .get_instances()
                .iter()
                .map(|r| r.reference_time)
                .collect();
            assert_eq!(view.instance_reference_times(), runs);
            // The newest run, O(1) from the same catalog (#1500).
            assert_eq!(view.latest_reference_time(), runs.last().copied());
        }
        assert_eq!(single.instance_reference_times()[0], new);
        assert_eq!(pressure.get_temporal_extent(), Some((old, valid)));
        assert_eq!(
            pressure.resolve_reference_time(Some(valid), None),
            Some(old)
        );
        assert_eq!(pressure.resolve_time(Some(valid), None), Some(valid));
        assert!(pressure
            .query_position("POINT(0.5 0.5)", None, None, None, Some(new))
            .is_err());
        assert!(single
            .query_position("POINT(0.5 0.5)", None, None, None, Some(old))
            .is_err());
    }

    #[test]
    fn views_follow_poll_updates_and_respect_enabled_families_and_parameters() {
        let source = TestSource::new();
        source.write(
            "surface",
            &[("TMP", "2 m above ground", message(0, 280.0, [0; 4], 103, 2))],
            0,
        );
        let mut config = split_config(&source);
        config.level_types = Some(vec![GribLevelType::Single, GribLevelType::Pressure]);
        config.parameters = Some(vec!["TMP".into()]);
        let engine = GribEngine::new("forecast", &config).unwrap();
        let single = engine.level_collections().remove(0);
        source.write(
            "pressure",
            &[("TMP", "850 mb", message(0, 270.0, [0; 4], 100, 85000))],
            0,
        );
        source.write(
            "model",
            &[("TMP", "1 hybrid level", message(0, 220.0, [0; 4], 105, 1))],
            0,
        );
        source.write(
            "next",
            &[("TMP", "2 m above ground", message(0, 281.0, [0; 4], 103, 2))],
            1,
        );
        engine.scan_once().unwrap();
        assert_eq!(engine.level_collections().len(), 2);
        assert_eq!(
            single.get_available_times().unwrap().len(),
            2,
            "existing views see new data"
        );
        assert_eq!(single.get_vertical_extent(), None);
        let mut config = split_config(&source);
        config.parameters = Some(vec!["unavailable".into()]);
        assert!(GribEngine::new("empty", &config)
            .unwrap()
            .level_collections()
            .is_empty());
    }

    /// The newest run lacks the first level the runs together advertise.
    /// Without `z`, a map draws the parameter's own first level in that run,
    /// and
    /// `resolve_elevation` names that level, so WMS GetFeatureInfo asks the
    /// position query for a level the run has and reads the drawn value
    /// (#1064). The advertised first level would be a 400.
    #[test]
    fn resolve_elevation_is_the_selected_runs_own_first_level() {
        let source = TestSource::new();
        let tmp = |kelvin: f32, hpa: u32| message(0, kelvin, [0; 4], 100, hpa * 100);
        source.write_run(
            "old",
            "2026040500",
            &[
                ("TMP", "850 mb", "anl", tmp(270.0, 850)),
                ("TMP", "500 mb", "anl", tmp(250.0, 500)),
            ],
        );
        source.write_run(
            "new",
            "2026040506",
            &[("TMP", "500 mb", "anl", tmp(240.0, 500))],
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        let [pressure] = views.as_slice() else {
            panic!()
        };
        let levels = pressure
            .raster_info_shared()
            .vertical
            .clone()
            .unwrap()
            .levels;
        assert_eq!(levels, [850.0, 500.0]);

        let old: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
        let new = old + chrono::Duration::hours(6);
        let run = pressure.resolve_parameter_reference_time(Some("TMP"), None, None);
        let time = pressure.resolve_parameter_time(Some("TMP"), None, run);
        assert_eq!((time, run), (Some(new), Some(new)));
        let drawn = pressure
            .get_raster_tile(
                [0.0, 0.0, 1.0, 1.0],
                1,
                1,
                time,
                &OutputCrs::Wgs84,
                Some("TMP"),
                None,
                run,
            )
            .unwrap()
            .values
            .value_at(0)
            .unwrap();
        // 240 K at 500 hPa; map tiles store f32 (#475).
        assert_eq!(drawn as f32, -33.15);
        let level = pressure.resolve_elevation(Some("TMP"), None, time, run);
        assert_eq!(level, Some(500.0));

        let tmp = ["TMP".to_string()];
        let position = |z: f64| {
            pressure.query_position(
                "POINT(0.5 0.5)",
                time.map(|t| (t, t)),
                Some(&tmp),
                Some(std::slice::from_ref(&z)),
                run,
            )
        };
        let Ok(CoverageResponse::Single(series)) = position(500.0) else {
            panic!("expected one series")
        };
        let value = series.ranges["TMP"].values[0].unwrap();
        assert_eq!(value as f32, drawn as f32);
        assert!(matches!(
            position(levels[0]),
            Err(DataServerError::InvalidParameter(_))
        ));

        // The older run has both and draws its own first; a level the run
        // has stays itself.
        assert_eq!(
            pressure.resolve_elevation(Some("TMP"), None, Some(old), Some(old)),
            Some(850.0)
        );
        assert_eq!(
            pressure.resolve_elevation(Some("TMP"), Some(500.0), Some(old), Some(old)),
            Some(500.0)
        );
        // One the run lacks draws the run's own nearest level (#1477): the
        // newest run's only level, though the older run has 850 hPa.
        assert_eq!(
            pressure.resolve_elevation(Some("TMP"), Some(850.0), time, run),
            Some(500.0)
        );
    }

    /// #1477: a parameter draws the nearest of its own levels in the run,
    /// never a level only another parameter has: the run carries `TMP` at
    /// 1000, 850 and 500 hPa and `CLMR` at 1000 and 500 only, so `CLMR` at
    /// 851 hPa draws 1000, where the run's union would pick 850 and find no
    /// message. Without `z`, its own first level.
    #[test]
    fn a_map_draws_the_nearest_of_the_parameters_own_levels() {
        let source = TestSource::new();
        let field = |kelvin: f32, hpa: u32| message(0, kelvin, [0; 4], 100, hpa * 100);
        source.write_run(
            "run",
            "2026040500",
            &[
                ("TMP", "850 mb", "anl", field(270.0, 850)),
                ("TMP", "500 mb", "anl", field(250.0, 500)),
                ("CLMR", "1000 mb", "anl", field(280.0, 1000)),
                ("CLMR", "500 mb", "anl", field(260.0, 500)),
            ],
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        let [pressure] = views.as_slice() else {
            panic!()
        };
        assert_eq!(
            pressure
                .raster_info_shared()
                .vertical
                .as_ref()
                .unwrap()
                .levels,
            [1000.0, 850.0, 500.0]
        );
        let run: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
        let level =
            |parameter, z| pressure.resolve_elevation(Some(parameter), z, Some(run), Some(run));
        let version = |parameter, z: Option<f64>| {
            pressure.content_version_for(Some(parameter), Some(run), Some(run), z)
        };
        let drawn = |parameter, z: Option<f64>| {
            pressure
                .get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    Some(run),
                    &OutputCrs::Wgs84,
                    Some(parameter),
                    z,
                    Some(run),
                )
                .map(|tile| tile.values.value_at(0).unwrap() as f32)
        };
        for (parameter, z, hpa, celsius) in [
            ("TMP", Some(851.0), 850.0, -3.15),
            ("TMP", Some(1000.0), 850.0, -3.15),
            ("TMP", None, 850.0, -3.15),
            ("CLMR", Some(851.0), 1000.0, 6.85),
            ("CLMR", Some(700.0), 500.0, -13.15),
            ("CLMR", None, 1000.0, 6.85),
        ] {
            assert_eq!(level(parameter, z), Some(hpa), "{parameter} {z:?}");
            assert_eq!(drawn(parameter, z).unwrap(), celsius, "{parameter} {z:?}");
            assert_eq!(
                version(parameter, z),
                version(parameter, Some(hpa)),
                "{parameter} {z:?}"
            );
        }
        assert_ne!(version("CLMR", Some(851.0)), pressure.content_version());
    }

    /// #1477: a map `ELEVATION` between levels draws the selected run's own
    /// nearest level, rounded rather than truncated, midway the lower one;
    /// the image is the one that level draws, `resolve_elevation` and
    /// `content_version_for` name it, also for a `z` as sent, and EDR's `z`
    /// stays exact.
    #[test]
    fn a_map_draws_the_selected_runs_nearest_level() {
        let source = TestSource::new();
        let tmp = |kelvin: f32, hpa: u32| message(0, kelvin, [0; 4], 100, hpa * 100);
        source.write_run(
            "old",
            "2026040500",
            &[
                ("TMP", "1000 mb", "anl", tmp(285.0, 1000)),
                ("TMP", "850 mb", "anl", tmp(270.0, 850)),
                ("TMP", "500 mb", "anl", tmp(250.0, 500)),
            ],
        );
        source.write_run(
            "new",
            "2026040506",
            &[
                ("TMP", "1000 mb", "anl", tmp(280.0, 1000)),
                ("TMP", "500 mb", "anl", tmp(240.0, 500)),
            ],
        );
        let engine = GribEngine::new("forecast", &split_config(&source)).unwrap();
        let views = engine.level_collections();
        let [pressure] = views.as_slice() else {
            panic!()
        };
        let old: DateTime<Utc> = "2026-04-05T00:00:00Z".parse().unwrap();
        let new = old + chrono::Duration::hours(6);
        let drawn = |z: Option<f64>, run: DateTime<Utc>| {
            pressure
                .get_raster_tile(
                    [0.0, 0.0, 1.0, 1.0],
                    1,
                    1,
                    Some(run),
                    &OutputCrs::Wgs84,
                    Some("TMP"),
                    z,
                    Some(run),
                )
                .map(|tile| tile.values.value_at(0).unwrap() as f32)
        };
        let level =
            |z: Option<f64>, run| pressure.resolve_elevation(Some("TMP"), z, Some(run), Some(run));
        let version = |z: Option<f64>, run| {
            pressure.content_version_for(Some("TMP"), Some(run), Some(run), z)
        };

        // The older run: 851 is 850 hPa, 924 too, 925 midway the bottom one.
        for (z, hpa, celsius) in [
            (851.0, 850.0, -3.15),
            (924.0, 850.0, -3.15),
            (925.0, 1000.0, 11.85),
            (600.0, 500.0, -23.15),
        ] {
            assert_eq!(drawn(Some(z), old).unwrap(), celsius, "{z}");
            assert_eq!(level(Some(z), old), Some(hpa), "{z}");
            assert_eq!(version(Some(z), old), version(Some(hpa), old), "{z}");
        }
        // The newest run lacks 850 hPa: 851 is its nearest own level, 1000
        // hPa, never the older run's 850 the advertised axis lists.
        assert_eq!(drawn(Some(851.0), new).unwrap(), 6.85);
        assert_eq!(level(Some(851.0), new), Some(1000.0));
        assert_eq!(version(Some(851.0), new), version(Some(1000.0), new));
        assert_ne!(version(Some(851.0), new), version(Some(500.0), new));

        // Maps and Tiles version a frame at the `elevation` as sent: 851
        // hPa versions the message it draws, never the catalog's fallback
        // an exact-match miss gave. A late file adding 850 hPa to the newest
        // run moves it, so a frame cached at 851 cannot outlive its level's
        // message; 1000 hPa's frame keeps its version.
        let catalog = pressure.content_version();
        assert_ne!(version(Some(851.0), new), catalog);
        let (at_851, at_1000) = (version(Some(851.0), new), version(Some(1000.0), new));
        source.write_run(
            "new-late",
            "2026040506",
            &[("TMP", "850 mb", "anl", tmp(265.0, 850))],
        );
        engine.scan_once().unwrap();
        assert_eq!(level(Some(851.0), new), Some(850.0));
        assert_eq!(drawn(Some(851.0), new).unwrap(), -8.15);
        assert_ne!(version(Some(851.0), new), at_851);
        assert_eq!(version(Some(851.0), new), version(Some(850.0), new));
        assert_eq!(version(Some(1000.0), new), at_1000);

        // EDR `z` stays exact: 851 hPa selects no level.
        let tmp = ["TMP".to_string()];
        assert!(matches!(
            pressure.query_position(
                "POINT(0.5 0.5)",
                Some((old, old)),
                Some(&tmp),
                Some(&[851.0]),
                Some(old),
            ),
            Err(DataServerError::InvalidParameter(_))
        ));
    }
}
