//! What a snapshot holds, how large it is, and which ones are refused. The
//! restarts themselves are in `opendap/tests/restart.rs` and
//! `remote/tests/restart.rs`.

use std::sync::Mutex;

use ds_core::geo::Crs;
use ds_core::resample::SourceGrid;

use super::*;

/// What the server's `state_dir` holds, in memory.
#[derive(Debug, Default)]
pub(crate) struct MemoryState(Mutex<HashMap<String, Vec<u8>>>);

impl StateStore for MemoryState {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StateError> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn save(&self, key: &str, bytes: &[u8]) -> Result<(), StateError> {
        self.0.lock().unwrap().insert(key.into(), bytes.to_vec());
        Ok(())
    }
    fn describe(&self, key: &str) -> String {
        format!("memory:{key}")
    }
}

impl MemoryState {
    /// The snapshot of `collection`, inflated.
    pub(crate) fn json(&self, collection: &str) -> Option<serde_json::Value> {
        let bytes = self.load(&collection_key(collection, KIND)).unwrap()?;
        Some(serde_json::from_reader(GzDecoder::new(&bytes[..])).unwrap())
    }

    /// Replace the snapshot of `collection`.
    pub(crate) fn put(&self, collection: &str, json: &serde_json::Value) {
        let key = collection_key(collection, KIND);
        self.save(&key, &gzip(json.to_string().as_bytes())).unwrap();
    }
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut out = GzEncoder::new(Vec::new(), Compression::fast());
    out.write_all(bytes).unwrap();
    out.finish().unwrap()
}

const VARIABLES: [&str; 8] = [
    "air_temperature_2m",
    "relative_humidity_2m",
    "x_wind_10m",
    "y_wind_10m",
    "wind_speed_of_gust",
    "air_pressure_at_sea_level",
    "precipitation_amount_acc",
    "cloud_area_fraction",
];

fn source() -> SourceRepr {
    SourceRepr {
        data_path: Some("https://example.com/dodsC/meps/".into()),
        opendap: false,
        catalog_url: None,
        prefix_pattern: Some("%Y/%m/%d/{run}/".into()),
        filename_template: Some("meps_sfc_{lead}_%Y%m%dT{run}Z.nc".into()),
        variables: None,
        member: 0,
    }
}

/// A catalog of `runs` runs of 67 hourly leads, a file each, of eight
/// variables on MEPS's grid: what the MEPS surface collection holds.
fn meps(runs: i64) -> Catalog {
    let transform = GeoTransform {
        origin_x: -1_061_334.0,
        origin_y: 1_338_732.1,
        pixel_width: 2500.0,
        pixel_height: 2500.0,
        width: 949,
        height: 1069,
        crs: Crs::Wgs84,
    };
    let variables = VARIABLES
        .iter()
        .map(|name| Variable {
            name: (*name).into(),
            title: format!("{name} title"),
            units: "K".into(),
            standard_name: Some((*name).into()),
            levels: vec![Level {
                value: 2.0,
                units: "m".into(),
            }],
            pressure: None,
        })
        .collect();
    let grid = FileGrid::Regular {
        transform,
        flipped: true,
    };
    let layout = Arc::new(Layout::new(variables, grid, true));
    let first: DateTime<Utc> = "2026-10-15T06:00:00Z".parse().unwrap();
    let mut catalog = Catalog::empty(1);
    for run in 0..runs {
        let reference = first + chrono::Duration::hours(3 * run);
        let mut steps = BTreeMap::new();
        for lead in 0..67 {
            let key = format!(
                "thredds/fileServer/meps25epsarchive/{}/member_00/meps_sfc_{lead:02}_{}Z.nc",
                reference.format("%Y/%m/%d/%H"),
                reference.format("%Y%m%dT%H")
            );
            let version = ObjectVersion {
                size: 167_786_505 + (lead * 7919 + run * 104_729) as u64,
                last_modified: Some(reference + chrono::Duration::seconds(4000 + lead * 37)),
                e_tag: None,
            };
            let time = reference + chrono::Duration::hours(lead);
            let id = next_file_id();
            let file = Arc::new(OpenFile {
                id,
                path: key.into(),
                identity: version,
                reader: crate::ingest::open(&std::path::PathBuf::from(format!(
                    "{}/../../testdata/netcdf-remote/meps_sfc_00_20261015T06Z.nc",
                    env!("CARGO_MANIFEST_DIR")
                )))
                .unwrap(),
                run: Some(reference),
                times: vec![time],
                reads: layout
                    .variables
                    .iter()
                    .map(|variable| FieldRead {
                        name: variable.name.clone(),
                        dims: vec![
                            Dim::Time,
                            Dim::Index(0),
                            Dim::Index(0),
                            Dim::Whole(1069),
                            Dim::Whole(949),
                        ],
                        stored: Stored::Float,
                        unsigned: false,
                        packing: Packing {
                            scale: 1.0,
                            offset: 0.0,
                            fill: vec![f64::from(9.969_21e36_f32), f64::NAN],
                        },
                        chunk_bytes: 4_057_924,
                        field_bytes: 4_057_924,
                        levels: Vec::new(),
                    })
                    .collect(),
                heap_bytes: 0,
            });
            steps.insert(time, crate::catalog::Step { file, index: 0 });
        }
        catalog.runs.insert(
            Some(reference),
            crate::catalog::Run {
                reference_time: Some(reference),
                steps,
            },
        );
    }
    catalog.layout = Some(layout);
    catalog
}

