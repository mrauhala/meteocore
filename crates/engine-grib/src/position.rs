//! Sample every requested coordinate while each forecast field is resident.

use super::*;
use crate::point_index::PointField;
#[cfg(test)]
use crate::runtime::run_fetches;
use crate::runtime::run_field_jobs;

impl GribEngine {
    pub(crate) fn query_batched_positions(
        &self,
        points: &[String],
        datetime: Option<(DateTime<Utc>, DateTime<Utc>)>,
        parameters: Option<&[String]>,
        z: Option<&[f64]>,
        reference_time: Option<DateTime<Utc>>,
        emit: &mut dyn FnMut(CoverageResponse) -> Result<(), DataServerError>,
    ) -> Result<(), DataServerError> {
        ds_core::deadline::check()?;
        let coords: Arc<Vec<_>> = Arc::new(
            points
                .iter()
                .map(|p| parse_coords(p))
                .collect::<Result<_, _>>()?,
        );
        if coords.is_empty() {
            return Err(DataServerError::InvalidParameter(
                "No positions supplied".into(),
            ));
        }
        let catalog = self.catalog();
        let requested = requested_parameters(&catalog, parameters)?;
        let parameters = requested.as_deref();
        let run = resolve_run(&catalog, reference_time, datetime, &named(parameters))?;
        let levels = self.selected_levels(&catalog, run.reference_time, z)?;
        let keys = catalog
            .parameter_keys(&run.reference_time)
            .cloned()
            .unwrap_or_default();
        let steps: Vec<_> = run
            .steps
            .iter()
            .filter_map(|(&step, file)| {
                let time = step.valid_time(run.reference_time);
                datetime
                    .is_none_or(|(start, end)| time >= start && time <= end)
                    .then_some((time, file))
            })
            .collect();
        let params = self.position_parameters(parameters, &steps, &keys)?;
        // Reject the complete batch before allocating samples or fetching any
        // field. The API also enforces the budget for other engines via emit.
        ds_core::feature::check_area_budget(steps.len(), levels.len(), coords.len(), params.len())?;
        self.require_position(&coords)?;
        let level_keys: Vec<_> = levels
            .iter()
            .map(|&z| Arc::new(Self::keys_at_level(&keys, z)))
            .collect();
        let worker = Arc::new(Self {
            collection_id: self.collection_id.clone(),
            family: self.family,
            source: self.source.clone(),
        });
        let mut values: Vec<HashMap<String, Vec<Option<f64>>>> = vec![HashMap::new(); coords.len()];
        let samples =
            worker.sample_parameters(run.reference_time, &params, &steps, &level_keys, &coords)?;
        for (name, samples) in params.iter().zip(samples) {
            for (point, samples) in values.iter_mut().zip(samples) {
                point.insert(name.clone(), samples);
            }
        }
        // A geometry unknown before the fields were read is known now.
        self.require_position(&coords)?;
        let descriptions: HashMap<_, _> = self
            .position_descriptions(&params, &keys)
            .into_iter()
            .collect();
        let vertical = self.vertical_kind().map(|kind| VerticalCoord {
            kind,
            values: levels.iter().flatten().copied().collect(),
        });
        for (&(lon, lat), values) in coords.iter().zip(values) {
            ds_core::deadline::check()?;
            let response = if levels.len() == 1 {
                CoverageResponse::Single(QueryResult {
                    domain: DomainDescription::PointSeries {
                        x: lon,
                        y: lat,
                        t: steps.iter().map(|(t, _)| *t).collect(),
                        z: vertical.clone(),
                    },
                    parameters: descriptions.clone(),
                    ranges: values
                        .into_iter()
                        .map(|(name, values)| {
                            (
                                name,
                                NdArray {
                                    shape: vec![steps.len()],
                                    axis_names: vec!["t".into()],
                                    values,
                                    precision: VALUE_PRECISION,
                                },
                            )
                        })
                        .collect(),
                })
            } else {
                let nz = levels.len();
                CoverageResponse::Collection(
                    steps
                        .iter()
                        .enumerate()
                        .map(|(i, (time, _))| QueryResult {
                            domain: DomainDescription::VerticalProfile {
                                x: lon,
                                y: lat,
                                t: Some(*time),
                                z: vertical.clone().expect("vertical collection"),
                            },
                            parameters: descriptions.clone(),
                            ranges: values
                                .iter()
                                .map(|(name, values)| {
                                    (
                                        name.clone(),
                                        NdArray {
                                            shape: vec![nz],
                                            axis_names: vec!["z".into()],
                                            values: values[i * nz..(i + 1) * nz].to_vec(),
                                            precision: VALUE_PRECISION,
                                        },
                                    )
                                })
                                .collect(),
                        })
                        .collect(),
                )
            };
            emit(response)?;
        }
        Ok(())
    }

    /// The 404 of a position query whose points all lie off the grid
    /// (#809). A MULTIPOINT with one on it answers null for the others.
    fn require_position(&self, coords: &[(f64, f64)]) -> Result<(), DataServerError> {
        let info = self.raster_info_shared();
        ds_core::footprint::require_any(
            coords
                .iter()
                .map(|&(lon, lat)| Self::in_area(&info, lon, lat)),
            "position",
        )
    }

    /// Whether the collection's grid answers a value at `(lon, lat)`: its
    /// nodes' box, and as [`crate::cache::Lattice::bilinear`] samples it the
    /// cell past its last column and row. Before a header states the
    /// geometry every point counts as inside.
    pub(crate) fn in_area(info: &RasterInfo, lon: f64, lat: f64) -> bool {
        let (Some([west, south, east, north]), Some([nx, ny])) =
            (info.spatial_extent, info.grid_size)
        else {
            return true;
        };
        let (lon_span, lat_span) = ds_core::geo::crs84_bbox_spans([west, south, east, north]);
        // A single column or row states no spacing.
        if nx == 0 || ny == 0 {
            return true;
        }
        const ROUNDING_DEG: f64 = 1e-6;
        let reach = lon_span * (1.0 + 1.0 / f64::from(nx)) + ROUNDING_DEG;
        let offset = (lon - west + ROUNDING_DEG).rem_euclid(360.0);
        let floor = south - lat_span / f64::from(ny) - ROUNDING_DEG;
        offset <= reach + ROUNDING_DEG && (floor..=north + ROUNDING_DEG).contains(&lat)
    }