fn encoded(catalog: &Catalog) -> Vec<u8> {
    encode("meps", &source(), catalog, &HashMap::new(), Utc::now())
        .unwrap()
        .unwrap()
        .0
}

/// A run of 67 leads is a few kilobytes, whatever its files hold: the
/// eight variables' reads are written once.
#[test]
fn a_meps_run_is_a_few_kilobytes() {
    for (runs, limit) in [(1, 8 * 1024), (4, 20 * 1024)] {
        let bytes = encoded(&meps(runs));
        println!("{runs} run(s) of 67 leads: {} bytes", bytes.len());
        assert!(bytes.len() < limit, "{} bytes", bytes.len());
        let decoded = decode(&bytes, "meps", &source()).unwrap();
        assert_eq!(decoded.files.len() as i64, runs * 67);
        assert_eq!(decoded.reads.len(), 1);
    }
}

/// The grid and the reads come back to the bit: a file opened after the
/// restart is compared with the grid by `==`.
#[test]
fn the_grid_and_reads_come_back_exactly() {
    let mut catalog = meps(1);
    // Numbers without a short decimal form, as projections have.
    let crs = Crs::LambertConformalConic {
        lat1: 63.3_f64.to_radians(),
        lat2: 63.3_f64.to_radians(),
        lat0: 63.3_f64.to_radians(),
        lon0: 15.0_f64.to_radians(),
        false_e: 0.1 + 0.2,
        false_n: 1.0 / 3.0,
        radius: Some(6_371_000.0),
    };
    let old = catalog.layout.clone().unwrap();
    let mut transform = old.grid.transform().unwrap().clone();
    transform.crs = crs.clone();
    transform.origin_x = -1_061_334.000_123_456_7;
    let grid = FileGrid::Regular {
        transform: transform.clone(),
        flipped: true,
    };
    catalog.layout = Some(Arc::new(Layout::new(old.variables.clone(), grid, true)));
    let decoded = decode(&encoded(&catalog), "meps", &source()).unwrap();
    let back = decoded.grid.transform().unwrap();
    assert_eq!(back.crs, crs);
    assert_eq!(back.origin_x.to_bits(), transform.origin_x.to_bits());
    assert!(decoded.grid.flipped());
    assert_eq!(decoded.variables, old.variables);
    let read = decoded.reads[0][0].read(&old.variables[0].name);
    assert_eq!(read.stored, Stored::Float);
    assert_eq!(read.packing.fill[0], f64::from(9.969_21e36_f32));
    assert!(read.packing.fill[1].is_nan());
    // The sampler builds over it.
    let _ = SourceGrid::new(back.clone());
}

/// A snapshot of another collection, format, version or source, or one
/// that contradicts itself, is refused whole.
#[test]
fn a_snapshot_that_does_not_fit_is_refused() {
    let state = MemoryState::default();
    state
        .save(&collection_key("meps", KIND), &encoded(&meps(1)))
        .unwrap();
    let good = state.json("meps").unwrap();
    let refused = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut json = good.clone();
        change(&mut json);
        decode(&gzip(json.to_string().as_bytes()), "meps", &source())
            .err()
            .expect("refused")
    };
    assert!(refused(&|j| j["format"] = "x".into()).contains("unknown format"));
    assert!(refused(&|j| j["version"] = (VERSION + 1).into()).contains("snapshot version"));
    // Another version is named even when its body no longer parses.
    let other = refused(&|j| {
        j["version"] = 99.into();
        j["files"] = "moved".into();
    });
    assert!(other.contains("snapshot version 99"), "{other}");
    assert!(refused(&|j| j["collection"] = "y".into()).contains("collection 'y'"));
    assert!(refused(&|j| j["source"]["member"] = 1.into()).contains("other source settings"));
    assert!(refused(&|j| j["transform"]["width"] = 10.into()).contains("does not fit"));
    assert!(refused(&|j| j["files"][0]["reads"] = 7.into()).contains("without reads"));
    assert!(refused(&|j| j["files"][0]["times"] = serde_json::json!([])).contains("times"));
    assert!(refused(&|j| j["files"][1] = j["files"][0].clone()).contains("listed twice"));

    let bytes = encoded(&meps(1));
    assert!(decode(b"plain", "meps", &source()).is_err());
    assert!(decode(&bytes[..bytes.len() / 2], "meps", &source()).is_err());
    assert!(decode(&bytes, "meps", &source()).is_ok());
}

/// The source a snapshot names prints no credentials of its URLs (#1609),
/// while the snapshot keeps them as configured.
#[test]
fn a_snapshots_source_prints_no_url_secrets() {
    let url = "https://u:s3cret@h.example/a?sig=s3cret";
    let source = SourceRepr {
        data_path: Some(url.into()),
        catalog_url: Some(url.into()),
        ..source()
    };
    let shown = format!("{source:?}");
    assert!(shown.contains("https://h.example/a"), "{shown}");
    assert!(!shown.contains("s3cret"), "{shown}");
    let written = serde_json::to_value(&source).unwrap();
    assert_eq!(written["data_path"], url);
    assert_eq!(written["catalog_url"], url);
}