    /// The parameters a query without `parameter-name` returns: every
    /// parameter of a pressure/model view, else the products of `files`
    /// (near-surface ones only in the legacy layout), in index order. One
    /// rule for position, trajectory, area/radius and cube (#966).
    pub(crate) fn default_parameters<'a>(
        &self,
        files: impl IntoIterator<Item = &'a StepFile>,
        keys: &ParameterKeys,
    ) -> Vec<String> {
        if self.vertical_kind().is_some() {
            return keys.keys().cloned().collect();
        }
        let mut seen = HashSet::new();
        files
            .into_iter()
            .flat_map(|file| &file.messages)
            .filter(|m| self.family == Some(GribLevelType::Single) || m.is_near_surface())
            .filter(|m| seen.insert(m.param.clone()))
            .map(|m| m.param.clone())
            .collect()
    }

    /// The parameters a point-sampling query (position, trajectory) returns:
    /// the requested ones, already matched against every advertised
    /// parameter in the catalog's spelling ([`requested_parameters`], so an
    /// unknown name is a 400 on every layout, #1493) and checked against
    /// the run on level views, else [`Self::default_parameters`] of the
    /// selected steps. `steps` empty is a 404, no parameter on a vertical
    /// view a 400.
    pub(crate) fn position_parameters(
        &self,
        parameters: Option<&[String]>,
        steps: &[(DateTime<Utc>, &StepFile)],
        keys: &ParameterKeys,
    ) -> Result<Vec<String>, DataServerError> {
        let params: Vec<String> = match parameters {
            Some(params) => params.to_vec(),
            None => self.default_parameters(steps.iter().map(|(_, file)| *file), keys),
        };
        if self.family.is_some() {
            self.validate_parameters(keys, &params)?;
        }
        // A pinned run without a step in the `datetime` window: the 404 of
        // an unpinned one (`resolve_run`), which a datetime list skips.
        if steps.is_empty() {
            return Err(DataServerError::LocationNotFound(
                "No forecast step matches the requested datetime".into(),
            ));
        }
        if params.is_empty() && self.vertical_kind().is_some() {
            return Err(DataServerError::InvalidParameter(
                "No forecast data matches the query".into(),
            ));
        }
        Ok(params)
    }

    /// Label and display unit of each parameter, in `params` order.
    pub(crate) fn position_descriptions(
        &self,
        params: &[String],
        keys: &ParameterKeys,
    ) -> Vec<(String, ParameterDescription)> {
        params
            .iter()
            .map(|name| {
                let meta = self.param_metadata_for(keys, name);
                (
                    name.clone(),
                    ParameterDescription {
                        label: meta.label(),
                        unit: meta.display.display_unit.into(),
                        observed_property: name.clone(),
                        standard_name: None,
                    },
                )
            })
            .collect()
    }

    /// `samples[parameter][point][step × level]`. Results are small point
    /// samples, not retained global grids. Completion order cannot reorder
    /// the time/level axes, and cache size does not affect reuse across
    /// coordinates within this request. Every parameter's fields go through
    /// one scheduler run, under one [`FieldPlan`] for the whole query
    /// (#1297): its concurrency, whether the decoded-grid cache can hold all
    /// of them, and whether the compressed-message cache can (#1301).
    fn sample_parameters(
        self: &Arc<Self>,
        run: DateTime<Utc>,
        params: &[String],
        steps: &[(DateTime<Utc>, &StepFile)],
        level_keys: &[Arc<ParameterKeys>],
        coords: &Arc<Vec<(f64, f64)>>,
    ) -> Result<Vec<Vec<Vec<Option<f64>>>>, DataServerError> {
        let mut samples =
            vec![vec![vec![None; steps.len() * level_keys.len()]; coords.len()]; params.len()];
        let fields: Vec<_> = params
            .iter()
            .enumerate()
            .flat_map(|(param, name)| {
                steps
                    .iter()
                    .flat_map(|(_, file)| level_keys.iter().map(move |keys| (*file, keys)))
                    .enumerate()
                    .filter_map(move |(index, (file, keys))| {
                        let entry = keys
                            .get(name)
                            .and_then(|key| file.messages.iter().find(|m| key.matches(m)))?;
                        Some((
                            param,
                            index,
                            file.message_url(entry).to_owned(),
                            entry.clone(),
                            keys.clone(),
                        ))
                    })
            })
            .collect();
        // A new run's steps of the parameter levels position queries read
        // are pre-warmed (#1335); a derived wind reads its components here.
        if let Some(prewarm) = &self.source.prewarm {
            let read: HashSet<_> = fields
                .iter()
                .map(|(param, index, ..)| (*param, index % level_keys.len()))
                .collect();
            prewarm.reads.note(
                read.into_iter()
                    .filter_map(|(param, level)| level_keys[level].get(&params[param])),
            );
        }
        // What the messages weigh in the compressed-message cache; a tail
        // record of unknown length is fetched whole and not counted.
        let message_bytes = fields
            .iter()
            .filter_map(|field| field.3.length)
            .fold(0, u64::saturating_add);
        let plan = self.field_plan(fields.len(), Some(message_bytes));
        let engine = self.clone();
        let coords = coords.clone();
        let names: Arc<[String]> = params.into();
        run_field_jobs(
            plan.concurrency,
            fields.into_iter(),
            move |(param, index, url, entry, keys)| {
                // Missing/unreadable fields stay null in position series. Deadlines
                // and worker failures are fatal and are handled by the scheduler,
                // and so is a store that kept refusing the read (#1355).
                // CCSDS fields read only the blocks the points need (#1300),
                // and fetch only their bytes when not cached whole (#1301).
                let field = PointField {
                    url: &url,
                    entry: &entry,
                    run,
                    coords: &coords,
                    plan,
                };
                let values = engine.position_samples(&field).map(|samples| {
                    let meta = engine.param_metadata_for(&keys, &names[param]);
                    samples
                        .into_iter()
                        .map(|v| v.map(|v| meta.display.convert(v)))
                        .collect::<Vec<_>>()
                });
                Ok((param, index, values))
            },
            |(param, index, values)| {
                match values {
                    Ok(values) => {
                        for (point, value) in samples[param].iter_mut().zip(values) {
                            point[index] = value;
                        }
                    }
                    // A throttled store is no unreadable field: the query
                    // fails with it, each API's 503 with `Retry-After`,
                    // rather than answer nulls a client would take as data.
                    Err(error @ DataServerError::Unavailable(_)) => return Err(error),
                    Err(error) => {
                        tracing::debug!(parameter = %params[param], error = %error, "GRIB position field unavailable")
                    }
                }
                Ok(())
            },
        )?;
        Ok(samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{message, TestSource};
    use ds_storage::object_store::throttle::{ThrottleConfig, ThrottledStore};
    use ds_storage::object_store::ObjectStoreExt;

    fn source_with_steps(count: u32, level: &str, surface: u8, encoded_level: u32) -> TestSource {
        let source = TestSource::new();
        for step in 0..count {
            source.write(
                &format!("f{step:03}"),
                &[
                    (
                        "TMP",
                        level,
                        message(0, 280.0 + step as f32, [0, 2, 4, 6], surface, encoded_level),
                    ),
                    // Give TMP an explicit length, as RH has in real GFS indexes.
                    ("TAIL", "surface", message(0, 200.0, [0; 4], 1, 0)),
                ],
                step,
            );
        }
        source
    }

    fn config(source: &TestSource, family: Option<GribLevelType>) -> GribConfig {
        let mut config = source.config();
        config.grid_cache_mb = Some(ds_core::config::CacheSize::Mib(0)); // prove reuse without relying on cache residency
        config.parameters = Some(vec!["TMP".into()]);
        config.level_types = family.map(|f| vec![f]);
        config
    }

    fn collect(engine: &GribEngine, points: &[String], z: Option<&[f64]>) -> Vec<CoverageResponse> {
        let mut output = Vec::new();
        engine
            .query_positions(points, None, None, z, None, &mut |response| {
                output.push(response);
                Ok(())
            })
            .unwrap();
        output
    }

    /// #809 on a grid of nodes over lon 0..1, lat 0..1: sampled to one cell
    /// past its last column and row, as the maps draw it, and a 404 beyond.
    #[test]
    fn a_position_off_the_grid_is_not_found_and_reads_nothing() {
        let source = source_with_steps(1, "2 m above ground", 103, 2);
        let engine = GribEngine::new("off-grid", &config(&source, None)).unwrap();
        let value = |lon: f64, lat: f64| {
            let point = format!("POINT({lon} {lat})");
            match engine.query_position(&point, None, None, None, None) {
                Ok(CoverageResponse::Single(q)) => Some(q.ranges["TMP"].values[0]),
                Err(DataServerError::LocationNotFound(_)) => None,
                other => panic!("{point}: {other:?}"),
            }
        };
        assert!(value(0.5, 0.5).unwrap().is_some());
        assert!(value(0.0, 1.0).unwrap().is_some(), "a corner node");
        let before = engine.storage_bytes_read();
        for (lon, lat) in [(-0.01, 0.5), (0.5, 1.01), (50.0, 0.5), (0.5, -60.0)] {
            assert_eq!(value(lon, lat), None, "({lon}, {lat})");
        }
        assert_eq!(engine.storage_bytes_read(), before, "nothing read");
        // On the grid is where the sampler has a value, and only there.
        for i in -30..60 {
            if i == 40 || i == -20 {
                continue; // the far edge itself
            }
            let at = f64::from(i) / 20.0;
            assert_ne!(value(at, 0.5), Some(None), "lon {at}");
            assert_ne!(value(0.5, at), Some(None), "lat {at}");
        }

        let points = |points: &[&str]| -> Vec<String> {
            points.iter().map(|p| format!("POINT({p})")).collect()
        };
        let mixed = collect(&engine, &points(&["50 0.5", "0.5 0.5"]), None);
        let nulls: Vec<bool> = mixed
            .iter()
            .map(|r| match r {
                CoverageResponse::Single(q) => q.ranges["TMP"].values[0].is_none(),
                CoverageResponse::Collection(_) => panic!("one series per point"),
            })
            .collect();
        assert_eq!(nulls, [true, false]);
        let off = points(&["50 0.5", "60 0.5"]);
        assert!(matches!(
            engine.query_positions(&off, None, None, None, None, &mut |_| Ok(())),
            Err(DataServerError::LocationNotFound(_))
        ));

        let area = |coords: &str| engine.query_area(coords, None, None, None, None);
        assert!(area("-5,-5,0.5,0.5").is_ok(), "partly on the grid");
        assert!(matches!(
            area("50,0,51,1"),
            Err(DataServerError::LocationNotFound(_))
        ));
    }

    fn throttle(engine: &mut GribEngine, delay: Duration) {
        let source = Arc::get_mut(&mut engine.source).unwrap();
        // ThrottledStore supports streamed payloads, not filesystem payloads.
        // Copy the fixture to memory before measuring simulated network I/O.
        let memory = ds_storage::object_store::memory::InMemory::new();
        let catalog = source.catalog.load_full();
        run_fetches(async {
            for file in catalog.runs.values().flat_map(|run| run.steps.values()) {
                let path = ds_storage::object_store::path::Path::from(file.grib_url.as_str());
                let bytes = source
                    .store
                    .inner()
                    .get(&path)
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap();
                memory.put(&path, bytes.into()).await.unwrap();
            }
        });
        source.store = ds_storage::DataStore::new(Arc::new(ThrottledStore::new(
            memory,
            ThrottleConfig {
                wait_get_per_call: delay,
                ..Default::default()
            },
        )));
    }

    #[test]
    fn one_read_per_field_serves_all_points_with_cache_disabled() {
        let coords = [(0.1, 0.2), (0.9, 0.8), (0.5, 0.5)];
        let points: Vec<_> = coords
            .iter()
            .map(|(x, y)| format!("POINT({x} {y})"))
            .collect();
        for (family, level, surface, encoded, z) in [
            (None, "2 m above ground", 103, 2, None),
            (
                Some(GribLevelType::Single),
                "2 m above ground",
                103,
                2,
                None,
            ),
            (
                Some(GribLevelType::Pressure),
                "850 mb",
                100,
                85000,
                Some(850.0),
            ),
            (
                Some(GribLevelType::Model),
                "137 hybrid level",
                105,
                137,
                Some(137.0),
            ),
        ] {
            let source = source_with_steps(12, level, surface, encoded);
            let owner = GribEngine::new("batch", &config(&source, family)).unwrap();
            let views = owner.level_collections();
            let engine = views.first().unwrap_or(&owner);
            let before = engine.storage_bytes_read();
            let output = collect(engine, &points, z.as_ref().map(std::slice::from_ref));
            let message_bytes = message(0, 280.0, [0, 2, 4, 6], surface, encoded).len() as u64;
            assert_eq!(engine.storage_bytes_read() - before, 12 * message_bytes);
            assert_eq!(output.len(), coords.len());
            for (response, &(lon, lat)) in output.iter().zip(&coords) {
                let CoverageResponse::Single(result) = response else {
                    panic!("expected series")
                };
                let DomainDescription::PointSeries {
                    x,
                    y,
                    t,
                    z: vertical,
                } = &result.domain
                else {
                    panic!()
                };
                assert_eq!((*x, *y), (lon, lat));
                assert_eq!(t.len(), 12);
                assert!(t.windows(2).all(|p| p[0] < p[1]));
                assert_eq!(vertical.as_ref().map(|v| v.values[0]), z);
                let range = &result.ranges["TMP"];
                assert_eq!(range.shape, [12]);
                assert_eq!(range.axis_names, ["t"]);
                for (step, value) in range.values.iter().enumerate() {
                    let expected = 6.85 + step as f64 + 2.0 * lon + 4.0 * (1.0 - lat);
                    assert!((value.unwrap() - expected).abs() < 1e-9);
                }
                assert_eq!(result.parameters["TMP"].unit, "°C");
            }
        }
    }

    #[test]
    fn batch_profiles_preserve_point_time_level_order_and_missing_values() {
        let source = TestSource::new();
        source.write(
            "f000",
            &[
                ("TMP", "850 mb", message(0, 280.0, [0, 2, 4, 6], 100, 85000)),
                ("TMP", "500 mb", message(0, 250.0, [0, 2, 4, 6], 100, 50000)),
            ],
            0,
        );
        source.write(
            "f001",
            &[("TMP", "850 mb", message(0, 281.0, [0, 2, 4, 6], 100, 85000))],
            1,
        );
        let owner =
            GribEngine::new("profiles", &config(&source, Some(GribLevelType::Pressure))).unwrap();
        let views = owner.level_collections();
        let points = ["POINT(0 1)".into(), "POINT(1 0)".into()];
        let output = collect(&views[0], &points, Some(&[500.0, 850.0]));
        for (point, response) in output.iter().enumerate() {
            let CoverageResponse::Collection(profiles) = response else {
                panic!()
            };
            assert_eq!(profiles.len(), 2);
            for (step, profile) in profiles.iter().enumerate() {
                let DomainDescription::VerticalProfile { x, y, z, .. } = &profile.domain else {
                    panic!()
                };
                assert_eq!((*x, *y), (point as f64, 1.0 - point as f64));
                // Bottom first, whatever the list's order (#1434).
                assert_eq!(z.values, [850.0, 500.0]);
                let range = &profile.ranges["TMP"];
                assert_eq!(range.shape, [2]);
                assert_eq!(range.axis_names, ["z"]);
                let offset = point as f64 * 6.0;
                assert!((range.values[0].unwrap() - (6.85 + step as f64 + offset)).abs() < 1e-9);
                if step == 0 {
                    assert!((range.values[1].unwrap() - (-23.15 + offset)).abs() < 1e-9);
                } else {
                    assert_eq!(range.values[1], None);
                }
            }
        }
    }

    #[test]
    fn invalid_or_oversized_batches_do_no_field_reads() {
        let source = source_with_steps(2, "850 mb", 100, 85000);
        let owner =
            GribEngine::new("limits", &config(&source, Some(GribLevelType::Pressure))).unwrap();
        let views = owner.level_collections();
        let engine = &views[0];
        let before = engine.storage_bytes_read();
        let mut emit = |_| -> Result<(), DataServerError> { panic!("invalid batch emitted data") };
        assert!(matches!(
            engine.query_positions(
                &["POINT(0 0)".into(), "POINT(NaN 0)".into()],
                None,
                None,
                None,
                None,
                &mut emit,
            ),
            Err(DataServerError::InvalidParameter(_))
        ));
        // 2 steps × 1 level × 500 001 points × 1 parameter: a name repeated
        // counts once (#1493), so the points make the batch too large.
        assert!(matches!(
            engine.query_positions(
                &vec!["POINT(0 0)".into(); 500_001],
                None,
                Some(&["TMP".into()]),
                None,
                None,
                &mut emit,
            ),
            Err(DataServerError::QueryTooLarge(_))
        ));
        assert_eq!(engine.storage_bytes_read(), before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parallel_reads_obey_deadline_and_drain_before_return() {
        let source = source_with_steps(12, "2 m above ground", 103, 2);
        let mut engine = GribEngine::new("deadline", &config(&source, None)).unwrap();
        throttle(&mut engine, Duration::from_secs(30));
        let before = engine.storage_bytes_read();
        let _deadline = ds_core::deadline::enter(Some(Instant::now() + Duration::from_millis(100)));
        let result = engine.query_position("POINT(0 0)", None, None, None, None);
        assert!(
            matches!(result, Err(DataServerError::DeadlineExceeded)),
            "{result:?}"
        );
        assert_eq!(engine.storage_bytes_read(), before);
        assert_eq!(
            Arc::strong_count(&engine.source),
            1,
            "no detached workers after deadline"
        );
    }

    #[test]
    #[ignore = "manual latency replay; prints measurements rather than asserting wall-clock thresholds"]
    fn position_latency_replay() {
        let source = source_with_steps(120, "850 mb", 100, 85000);
        let mut owner =
            GribEngine::new("replay", &config(&source, Some(GribLevelType::Pressure))).unwrap();
        throttle(&mut owner, Duration::from_millis(150));
        let views = owner.level_collections();
        let engine = &views[0];
        let points: [String; 3] = [
            "POINT(0.1 0.2)".into(),
            "POINT(0.9 0.8)".into(),
            "POINT(0.5 0.5)".into(),
        ];
        let catalog = engine.catalog();
        let run = catalog.latest_run().unwrap();
        let keys = GribEngine::keys_at_level(
            catalog.parameter_keys(&run.reference_time).unwrap(),
            Some(850.0),
        );
        for n in [1, 3] {
            let before = engine.storage_bytes_read();
            let start = Instant::now();
            let serial: Vec<Vec<_>> = run_fetches(async {
                points[..n]
                    .iter()
                    .map(|point| {
                        let (lon, lat) = parse_coords(point).unwrap();
                        run.steps
                            .values()
                            .map(|file| {
                                let grid = engine.fetch_grid(file, "TMP", &keys).unwrap();
                                grid.bilinear_value(lon, lat).map(|v| {
                                    engine.param_metadata_for(&keys, "TMP").display.convert(v)
                                })
                            })
                            .collect()
                    })
                    .collect()
            });
            let serial_ms = start.elapsed().as_millis();
            let serial_bytes = engine.storage_bytes_read() - before;
            let before = engine.storage_bytes_read();
            let start = Instant::now();
            let output = collect(engine, &points[..n], Some(&[850.0]));
            let batch_ms = start.elapsed().as_millis();
            for (response, expected) in output.iter().zip(serial) {
                let CoverageResponse::Single(series) = response else {
                    panic!()
                };
                assert_eq!(series.ranges["TMP"].values, expected);
            }
            eprintln!("points={n} steps=120 serial_ms={serial_ms} batch_ms={batch_ms} serial_bytes={serial_bytes} batch_bytes={}", engine.storage_bytes_read() - before);
        }
    }
}
