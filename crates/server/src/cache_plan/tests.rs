use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use axum::http::StatusCode;
use ds_core::config::{ServerConfig, DEFAULT_METATILE_CACHE_MB};

use super::*;
use crate::memory_caches::{CacheSettings, RenderCacheSizes, Sized};

fn testdata(path: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(path)
}

/// A config of one collection of every engine type with a cache or budget
/// of its own that loads from committed fixtures, written to `dir`: a local
/// GeoTIFF radar, two GRIB sources (one with `grid_cache_mb = 512` and
/// `message_cache_mb = 1024`), Zarr,
/// NetCDF (an empty directory), a PVOL with 3D Tiles, an ODIM composite,
/// a satellite collection and a station grid over the CSV stations.
fn every_engine_config(dir: &Path) -> std::path::PathBuf {
    let pvol = dir.join("pvol");
    std::fs::create_dir(&pvol).unwrap();
    std::fs::copy(testdata("pvol-cold-batch.h5"), pvol.join("pvol.h5")).unwrap();
    let comp = dir.join("comp");
    std::fs::create_dir(&comp).unwrap();
    std::fs::copy(
        testdata("odim-dmi-fixture.h5"),
        comp.join("dk.com.202601201125.500_max.h5"),
    )
    .unwrap();
    let goes = dir.join("goes");
    let hour = goes.join("ABI-L2/2026/268/19");
    std::fs::create_dir_all(&hour).unwrap();
    let c13 = "OR_ABI-L2-CMIPF-M6C13_G19_s20262681900199_e20262681909519_c20262681909592.nc";
    std::fs::copy(testdata("goes19-abi").join(c13), hour.join(c13)).unwrap();
    let netcdf = dir.join("netcdf");
    std::fs::create_dir(&netcdf).unwrap();
    let path = |p: &Path| p.to_str().unwrap().to_string();
    let config = format!(
        r#"
[server]
host = "127.0.0.1"
port = 8000

[[collections]]
id = "radar"
title = "Radar"
description = "test"
engine_type = "geotiff"
data_path = {radar:?}
apis = ["wms", "maps", "tiles", "edr"]
[collections.geotiff]
filename_template = "radar_%Y%m%dT%H%MZ.tif"
parameter = "reflectivity"
unit = "dBZ"

[[collections]]
id = "grib-default"
title = "GRIB"
description = "test"
engine_type = "grib"
apis = ["edr", "wms"]
[collections.grib]
data_path = {grib:?}

[[collections]]
id = "grib-sized"
title = "GRIB"
description = "test"
engine_type = "grib"
apis = ["edr", "wms"]
[collections.grib]
data_path = {grib:?}
grid_cache_mb = 512
message_cache_mb = 1024

[[collections]]
id = "zarr"
title = "Zarr"
description = "test"
engine_type = "zarr"
apis = ["edr", "wms"]
[collections.zarr]
data_path = {zarr:?}

[[collections]]
id = "netcdf"
title = "NetCDF"
description = "test"
engine_type = "netcdf"
apis = ["wms"]
[collections.netcdf]
data_path = {netcdf:?}

[[collections]]
id = "pvol"
title = "Volumes"
description = "test"
engine_type = "odim-volume"
apis = ["edr", "wms", "3dtiles"]
data_path = {pvol:?}
[collections.odim]
prewarm_sweeps = 0

[[collections]]
id = "comp"
title = "Composite"
description = "test"
engine_type = "odim"
apis = ["wms", "edr"]
data_path = {comp:?}
[collections.odim]
filename_template = "dk.com.%Y%m%d%H%M.500_max.h5"
parameter = "DBZH"
unit = "dBZ"

[[collections]]
id = "goes"
title = "GOES"
description = "test"
engine_type = "satellite"
apis = ["wms"]
[collections.satellite]
data_path = {goes:?}
[[collections.satellite.products]]
parameter = "ir_10_3"
title = "IR 10.3"
unit = "K"
product = "ABI-L2-CMIPF"
band = 13
variable = "CMI"

[[collections]]
id = "weather"
title = "Weather"
description = "Stations"
engine_type = "csv"
data_path = {weather:?}
apis = ["features"]

[[collections]]
id = "grid"
title = "Grid"
description = "Analysed"
engine_type = "station-grid"
apis = ["wms"]
[collections.station_grid]
source = "weather"
parameters = ["temperature"]
grid = {{ bbox = [21.0, 60.0, 23.0, 62.0], resolution = 0.05 }}
search_radius_km = 60
cadence = "PT1H"
precompute = 1
"#,
        radar = path(&testdata("radar")),
        grib = path(&testdata("grib-local")),
        zarr = path(&testdata("zarr-era5-t2m")),
        netcdf = path(&netcdf),
        pvol = path(&pvol),
        comp = path(&comp),
        goes = path(&goes),
        weather = path(&testdata("weather.csv")),
    );
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, config).unwrap();
    config_path
}

/// The series of a `/metrics` gauge: its `collection` label and value.
fn series(metrics: &str, family: &str) -> Vec<(Option<String>, u64)> {
    metrics
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix(family)?;
            let (labels, value) = match rest.strip_prefix('{') {
                Some(rest) => rest.split_once("} ")?,
                None => ("", rest.strip_prefix(' ')?),
            };
            let collection = labels
                .split(',')
                .find_map(|label| label.strip_prefix("collection=\""))
                .map(|v| v.trim_end_matches('"').to_string());
            Some((collection, value.parse().ok()?))
        })
        .collect()
}

/// Every gauge family of `metrics` whose name ends with `suffix`.
fn families<'a>(metrics: &'a str, suffix: &str) -> BTreeSet<&'a str> {
    metrics
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE ")?.strip_suffix(" gauge"))
        .filter(|name| name.ends_with(suffix))
        .collect()
}

/// #1306 acceptance: every cache family and every admission budget on
/// `/metrics` has a plan entry, with the capacity `/metrics` reports, and
/// its source; an environment variable and a collection's key show as
/// theirs; the log block and the endpoint list the same sizes. A new cache
/// with a `*_cache_bytes` family but no plan entry fails here.
///
/// Runs in a child process: the process-wide caches read their sizes from
/// the environment once, and `MC_PVOL_PIXEL_CACHE_MB` must be set first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_cache_and_budget_on_metrics_is_in_the_plan() {
    const CHILD: &str = "MC_TEST_CACHE_PLAN_CHILD";
    const NAME: &str = "cache_plan::tests::every_cache_and_budget_on_metrics_is_in_the_plan";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .env("MC_PVOL_PIXEL_CACHE_MB", "2048")
            .status()
            .unwrap();
        assert!(status.success(), "{NAME} failed in its child process");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = crate::watcher::tests::build_state(&every_engine_config(dir.path()));
    for health in state.health.read().unwrap().iter() {
        assert_ne!(
            health.status,
            crate::admin::CollectionStatus::Failed,
            "{} failed to load: {:?}",
            health.id,
            health.error
        );
    }
    // #1312 acceptance: the plan is a report: it changes no size.
    crate::admin::refresh_metrics(&state);
    let sizes = |rows: &[Row]| -> Vec<(&'static str, Option<String>, u64)> {
        rows.iter()
            .map(|r| {
                let collection = r.entry.scope.collection().map(str::to_string);
                (r.entry.id, collection, r.usage.capacity_bytes)
            })
            .collect()
    };
    let before = sizes(&snapshot(&state));
    log(&state, Occasion::Boot);
    assert_eq!(sizes(&snapshot(&state)), before, "the plan resized a cache");
    let report = memory_plan::last().expect("planned at boot");
    let response = crate::admin::metrics_handler(State(state.clone()))
        .await
        .into_response();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let metrics = String::from_utf8(body.to_vec()).unwrap();
    let rows = snapshot(&state);
    let row = |id: &str, collection: Option<&str>| {
        rows.iter()
            .find(|r| r.entry.id == id && r.entry.scope.collection() == collection)
    };

    // Capacity families name their entry: `X_capacity_bytes` is `X`, and
    // the render budget's is `render_budget_total_bytes`.
    let mut checked = BTreeSet::new();
    let capacity_families = families(&metrics, "_capacity_bytes");
    let capacities = capacity_families
        .iter()
        .map(|family| (family.strip_suffix("_capacity_bytes").unwrap(), *family))
        .chain([("render_budget", "render_budget_total_bytes")]);
    for (id, family) in capacities {
        for (collection, capacity) in series(&metrics, family) {
            let row = row(id, collection.as_deref())
                .unwrap_or_else(|| panic!("{family} {collection:?} has no plan entry"));
            assert_eq!(
                row.usage.capacity_bytes, capacity,
                "{family} {collection:?}"
            );
            checked.insert(id);
        }
    }
    for family in families(&metrics, "_cache_bytes") {
        let id = family.strip_suffix("_bytes").unwrap();
        for (collection, _) in series(&metrics, family) {
            assert!(
                row(id, collection.as_deref()).is_some(),
                "{family} {collection:?} has no plan entry"
            );
            checked.insert(id);
        }
    }
    let expected = [
        "metatile_cache",
        "rendered_cache",
        "station_frame_cache",
        "tile_cache",
        "geotiff_decoded_chunk_cache",
        "grid_cache",
        "grib_message_cache",
        "grib_point_index_cache",
        "zarr_decoded_cache",
        "netcdf_field_cache",
        "netcdf_block_cache",
        "netcdf_chunk_cache",
        "pvol_pixel_cache",
        "pvol_voxel_grid_cache",
        "pvol_cell_set_cache",
        "tiles3d_content_cache",
        "odim_composite_cache",
        "satellite_frame_cache",
        "satellite_strip_cache",
        "station_grid_cache",
        "vector_tile_cache",
        "solid_image_cache",
        "zarr_object_cache",
        "render_budget",
        "edr_response",
        "geotiff_decode",
        "zarr_read",
        "netcdf_read",
        "pvol_read",
        "satellite_read",
        "station_grid_compute",
    ];
    for id in expected {
        assert!(checked.contains(id), "{id} not on /metrics: {checked:?}");
    }

    // #1314: every cache the plan sizes keeps a ghost ring, all but the
    // solid-image memo, a constant; and every cache family counts its
    // fills and their time, the miss cost.
    for row in rows
        .iter()
        .filter(|row| row.entry.kind == Kind::Cache && row.usage.capacity_bytes > 0)
    {
        let (id, collection) = (row.entry.id, row.entry.scope.collection());
        let ring = row
            .usage
            .churn
            .is_some_and(|churn| churn.ghost_hits.is_some());
        assert_eq!(ring, id != "solid_image_cache", "{id} {collection:?}");
        for family in [
            format!("{id}_fills_total"),
            format!("{id}_fill_seconds_total"),
        ] {
            assert!(
                metrics.lines().any(|line| line.starts_with(&family)),
                "{family} not on /metrics"
            );
        }
    }

    // Every budget has a high-water mark (#1307): its `*_reserved_peak_bytes`.
    for row in rows.iter().filter(|row| row.entry.kind == Kind::Budget) {
        let family = format!("{}_reserved_peak_bytes", row.entry.id);
        assert!(
            metrics
                .lines()
                .any(|l| l.starts_with(&format!("{family} "))),
            "{family} not on /metrics"
        );
    }

    // Where the sizes came from.
    let source = |id: &str, collection: Option<&str>| {
        let row = row(id, collection).unwrap_or_else(|| panic!("{id} {collection:?}"));
        (row.entry.source.to_string(), row.usage.capacity_bytes)
    };
    assert_eq!(
        source("pvol_pixel_cache", None),
        ("env:MC_PVOL_PIXEL_CACHE_MB".into(), 2048 * MIB)
    );
    assert_eq!(
        source("grid_cache", Some("grib-sized")),
        ("collection:[grib] grid_cache_mb".into(), 512 * MIB)
    );
    assert_eq!(
        source("grid_cache", Some("grib-default")),
        ("default".into(), 256 * MIB)
    );
    assert_eq!(
        source("grib_message_cache", Some("grib-default")),
        ("default".into(), 0)
    );
    assert_eq!(
        source("grib_message_cache", Some("grib-sized")),
        ("collection:[grib] message_cache_mb".into(), 1024 * MIB)
    );
    // An unset point-index cache follows the message cache (#1333).
    assert_eq!(
        source("grib_point_index_cache", Some("grib-default")),
        ("default".into(), 16 * MIB)
    );
    assert_eq!(
        source("grib_point_index_cache", Some("grib-sized")),
        ("derived:[grib] message_cache_mb".into(), 256 * MIB)
    );
    // A local GeoTIFF reads no tiles through its tile cache.
    assert_eq!(source("tile_cache", Some("radar")), ("constant".into(), 0));
    assert_eq!(
        source("zarr_object_cache", Some("zarr")),
        ("default".into(), 256 * MIB)
    );
    assert_eq!(
        source("zarr_decoded_cache", Some("zarr")),
        ("constant".into(), 0)
    );
    assert_eq!(
        source("rendered_cache", None),
        ("default".into(), 256 * MIB)
    );
    assert_eq!(
        source("vector_tile_cache", None),
        ("constant".into(), 128 * MIB)
    );
    assert_eq!(
        source("solid_image_cache", None),
        ("constant".into(), 32 * MIB)
    );
    assert_eq!(
        source("render_budget", None),
        ("default".into(), 1024 * MIB)
    );

    // `cache_size_source` has one series per entry, with its source.
    for line in [
        "cache_size_source{cache=\"grid_cache\",collection=\"grib-sized\",\
         source=\"collection:[grib] grid_cache_mb\"} 1",
        "cache_size_source{cache=\"grib_point_index_cache\",collection=\"grib-sized\",\
         source=\"derived:[grib] message_cache_mb\"} 1",
    ] {
        assert!(metrics.contains(line), "{line}");
    }
    let sources = metrics
        .lines()
        .filter(|l| l.starts_with("cache_size_source{"))
        .count();
    assert_eq!(sources, rows.len());
    for (kind, total) in [
        ("cache", Totals::of(&rows, Kind::Cache)),
        ("budget", Totals::of(&rows, Kind::Budget)),
    ] {
        let line = format!(
            "memory_capacity_total_bytes{{kind=\"{kind}\"}} {}",
            total.capacity_bytes
        );
        assert!(metrics.contains(&line), "{line}");
    }

    // Churn families (#1308): every cache's evictions; ghost hits for a
    // cache with a ring only, which since #1314 is every cache but the
    // solid-image memo; GRIB reads around the grid cache by source.
    for series in [
        "metatile_cache_evictions_total{ring=\"cold\"} ",
        "metatile_cache_ghost_hits_total{depth=\"0.5\"} ",
        "station_frame_cache_inserted_bytes_total ",
        "station_frame_cache_ghost_hits_total{depth=\"0.5\"} ",
        "grid_cache_ghost_hits_total{collection=\"grib-default\",depth=\"2\"} ",
        "grid_cache_bypass_total{collection=\"grib-default\"} ",
    ] {
        assert!(
            metrics.lines().any(|line| line.starts_with(series)),
            "{series}"
        );
    }
    assert!(!metrics.contains("solid_image_cache_ghost_hits_total{"));
    assert!(rows
        .iter()
        .filter(|row| row.entry.kind == Kind::Cache)
        .all(|row| row.usage.churn.is_some()));

    // What the engines publish as each cache's demand (#1309), from what
    // they loaded: a local GeoTIFF none, a plain Zarr store none, the PVOL
    // pre-warm (off here) a floor of none; the GRIB sources sixteen fields
    // and messages; the station grid its pre-computed grids. NetCDF (no
    // file yet) and satellite (no poll yet) have published nothing.
    let demand = |id: &str, collection: Option<&str>| {
        row(id, collection)
            .unwrap_or_else(|| panic!("{id} {collection:?}"))
            .demand
            .clone()
    };
    for (id, collection) in [
        ("tile_cache", Some("radar")),
        ("zarr_decoded_cache", Some("zarr")),
        ("pvol_pixel_cache", None),
    ] {
        let d = demand(id, collection).unwrap_or_else(|| panic!("{id} has no demand"));
        assert_eq!((d.bytes, d.suggested_bytes()), (0, 0), "{id}");
    }
    assert_eq!(demand("pvol_pixel_cache", None).unwrap().kind(), "floor");
    for (id, collection) in [
        ("grid_cache", Some("grib-default")),
        ("grib_message_cache", Some("grib-sized")),
        ("station_grid_cache", None),
    ] {
        let d = demand(id, collection).unwrap_or_else(|| panic!("{id} has no demand"));
        assert!(d.bytes > 0, "{id}: {d:?}");
        assert!(d.suggested_bytes() >= d.bytes, "{id}");
    }
    assert_eq!(
        demand("station_grid_cache", None).unwrap().parts[0].0,
        "grid"
    );
    assert_eq!(demand("netcdf_field_cache", None), None);
    assert_eq!(demand("satellite_frame_cache", None), None);
    // One `cache_demand_bytes` series per cache with a demand, labelled as
    // `cache_size_source` is; `cache_demand_ratio` the same over the cache's
    // capacity, none for a disabled cache (GRIB messages by default).
    let grid = demand("grid_cache", Some("grib-default")).unwrap().bytes;
    let station_grid = demand("station_grid_cache", None).unwrap().bytes;
    for line in [
        "cache_demand_bytes{cache=\"tile_cache\",collection=\"radar\"} 0".to_string(),
        "cache_demand_bytes{cache=\"pvol_pixel_cache\",collection=\"\"} 0".into(),
        format!(
            "cache_demand_bytes{{cache=\"station_grid_cache\",collection=\"\"}} {station_grid}"
        ),
        format!(
            "cache_demand_ratio{{cache=\"grid_cache\",collection=\"grib-default\"}} {}",
            grid as f64 / (256 * MIB) as f64
        ),
    ] {
        assert!(metrics.contains(&line), "{line}");
    }
    let count = |family: &str| {
        metrics
            .lines()
            .filter(|l| l.starts_with(&format!("{family}{{")))
            .count()
    };
    let with_demand = || rows.iter().filter(|row| row.demand.is_some());
    assert_eq!(count("cache_demand_bytes"), with_demand().count());
    assert_eq!(
        count("cache_demand_ratio"),
        with_demand()
            .filter(|row| row.usage.capacity_bytes > 0)
            .count()
    );
    assert!(!metrics
        .contains("cache_demand_ratio{cache=\"grib_message_cache\",collection=\"grib-default\"}"));
    // #1314: one `cache_keep_bytes` series per cache that keeps anything:
    // the fixed one of the render caches, a demand cache's demand, what
    // an engine publishes (the plain Zarr store its default chunks).
    let keeps = || {
        rows.iter()
            .filter(|row| row.entry.kind == Kind::Cache && crate::governor::keep_of(row) > 0)
    };
    assert_eq!(count("cache_keep_bytes"), keeps().count());
    assert!(metrics.contains(&format!(
        "cache_keep_bytes{{cache=\"metatile_cache\",collection=\"\"}} {}",
        64 * MIB
    )));
    let zarr = row("zarr_object_cache", Some("zarr")).expect("a plain store");
    let zarr_keep = zarr.keep.as_ref().expect("published at load").bytes;
    assert!(metrics.contains(&format!(
        "cache_keep_bytes{{cache=\"zarr_object_cache\",collection=\"zarr\"}} {zarr_keep}"
    )));

    // The log block and the endpoint list the same entries and sizes.
    assert_log_and_json_agree(&rows, Some(&report));

    // Every entry has its planned size (#1312), on `/metrics` too, and
    // the plan its total. Nothing serves vector tiles here: its cache is
    // planned at 0, configured at 128 MiB.
    let plan = report.plan.as_ref().expect("a total on any test host");
    for row in &rows {
        assert!(
            plan.grant(&row.entry).is_some(),
            "{:?} unplanned",
            row.entry
        );
    }
    let vector = plan
        .caches
        .iter()
        .find(|g| g.entry.id == "vector_tile_cache")
        .unwrap();
    assert_eq!((vector.capacity_bytes, vector.bytes), (128 * MIB, 0));
    let grid = plan
        .caches
        .iter()
        .find(|g| g.entry.id == "grid_cache" && g.entry.scope.collection() == Some("grib-sized"))
        .unwrap();
    for line in [
        format!(
            "memory_plan_total_bytes {}",
            report.total.as_ref().unwrap().bytes
        ),
        format!("memory_plan_pool_bytes {}", plan.pool_bytes),
        format!("memory_plan_shortfall_bytes {}", plan.shortfall_bytes),
        "cache_planned_bytes{cache=\"vector_tile_cache\",collection=\"\"} 0".into(),
        format!(
            "cache_planned_bytes{{cache=\"grid_cache\",collection=\"grib-sized\"}} {}",
            grid.bytes
        ),
    ] {
        assert!(metrics.contains(&line), "{line}");
    }
    assert_eq!(grid.bytes, 512 * MIB, "pinned");
    assert_eq!(
        count("cache_planned_bytes"),
        plan.caches.len() + plan.budgets.len()
    );

    // The lightning layer's strike-window cache is built only with a
    // PostGIS collection, which needs a database; built, it is entered.
    engine_postgis::strike_window_cache_metrics();
    assert_eq!(
        plan::snapshot()
            .iter()
            .find(|r| r.entry.id == "lightning_strike_cache")
            .map(|r| r.entry.source.to_string()),
        Some("default".into())
    );
}

/// For every entry of the endpoint's document, the log block has a line
/// naming it, its collection, its capacity and its source, and its planned
/// size and why when `report` plans it.
fn assert_log_and_json_agree(rows: &[Row], report: Option<&Report>) {
    let log = render(rows, "at boot", None, report);
    let json = to_json(rows, &MemoryReading::default(), report);
    let mut lines = 0;
    for kind in ["caches", "budgets"] {
        for entry in json[kind].as_array().unwrap() {
            let id = entry["id"].as_str().unwrap();
            let name = match entry["collection"].as_str() {
                Some(collection) => format!("{id} {collection}"),
                None => id.to_string(),
            };
            let expected = format!(
                " {}  {}",
                mib(entry["capacity_bytes"].as_u64().unwrap()),
                entry["source"].as_str().unwrap()
            );
            let line = log
                .lines()
                .find(|line| {
                    line.trim_start().starts_with(&format!("{name} "))
                        && line.trim_start()[name.len()..].starts_with("  ")
                })
                .unwrap_or_else(|| panic!("no log line for {name}:\n{log}"));
            assert!(line.contains(&expected), "{line:?} disagrees with {entry}");
            if let Some(planned) = entry["planned_bytes"].as_u64() {
                let expected = format!(
                    ", planned {} ({})",
                    mib(planned),
                    entry["planned_reason"].as_str().unwrap()
                );
                assert!(line.ends_with(&expected), "{line:?} disagrees with {entry}");
            } else {
                assert!(!line.contains(", planned "), "{line:?}");
            }
            lines += 1;
        }
    }
    assert_eq!(lines, rows.len());
    let caches = Totals::of(rows, Kind::Cache);
    assert_eq!(
        json["totals"]["caches"]["capacity_bytes"],
        caches.capacity_bytes
    );
    let heading = log.lines().next().unwrap();
    let expected = format!("{} caches {}", caches.count, mib(caches.capacity_bytes));
    assert!(heading.contains(&expected), "{heading}");
}

fn row(id: &'static str, scope: Scope, kind: Kind, source: SizeSource, capacity: u64) -> Row {
    let counted = |n| (kind == Kind::Cache).then_some(n);
    Row {
        entry: Entry {
            id,
            kind,
            scope,
            source,
        },
        usage: Usage {
            capacity_bytes: capacity,
            used_bytes: capacity / 2,
            entries: counted(3),
            hits: counted(5),
            misses: counted(7),
            churn: (kind == Kind::Cache).then(|| Churn {
                inserted_bytes: capacity,
                evicted_cold: 2,
                evicted_hot: 1,
                evicted_bytes: capacity / 2,
                ghost_ring_bytes: capacity / 1024,
                ..Churn::default()
            }),
        },
        window: None,
        demand: None,
        configured_bytes: capacity,
        planned: false,
        least_bytes: 0,
        keep: None,
        quiet_for: None,
    }
}

/// The 0.1° source's grid cache demand: sixteen fields of 25 MiB.
fn grid_demand() -> Demand {
    let part = plan::CacheDemand::demand(
        400 * MIB,
        "16 × decoded field bytes",
        "[grib] grid_cache_mb",
    )
    .input("fields", 16)
    .input("nodes", 3601 * 1801)
    .input("field_bytes", 25 * MIB);
    Demand {
        bytes: part.bytes,
        rule: part.rule,
        floor: false,
        ahead: false,
        setting: part.setting,
        parts: vec![("ifs".into(), part)],
    }
}

fn sample_rows() -> Vec<Row> {
    vec![
        row(
            "metatile_cache",
            Scope::Process,
            Kind::Cache,
            SizeSource::Config("[server] metatile_cache_mb"),
            8192 * MIB,
        ),
        row(
            "pvol_pixel_cache",
            Scope::Engine("odim-volume"),
            Kind::Cache,
            SizeSource::Env("MC_PVOL_PIXEL_CACHE_MB"),
            4096 * MIB,
        ),
        row(
            "tile_cache",
            Scope::Collection {
                engine: "geotiff",
                id: "opera".into(),
            },
            Kind::Cache,
            SizeSource::Default,
            256 * MIB,
        ),
        Row {
            demand: Some(grid_demand()),
            ..row(
                "grid_cache",
                Scope::Source {
                    engine: "grib",
                    id: "ifs".into(),
                },
                Kind::Cache,
                SizeSource::Collection("[grib] grid_cache_mb"),
                1536 * MIB,
            )
        },
        row(
            "render_budget",
            Scope::Process,
            Kind::Budget,
            SizeSource::Env("MC_RENDER_MEMORY_MB"),
            4096 * MIB,
        ),
    ]
}

/// Collection metadata reads every EDR engine's parameter descriptions on
/// each `/collections` request, so every engine shares one snapshot
/// (#1500, Critical Rule 10): two reads return the same `Arc`, through the
/// derived-parameter wrapper too. Over [`every_engine_config`] with EDR on
/// every collection that serves it, and BUFR, QueryData, period and
/// nowcast collections: one collection of each engine type that loads
/// from committed fixtures, PostGIS aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_edr_engine_shares_its_parameter_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    let path = every_engine_config(dir.path());
    let config = std::fs::read_to_string(&path)
        .unwrap()
        .replace("apis = [\"wms\"]\n", "apis = [\"wms\", \"edr\"]\n")
        .replace(
            "apis = [\"features\"]\n",
            "apis = [\"features\", \"edr\"]\n",
        )
        + &format!(
            r#"
[[collections]]
id = "synop"
title = "SYNOP"
description = "test"
engine_type = "bufr"
apis = ["edr"]
[collections.bufr]
data_path = {bufr:?}
retention = "P36500D"

[[collections]]
id = "kenya"
title = "Kenya"
description = "test"
engine_type = "querydata"
data_path = {kenya:?}
apis = ["edr"]

[[collections]]
id = "rain"
title = "Rain"
description = "test"
engine_type = "period"
apis = ["edr"]
[collections.period]
source = "radar"
parameter = "reflectivity"
statistic = "sum"
windows = ["PT1H"]
rain_rate = {{ a = 200.0, b = 1.6, min_dbz = 7.0 }}

[[collections]]
id = "nowcast"
title = "Nowcast"
description = "test"
engine_type = "nowcast"
apis = ["edr"]
[collections.nowcast]
source = "radar"
"#,
            bufr = testdata("bufr-synop").to_str().unwrap(),
            kenya = testdata("ecmwf-kenya").to_str().unwrap(),
        );
    std::fs::write(&path, config).unwrap();
    let state = crate::watcher::tests::build_state(&path);
    let edr = state.edr.load();
    let mut engines: Vec<&String> = edr.engines.keys().collect();
    engines.sort();
    for id in [
        "radar",
        "grib-default",
        "zarr",
        "netcdf",
        "comp",
        "pvol-test",
        "goes",
        "weather",
        "grid",
        "synop",
        "kenya",
        "rain",
        "nowcast",
    ] {
        assert!(edr.engines.contains_key(id), "{id} not loaded: {engines:?}");
    }
    for (id, engine) in &edr.engines {
        let first = engine.get_parameter_descriptions();
        assert!(
            Arc::ptr_eq(&first, &engine.get_parameter_descriptions()),
            "{id} builds its parameter descriptions per call"
        );
    }
    assert!(!edr.engines["grib-default"]
        .get_parameter_descriptions()
        .is_empty());
}

/// The document's shape: an object per cache and per budget with the
/// fields the issue names, totals, and the memory gauges by name; a cache's
/// demand, its rule and kind, the size it suggests and each collection's
/// inputs (#1309), null where no engine publishes one.
#[test]
fn the_endpoint_document_lists_caches_budgets_totals_and_memory() {
    let rows = sample_rows();
    let memory = MemoryReading(vec![
        ("process_resident_memory_bytes", Some(42)),
        ("jemalloc_allocated_bytes", None),
    ]);
    let report = sample_report(&rows);
    let json = to_json(&rows, &memory, Some(&report));
    assert_eq!(
        json["caches"][3],
        json!({
            "id": "grid_cache",
            "scope": "source",
            "engine": "grib",
            "collection": "ifs",
            "capacity_bytes": 1536 * MIB,
            "configured_bytes": 1536 * MIB,
            "source": "collection:[grib] grid_cache_mb",
            "floor_bytes": null,
            "ceiling_bytes": null,
            "used_bytes": 768 * MIB,
            "entries": 3,
            "hits": 5,
            "misses": 7,
            "churn": {
                "inserted_bytes": 1536 * MIB,
                "refused": 0,
                "evictions": {"cold": 2, "hot": 1},
                "evicted_bytes": 768 * MIB,
                "bypasses": 0,
                "ghost_hits": null,
                "prewarmed": false,
                "fills": 0,
                "fill_seconds": 0.0,
            },
            "ghost_ring_bytes": 1536 * MIB / 1024,
            "last_hour": null,
            "demand_bytes": 400 * MIB,
            "demand_rule": "16 × decoded field bytes",
            "demand_kind": "demand",
            "suggested_bytes": 460 * MIB,
            "demand_inputs": [{
                "collection": "ifs",
                "bytes": 400 * MIB,
                "inputs": {"fields": 16, "nodes": 3601 * 1801, "field_bytes": 25 * MIB},
            }],
            "keep_bytes": 0,
            "keep": null,
            "quiet_secs": null,
            "planned_bytes": 1536 * MIB,
            "planned_reason": "pinned",
            "expected_bytes": 768 * MIB,
        })
    );
    assert_eq!(json["caches"][2]["demand_bytes"], Value::Null);
    assert_eq!(json["caches"][2]["planned_bytes"], 256 * MIB);
    assert_eq!(json["caches"][2]["planned_reason"], "working set");
    assert_eq!(
        json["budgets"],
        json!([{
            "id": "render_budget",
            "scope": "process",
            "engine": null,
            "collection": null,
            "capacity_bytes": 4096 * MIB,
            "configured_bytes": 4096 * MIB,
            "source": "env:MC_RENDER_MEMORY_MB",
            "floor_bytes": null,
            "ceiling_bytes": null,
            "used_bytes": 2048 * MIB,
            "entries": null,
            "hits": null,
            "misses": null,
            "churn": null,
            "ghost_ring_bytes": null,
            "last_hour": null,
            "demand_bytes": null,
            "demand_rule": null,
            "demand_kind": null,
            "suggested_bytes": null,
            "demand_inputs": null,
            "keep_bytes": null,
            "keep": null,
            "quiet_secs": null,
            "planned_bytes": 4096 * MIB,
            "planned_reason": "pinned",
            "expected_bytes": 4096 * MIB,
        }])
    );
    // #1314: the meta-tile cache's fixed keep floor; a tile cache's
    // published one, with its floor after a quiet day and each part.
    assert_eq!(json["caches"][0]["keep_bytes"], 64 * MIB);
    let mut keeping = rows[2].clone();
    let part = ds_cache::plan::CacheDemand::keep(8 * MIB, "rule")
        .when_quiet(MIB)
        .input("frame_tile_bytes", 8 * MIB);
    keeping.keep = Some(ds_cache::plan::Keep {
        bytes: 8 * MIB,
        quiet_bytes: MIB,
        rule: "rule",
        parts: vec![("opera".into(), part)],
    });
    keeping.quiet_for = Some(std::time::Duration::from_secs(90));
    let kept = to_json(&[keeping], &memory, None);
    assert_eq!(kept["caches"][0]["keep_bytes"], 8 * MIB);
    assert_eq!(kept["caches"][0]["quiet_secs"], 90);
    assert_eq!(
        kept["caches"][0]["keep"],
        json!({
            "bytes": 8 * MIB,
            "quiet_bytes": MIB,
            "rule": "rule",
            "parts": [{
                "collection": "opera",
                "bytes": 8 * MIB,
                "quiet_bytes": MIB,
                "inputs": {"frame_tile_bytes": 8 * MIB},
            }],
        })
    );
    let caches = (8192 + 4096 + 256 + 1536) * MIB;
    assert_eq!(
        json["totals"],
        json!({
            "caches": {
                "count": 4,
                "capacity_bytes": caches,
                "used_bytes": caches / 2,
                "ghost_ring_bytes": caches / 1024,
            },
            "budgets": {
                "count": 1,
                "capacity_bytes": 4096 * MIB,
                "used_bytes": 2048 * MIB,
                "ghost_ring_bytes": 0,
            },
        })
    );
    assert_eq!(
        json["memory"],
        json!({"process_resident_memory_bytes": 42, "jemalloc_allocated_bytes": null})
    );
    // The plan's header (#1312): the total and its source, the reserves,
    // the pool and its sums.
    let plan = &json["plan"];
    assert_eq!(plan["total_bytes"], 32 * 1024 * MIB);
    assert_eq!(plan["total_source"], "[memory] total_mb");
    assert_eq!(plan["cgroup_low_bytes"], Value::Null);
    assert_eq!(
        plan["reserves"],
        json!({
            "outside_bytes": 256 * MIB,
            "heap_bytes": 32 * MIB,
            "baseline": "estimated",
            "render_budget_bytes": 4096 * MIB,
            "read_budget_bytes": 0,
            "read_budget": null,
            "slack_bytes": report.plan.as_ref().unwrap().reserves.slack_bytes,
        })
    );
    assert_eq!(plan["pinned_bytes"], (8192 + 4096 + 1536) * MIB);
    assert_eq!(plan["demand_bytes"], 400 * MIB);
    assert_eq!(plan["shortfall_bytes"], 0);
    assert_eq!(plan["cut"], false);
    assert_eq!(plan["mode"], "report");
    assert_eq!(plan["changes"], json!([]));
    assert_log_and_json_agree(&rows, Some(&report));
    // Without a plan, the fields are null.
    let json = to_json(&rows, &memory, None);
    assert_eq!(json["plan"], Value::Null);
    assert_eq!(json["caches"][0]["planned_bytes"], Value::Null);
    assert_log_and_json_agree(&rows, None);
}

/// The sample rows planned for `[memory] total_mb = 32768`, with their
/// GeoTIFF and GRIB collections.
fn sample_report(rows: &[Row]) -> Report {
    let config: ServerConfig = toml::from_str(
        "[server]\nhost = \"h\"\nport = 1\n\
         [[collections]]\nid = \"opera\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"geotiff\"\napis = [\"wms\"]\n\
         [[collections]]\nid = \"ifs\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"grib\"\napis = [\"edr\"]\n",
    )
    .unwrap();
    let collections: HashMap<String, CollectionConfig> = config
        .collections
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    memory_plan::report(
        Some(32 * 1024),
        &memory_plan::detect::Reading::default(),
        rows,
        &collections,
        ds_cache::plan::grant::Baseline::Estimated,
    )
}

/// With a plan (#1312), the block's second line has its total and pool,
/// and each entry line its planned size and why.
#[test]
fn the_log_block_shows_planned_next_to_configured() {
    let rows = sample_rows();
    let report = sample_report(&rows);
    let log = render(&rows, "at boot", None, Some(&report));
    let lines: Vec<&str> = log.lines().collect();
    assert!(
        lines[1].starts_with("  memory total 32.00 GiB ([memory] total_mb): 0.28 GiB outside"),
        "{}",
        lines[1]
    );
    assert!(
        lines[1].ends_with("A report: no size is changed"),
        "{}",
        lines[1]
    );
    let line = |name: &str| *lines.iter().find(|l| l.contains(name)).unwrap();
    assert!(
        line("tile_cache opera").ends_with("  default, planned 256 MiB (working set)"),
        "{}",
        line("tile_cache opera")
    );
    assert!(line("grid_cache ifs")
        .ends_with("demand 400 MiB, suggested 460 MiB, planned 1536 MiB (pinned)"));
}

/// #1308: a cache's last hour in the document: its label, turnover, the
/// ghost hits as a share of misses, the hit ratio of a larger cache, and a
/// pre-warmed cache's caveat.
#[test]
fn the_last_hour_says_whether_a_cache_needs_memory() {
    let thrashing = plan::Activity {
        secs: 3600,
        capacity_bytes: 1000,
        hits: 60,
        misses: 40,
        churn: Churn {
            inserted_bytes: 4000,
            evicted_cold: 30,
            evicted_hot: 10,
            ghost_hits: Some([10, 20, 30]),
            prewarmed: true,
            ..Churn::default()
        },
    };
    assert_eq!(
        last_hour_json(&thrashing),
        json!({
            "window_secs": 3600,
            "lookups": 100,
            "lookups_per_hour": 100.0,
            "hit_ratio": 0.6,
            "turnover_per_hour": 4.0,
            "evictions": 40,
            "cold_eviction_share": 0.75,
            "refused": 0,
            "bypasses": 0,
            "ghost_hit_share": {"0.5": 0.25, "1": 0.5, "2": 0.75},
            "estimated_hit_ratio": {"1.5x": 0.7, "2x": 0.8, "3x": 0.9},
            "label": "thrashing",
            "caveat": PREWARMED,
            "fills": 0,
            "miss_cost_ms": null,
            "value_ms_per_mib_hour": null,
        })
    );
    // A full cache nobody asked: idle, and without a ring no estimate.
    let idle = plan::Activity {
        hits: 0,
        misses: 0,
        churn: Churn {
            ghost_hits: None,
            prewarmed: false,
            ..thrashing.churn
        },
        ..thrashing
    };
    let json = last_hour_json(&idle);
    assert_eq!(json["label"], "idle");
    assert_eq!(json["hit_ratio"], Value::Null);
    assert_eq!(json["estimated_hit_ratio"], Value::Null);
    assert_eq!(json["caveat"], Value::Null);
}

/// #1314: a cache's miss cost over its window, and at each depth the fill
/// time a MiB of that much more memory would have saved an hour: the ghost
/// hits within the depth × the miss cost ÷ the depth's MiB. In the
/// document and at the end of the cache's log line.
#[test]
fn the_last_hour_values_a_mib_of_more_memory_by_ghost_hits_and_miss_cost() {
    let window = plan::Activity {
        secs: 1800,
        capacity_bytes: 1000 * MIB,
        hits: 900,
        misses: 100,
        churn: Churn {
            ghost_hits: Some([10, 30, 60]),
            fills: 100,
            fill_nanos: 100 * 300_000_000,
            ..Churn::default()
        },
    };
    let json = last_hour_json(&window);
    assert_eq!(json["fills"], 100);
    assert_eq!(json["miss_cost_ms"], 300.0);
    // 10 ghost hits in half an hour are 20 an hour, at 300 ms each, over
    // the 500 MiB 0.5 × the capacity adds: 12 ms an hour per MiB.
    assert_eq!(
        json["value_ms_per_mib_hour"],
        json!({"0.5": 12.0, "1": 18.0, "2": 18.0})
    );
    assert_eq!(
        value_suffix(&window),
        ", miss 300.000 ms, saves 12.000 / 18.000 / 18.000 ms an hour per MiB on average at 1.5 / 2 \
         / 3 ×"
    );
    // No ring: a miss cost, no value; no fill timed: neither.
    let no_ring = plan::Activity {
        churn: Churn {
            ghost_hits: None,
            ..window.churn
        },
        ..window
    };
    assert_eq!(
        last_hour_json(&no_ring)["value_ms_per_mib_hour"],
        Value::Null
    );
    assert_eq!(value_suffix(&no_ring), ", miss 300.000 ms");
    let untimed = plan::Activity {
        churn: Churn {
            fills: 0,
            fill_nanos: 0,
            ..window.churn
        },
        ..window
    };
    assert_eq!(last_hour_json(&untimed)["miss_cost_ms"], Value::Null);
    assert_eq!(value_suffix(&untimed), "");
}

/// One line per entry, grouped by scope under a heading with the totals.
#[test]
fn the_log_block_groups_entries_by_scope() {
    let log = render(&sample_rows(), "at boot", None, None);
    let expected = "\
Cache and memory plan at boot: 4 caches 14080 MiB (13.75 GiB), 1 budgets 4096 MiB (4.00 GiB)
  caches, process:
    metatile_cache      8192 MiB  config:[server] metatile_cache_mb
  caches, engine odim-volume:
    pvol_pixel_cache    4096 MiB  env:MC_PVOL_PIXEL_CACHE_MB
  caches, collection geotiff:
    tile_cache opera     256 MiB  default
  caches, source grib:
    grid_cache ifs      1536 MiB  collection:[grib] grid_cache_mb, demand 400 MiB, suggested 460 MiB
  budgets, process:
    render_budget       4096 MiB  env:MC_RENDER_MEMORY_MB";
    assert_eq!(log, expected);
}

/// After a reload, a line whose size changed shows the size it had.
#[test]
fn a_changed_size_shows_the_old_one() {
    let mut rows = sample_rows();
    let previous: Logged = rows
        .iter()
        .map(|row| {
            (
                (row.entry.kind, row.entry.id, row.entry.scope.clone()),
                (row.usage.capacity_bytes, row.entry.source.clone()),
            )
        })
        .collect();
    rows[3].usage.capacity_bytes = 256 * MIB;
    rows[3].entry.source = SizeSource::Default;
    let log = render(&rows, "after reload", Some(&previous), None);
    let changed: Vec<&str> = log.lines().filter(|l| l.contains("(was ")).collect();
    assert_eq!(
        changed,
        ["    grid_cache ifs       256 MiB  default (was 1536 MiB), demand 400 MiB, suggested 460 MiB"]
    );
}

#[test]
fn sizes_print_in_mib() {
    assert_eq!(mib(0), "0 MiB");
    assert_eq!(mib(32 * MIB), "32 MiB");
    assert_eq!(mib(MIB + MIB / 2), "1.50 MiB");
}

/// The render caches' sizes and sources follow the config: their
/// `[memory.caches]` keys (#1313), the `[server]` keys, the deprecated
/// `[wms]` fallback, else the defaults. An explicit value equal to the
/// default names its key.
#[test]
fn render_cache_sources_follow_the_config() {
    let sized = |mb, source| Sized { mb, source };
    let of = |config: &ServerConfig| RenderCacheSizes::of(config, &CacheSettings::known(config));
    let mut config = ServerConfig::default_for_auto();
    assert_eq!(
        of(&config),
        RenderCacheSizes {
            metatile: sized(1024, SizeSource::Default),
            rendered: sized(256, SizeSource::Default),
            vector_tile: sized(128, SizeSource::Constant),
        }
    );
    config.server.metatile_cache_mb = Some(1024);
    config.server.rendered_cache_mb = Some(512);
    assert_eq!(
        of(&config),
        RenderCacheSizes {
            metatile: sized(1024, SizeSource::Config("[server] metatile_cache_mb")),
            rendered: sized(512, SizeSource::Config("[server] rendered_cache_mb")),
            vector_tile: sized(128, SizeSource::Constant),
        }
    );
    config.server.rendered_cache_mb = None;
    config.collections = vec![toml::from_str(
        "id = \"a\"\ntitle = \"t\"\ndescription = \"d\"\napis = [\"wms\"]\n\
         [wms]\nrendered_cache_mb = 512\n",
    )
    .unwrap()];
    assert_eq!(
        of(&config).rendered,
        sized(512, SizeSource::Collection("[wms] rendered_cache_mb"))
    );
    // [memory.caches] wins over every alias; a range takes the default
    // clamped into it.
    let caches: ds_core::config::MemoryConfig = toml::from_str(
        "[caches]\nmetatile = 8192\nrendered = { min = 300, max = 400 }\nvector_tile = 64\n",
    )
    .unwrap();
    config.memory = Some(caches);
    config.server.rendered_cache_mb = Some(512);
    assert_eq!(
        of(&config),
        RenderCacheSizes {
            metatile: sized(8192, SizeSource::Config("[memory.caches] metatile")),
            rendered: sized(
                300,
                SizeSource::Bounds("[memory.caches] rendered", Bounds::mib(300, 400))
            ),
            vector_tile: sized(64, SizeSource::Config("[memory.caches] vector_tile")),
        }
    );
}

/// A GRIB point-index cache size names its key when set, whatever the
/// value; unset, `message_cache_mb` when that sets it above the default
/// (#1333).
#[test]
fn point_index_sources_follow_the_config() {
    let source = |body: &str| {
        let grib: GribConfig = toml::from_str(&format!("data_path = \"x\"\n{body}")).unwrap();
        point_index_source(&grib).to_string()
    };
    for (body, expected) in [
        ("", "default"),
        ("message_cache_mb = 64\n", "default"),
        (
            "message_cache_mb = 1024\n",
            "derived:[grib] message_cache_mb",
        ),
        (
            "message_cache_mb = 1024\npoint_index_cache_mb = 16\n",
            "collection:[grib] point_index_cache_mb",
        ),
        (
            "message_cache_mb = 1024\npoint_index_cache_mb = 0\n",
            "collection:[grib] point_index_cache_mb",
        ),
        (
            "point_index_cache_mb = 16\n",
            "collection:[grib] point_index_cache_mb",
        ),
        // A range leaves the point-index cache to the plan, as the message
        // cache: `default`, never a pin derived from the range's floor.
        ("message_cache_mb = { min = 1024, max = 4096 }\n", "default"),
        ("message_cache_mb = { min = 64, max = 4096 }\n", "default"),
        (
            "message_cache_mb = { min = 64, max = 4096 }\npoint_index_cache_mb = { min = 8, max = 32 }\n",
            "bounds:[grib] point_index_cache_mb",
        ),
    ] {
        assert_eq!(source(body), expected, "{body}");
    }
}

/// The endpoint takes `/admin/collections/reload`'s guard: off without a
/// token, 401 without the right one, the plan with it. A collection the
/// accepted config no longer has is left out, though its engine lives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_endpoint_needs_the_admin_token_and_lists_live_collections() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [[collections]]\nid = \"radar\"\ntitle = \"t\"\ndescription = \"d\"\n\
             engine_type = \"geotiff\"\ndata_path = {:?}\napis = [\"wms\"]\n\
             [collections.geotiff]\nfilename_template = \"radar_%Y%m%dT%H%MZ.tif\"\n\
             parameter = \"reflectivity\"\nunit = \"dBZ\"\n",
            testdata("radar").to_str().unwrap()
        ),
    )
    .unwrap();
    let mut state = crate::watcher::tests::build_state(&config_path);
    let gone = Arc::new(());
    plan::register(
        Entry::cache(
            "tile_cache",
            Scope::Collection {
                engine: "geotiff",
                id: "gone".into(),
            },
            SizeSource::Default,
        ),
        &gone,
        |_| Usage::default(),
    );
    let call = |state: &AdminState, token: Option<&str>| {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers.insert(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
        }
        handler(State(state.clone()), headers)
    };
    let status = |response: Response| response.status();
    assert_eq!(status(call(&state, Some("t")).await), StatusCode::FORBIDDEN);
    Arc::get_mut(&mut state).unwrap().admin_token = Some("secret".into());
    assert_eq!(status(call(&state, None).await), StatusCode::UNAUTHORIZED);
    assert_eq!(
        status(call(&state, Some("wrong")).await),
        StatusCode::UNAUTHORIZED
    );
    let served = call(&state, Some("secret")).await;
    assert_eq!(served.status(), StatusCode::OK);
    let body = axum::body::to_bytes(served.into_body(), usize::MAX)
        .await
        .unwrap();
    let plan: Value = serde_json::from_slice(&body).unwrap();
    let tile_caches: Vec<&str> = plan["caches"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["id"] == "tile_cache")
        .map(|c| c["collection"].as_str().unwrap())
        .collect();
    assert_eq!(tile_caches, ["radar"]);
    assert!(plan["budgets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["id"] == "render_budget"));
    assert!(plan["memory"]
        .get("process_resident_memory_bytes")
        .is_some());
    drop(gone);
}

/// #1312 acceptance: in `[memory] mode = "auto"` the plan gives every cache
/// and budget no setting pins its grant at boot, and adding one collection
/// on reload shrinks the warm meta-tile cache by at most 25 %, logged with
/// its old and new size; the new collection's pinned cache keeps its size.
///
/// Runs in a child process: the meta-tile cache and the other process-wide
/// entries of the registry must be this test's alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_resizes_at_boot_and_a_reload_shrinks_a_warm_metatile_cache_by_a_quarter_at_most() {
    const CHILD: &str = "MC_TEST_CACHE_PLAN_AUTO_CHILD";
    const NAME: &str = "cache_plan::tests::\
                        auto_resizes_at_boot_and_a_reload_shrinks_a_warm_metatile_cache_by_a_quarter_at_most";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{NAME} failed in its child process");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let server = "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                  [memory]\nmode = \"auto\"\ntotal_mb = 8192\n";
    let radar = format!(
        "[[collections]]\nid = \"radar\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"geotiff\"\ndata_path = {:?}\napis = [\"wms\", \"edr\"]\n\
         [collections.geotiff]\nfilename_template = \"radar_%Y%m%dT%H%MZ.tif\"\n\
         parameter = \"reflectivity\"\nunit = \"dBZ\"\n",
        testdata("radar").to_str().unwrap()
    );
    let zarr = format!(
        "[[collections]]\nid = \"zarr\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"zarr\"\napis = [\"edr\", \"wms\"]\n\
         [collections.zarr]\ndata_path = {:?}\ncache_mb = 4096\n",
        testdata("zarr-era5-t2m").to_str().unwrap()
    );
    std::fs::write(&config_path, format!("{server}{radar}")).unwrap();
    let state = crate::watcher::tests::build_state(&config_path);
    let boot = log(&state, Occasion::Boot);
    assert_eq!(boot.mode, ds_core::config::MemoryMode::Auto);
    let plan = boot.plan.as_ref().expect("a total");

    // At boot: every entry no setting pins has its grant, but one no
    // collection can reach and that holds nothing, which keeps its size.
    let rows = snapshot(&state);
    for row in &rows {
        let grant = plan.grant(&row.entry).unwrap();
        let name = format!("{} {:?}", row.entry.id, row.entry.scope.collection());
        let kept = pinned(&row.entry.source)
            || matches!(grant.reason, plan::grant::Reason::Unreachable(_));
        if kept {
            assert_eq!(row.usage.capacity_bytes, row.configured_bytes, "{name}");
        } else {
            assert_eq!(row.usage.capacity_bytes, grant.bytes, "{name}");
            assert_eq!(row.planned, grant.bytes != row.configured_bytes, "{name}");
        }
    }
    let metatile = rows
        .iter()
        .find(|r| r.entry.id == "metatile_cache")
        .unwrap();
    assert_eq!(metatile.source().to_string(), "plan:auto");
    assert_eq!(metatile.configured_bytes, DEFAULT_METATILE_CACHE_MB * MIB);
    let tiles = state.wms.load().tile_cache.clone();
    let before = tiles.capacity();
    assert!(
        before > 2 * DEFAULT_METATILE_CACHE_MB * MIB,
        "{}",
        mib(before)
    );
    let block = memory_plan::changes_block(&boot).unwrap();
    assert!(
        block.contains(&format!("\n  metatile_cache 1024 MiB → {}", mib(before))),
        "{block}"
    );
    let budget = rows.iter().find(|r| r.entry.id == "render_budget").unwrap();
    assert_eq!(budget.usage.capacity_bytes, 819 * MIB, "10 % of 8 GiB");

    // Warm: 90 % full of 256 KiB tiles.
    tiles.fill_for_test("radar", (before / 10 * 9 / (256 * 1024)) as i64);
    let held = tiles.weight();
    assert!(held > before / 10 * 8, "{}", mib(held));

    std::fs::write(&config_path, format!("{server}{radar}{zarr}")).unwrap();
    crate::admin::do_reload(&state).unwrap();
    let reload = memory_plan::last().unwrap();
    let wms = state.wms.load();
    assert!(Arc::ptr_eq(&tiles, &wms.tile_cache), "the reload kept it");
    let after = tiles.capacity();
    let entry = Entry::cache("metatile_cache", Scope::Process, SizeSource::Default);
    let ideal = reload.ideal.as_ref().unwrap().grant(&entry).unwrap().bytes;
    let plan = reload.plan.as_ref().unwrap();
    let grant = plan.grant(&entry).unwrap();
    // All but a quarter of what it holds, in whole MiB.
    let kept = plan::grant::bounded(before, 0, held, None);
    assert_eq!(kept, (held - held / 4).div_ceil(MIB) * MIB);
    assert!(ideal < kept, "the plan wants more off than a quarter");
    assert_eq!(
        (grant.bytes, &grant.reason),
        (kept, &plan::grant::Reason::Held(plan::grant::Hold::Warm))
    );
    assert_eq!(after, kept, "{} → {}", mib(before), mib(after));
    // A quarter of what it held, and the little more each shard's slice
    // takes where the keys' hashes filled it unevenly.
    let evicted = held - tiles.weight();
    assert!(evicted <= held / 4 + after / 100, "{}", mib(evicted));
    let change = reload
        .changes
        .iter()
        .find(|c| c.entry.id == "metatile_cache")
        .unwrap();
    assert_eq!(
        (
            change.from_bytes,
            change.to_bytes,
            change.target_bytes,
            change.held
        ),
        (before, after, ideal, Some(memory_plan::Held::Warm))
    );
    let block = memory_plan::changes_block(&reload).unwrap();
    assert!(
        block.contains(&format!(
            "\n  metatile_cache {} → {} (held: a warm cache gives up at most 25 % of what it \
             holds at once; toward {})",
            mib(before),
            mib(after),
            mib(ideal)
        )),
        "{block}"
    );
    // The plan counts what the cache keeps: the rest gives way, and what
    // does not fit is its shortfall.
    assert!(reload.unapplied_bytes >= after - ideal);
    if plan.shortfall_bytes == 0 {
        assert!(plan.expected_bytes <= plan.pool_bytes);
    }
    // The shrink kept what fits.
    assert!(tiles.weight() <= after && tiles.weight() > after / 10 * 9);
    // The new collection's pinned cache keeps its size.
    let rows = snapshot(&state);
    let object = rows
        .iter()
        .find(|r| r.entry.id == "zarr_object_cache")
        .unwrap();
    assert_eq!(object.usage.capacity_bytes, 4096 * MIB);
    assert_eq!(object.source().to_string(), "collection:[zarr] cache_mb");
}

/// #1312 part 2: a reused GRIB engine's staged sizes in `[memory] mode =
/// "auto"`: its config's pins, and the live size, the plan's, of every
/// cache no setting pins, so the reload resizes nothing the plan sized.
/// The plan resizes its grid cache through the hook its registration
/// hands over, but never below the size where its hot share still holds a
/// 0.1° fill, its 256 MiB build size; a message cache built off stays off.
#[test]
fn a_reused_grib_engine_keeps_the_plans_sizes() {
    let config = |toml: &str| -> GribConfig {
        toml::from_str(&format!(
            "data_path = {:?}\n{toml}",
            testdata("grib-local").to_str().unwrap()
        ))
        .unwrap()
    };
    let grib = config("");
    let engine = engine_grib::GribEngine::new("kept", &grib).unwrap();
    assert_eq!(engine.resize_grid_cache(456 * MIB), 456 * MIB);
    let kept = plan_kept_grib(&grib, &engine);
    assert_eq!(kept.grid_cache_mb, Some(CacheSize::Mib(456)));
    assert_eq!(kept.effective_message_cache_mb(), 0);
    engine.apply_cache_sizes(&kept);
    assert_eq!(engine.grid_cache_metrics().capacity_bytes, 456 * MIB);
    // A pin wins.
    let pinned_grid = config("grid_cache_mb = 512\n");
    assert_eq!(
        plan_kept_grib(&pinned_grid, &engine).effective_grid_cache_mb(),
        512
    );
    // Built off, the message cache stays off; and the grid cache stops
    // where its hot share still holds a 0.1° fill.
    assert_eq!(engine.resize_message_cache(64 * MIB), 0);
    assert_eq!(engine.least_grid_cache(), 256 * MIB);
    assert_eq!(engine.resize_grid_cache(16 * MIB), 256 * MIB);
    // A pin removed from the point-index cache: the plan moves it back.
    assert_eq!(engine.resize_point_index_cache(64 * MIB), 64 * MIB);
    assert_eq!(
        plan_kept_grib(&grib, &engine).point_index_cache_mb,
        Some(CacheSize::Mib(64))
    );
    assert_eq!(engine.resize_point_index_cache(16 * MIB), 16 * MIB);
}

/// #1312 part 2: shrinks a cache cannot take in place count in the plan.
/// A sharded cache stops where its shards still hold 32 entries, and a
/// default GRIB grid cache where its hot share still holds a 0.1° fill,
/// its 256 MiB build size. Under a cut, `auto` plans each no lower than
/// that, the rest of the plan fitted around it with its shortfall what
/// does not fit; every size it plans is the one applied, and what stays
/// above the ideal plan is `unapplied_bytes`.
#[test]
fn shrinks_a_cache_cannot_take_in_place_count_in_the_plan() {
    let grib: GribConfig = toml::from_str(&format!(
        "data_path = {:?}\n",
        testdata("grib-local").to_str().unwrap()
    ))
    .unwrap();
    let engine = Arc::new(engine_grib::GribEngine::new("mp-held-grib", &grib).unwrap());
    let collection: CollectionConfig = toml::from_str(&format!(
        "id = \"mp-held-grib\"\ntitle = \"t\"\ndescription = \"d\"\nengine_type = \"grib\"\n\
         apis = [\"edr\"]\n[grib]\ndata_path = {:?}\n",
        testdata("grib-local").to_str().unwrap()
    ))
    .unwrap();
    register_grib(&collection, &engine);
    // A remote GeoTIFF collection's tile cache, sharded: 4 MiB tiles.
    let tiles = ds_cache::ByteBoundedCache::<u64, u64>::new(1024 * MIB, 4 * MIB, |_, v| *v);
    let tiles_scope = Scope::Collection {
        engine: "geotiff",
        id: "mp-held-tiles".into(),
    };
    tiles.register_sized(
        "tile_cache",
        tiles_scope.clone(),
        SizeSource::Default,
        1024 * MIB,
    );
    let config: ServerConfig = toml::from_str(&format!(
        "[server]\nhost = \"h\"\nport = 1\n\
         [[collections]]\nid = \"mp-held-tiles\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"geotiff\"\napis = [\"wms\"]\n\
         [[collections]]\nid = \"mp-held-grib\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"grib\"\napis = [\"edr\"]\n[collections.grib]\ndata_path = {:?}\n",
        testdata("grib-local").to_str().unwrap()
    ))
    .unwrap();
    let collections: HashMap<String, CollectionConfig> = config
        .collections
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    let rows = || -> Vec<Row> {
        plan::snapshot()
            .into_iter()
            .filter(|row| {
                row.entry
                    .scope
                    .collection()
                    .is_some_and(|id| id.starts_with("mp-held-"))
            })
            .collect()
    };
    let grid_least = engine.least_grid_cache();
    let tiles_least = tiles.least_capacity();
    assert_eq!(grid_least, 256 * MIB, "no lower than its build size");
    assert!(tiles_least >= 400 * MIB, "{}", mib(tiles_least));

    let before = rows();
    let report = memory_plan::report_for(
        ds_core::config::MemoryMode::Auto,
        Some(1024),
        &memory_plan::detect::Reading::default(),
        &before,
        &collections,
        ds_cache::plan::grant::Baseline::Estimated,
    );
    let (ideal, held) = (report.ideal.clone().unwrap(), report.plan.clone().unwrap());
    let grid = Entry::cache(
        "grid_cache",
        Scope::Source {
            engine: "grib",
            id: "mp-held-grib".into(),
        },
        SizeSource::Default,
    );
    let tile = Entry::cache("tile_cache", tiles_scope, SizeSource::Default);
    for (entry, least) in [(&grid, grid_least), (&tile, tiles_least)] {
        assert!(
            ideal.grant(entry).unwrap().bytes < least,
            "the ideal plan cuts it"
        );
        let g = held.grant(entry).unwrap();
        assert_eq!(g.bytes, least, "{}", entry.id);
        assert_eq!(
            g.reason,
            plan::grant::Reason::Held(plan::grant::Hold::InPlace),
            "{}",
            entry.id
        );
    }
    // The plan counts them: what does not fit is its shortfall.
    assert!(held.shortfall_bytes > ideal.shortfall_bytes);
    let r = &held.reserves;
    let needed = r.baseline_bytes()
        + r.render_bytes
        + r.read_bytes
        + held.expected_bytes
        + held.expected_bytes / 10;
    assert!(needed.abs_diff(held.total_bytes + held.shortfall_bytes) <= MIB);

    // Applied: every size is the one planned, none refused.
    let changes = memory_plan::apply(&report, &before);
    assert!(changes
        .iter()
        .all(|c| c.held != Some(memory_plan::Held::Refused)));
    assert_eq!(engine.grid_cache_metrics().capacity_bytes, grid_least);
    assert_eq!(tiles.capacity_bytes(), tiles_least);
    let report = memory_plan::Report { changes, ..report };
    let unapplied = memory_plan::unapplied(&report, &before);
    let above = |entry: &Entry, bytes: u64| bytes - ideal.grant(entry).unwrap().bytes;
    assert_eq!(
        unapplied,
        above(&grid, grid_least) + above(&tile, tiles_least)
    );
}

/// #1312 part 2: an `MC_…` variable set to something that is not a whole
/// number of MB pins its cache at its default, and the plan log warns.
#[test]
fn an_unparsable_cache_variable_pins_and_warns() {
    std::env::set_var("MC_TEST_UNPARSABLE_CACHE_MB", "2G");
    let (bytes, source) = plan::env_bytes("MC_TEST_UNPARSABLE_CACHE_MB", 512);
    assert_eq!(source, SizeSource::Env("MC_TEST_UNPARSABLE_CACHE_MB"));
    let rows = [row(
        "pvol_pixel_cache",
        Scope::Engine("odim-volume"),
        Kind::Cache,
        source,
        bytes,
    )];
    assert_eq!(
        unparsable_env(&rows),
        [
            "MC_TEST_UNPARSABLE_CACHE_MB = \"2G\" is not a whole number of MB: pvol_pixel_cache \
          keeps its default 512 MiB, pinned, so the memory plan leaves it alone"
        ]
    );
    assert!(plan::grant::pinned(&rows[0].entry.source));
}

/// #1313 acceptance: `[memory.caches]` sizes the process-wide caches and
/// budgets, over their variables and `[server]` aliases, and the plan
/// report names the key as the source; a `{ min, max }` key shows as the
/// floor and ceiling, the size in report mode the default clamped into
/// them, the plan's in auto, never outside. A reload that changes a key
/// resizes its cache in place, one that removes it gives back what the
/// variable or default says, and an unknown key rejects the reload.
///
/// Runs in a child process: the process-wide caches must be built after
/// this test's config, and `MC_PVOL_PIXEL_CACHE_MB` set first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_caches_size_the_process_wide_caches_and_a_reload_resizes_them_in_place() {
    const CHILD: &str = "MC_TEST_MEMORY_CACHES_CHILD";
    const NAME: &str = "cache_plan::tests::\
                        memory_caches_size_the_process_wide_caches_and_a_reload_resizes_them_in_place";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .env("MC_PVOL_PIXEL_CACHE_MB", "2048")
            .status()
            .unwrap();
        assert!(status.success(), "{NAME} failed in its child process");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let radar = format!(
        "[[collections]]\nid = \"radar\"\ntitle = \"t\"\ndescription = \"d\"\n\
         engine_type = \"geotiff\"\ndata_path = {:?}\napis = [\"wms\", \"edr\"]\n\
         [collections.geotiff]\nfilename_template = \"radar_%Y%m%dT%H%MZ.tif\"\n\
         parameter = \"reflectivity\"\nunit = \"dBZ\"\n",
        testdata("radar").to_str().unwrap()
    );
    let write = |memory: &str, caches: &str| {
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\nmetatile_cache_mb = 2048\n\
                 [memory]\n{memory}[memory.caches]\n{caches}{radar}"
            ),
        )
        .unwrap();
    };
    write(
        "",
        "metatile = 3072\npvol_pixel = 512\nrender_budget = 768\nstation_frame = 48\n\
         geotiff_decoded_chunk = { min = 600, max = 1200 }\n",
    );
    let state = crate::watcher::tests::build_state(&config_path);
    // Built only with a PVOL collection, which this config has none of:
    // built now, after the config, it takes its key's size.
    engine_odim::pixel_cache_metrics();
    let boot = log(&state, Occasion::Boot);
    let sized = |id: &str| {
        let rows = snapshot(&state);
        let row = rows
            .iter()
            .find(|r| r.entry.id == id)
            .unwrap_or_else(|| panic!("{id} is not in the plan"));
        (row.usage.capacity_bytes / MIB, row.source().to_string())
    };
    // The key wins over the `[server]` alias and the variable, and is the
    // source the report names.
    assert_eq!(
        sized("metatile_cache"),
        (3072, "config:[memory.caches] metatile".into())
    );
    assert_eq!(
        sized("pvol_pixel_cache"),
        (512, "config:[memory.caches] pvol_pixel".into())
    );
    assert_eq!(
        sized("render_budget"),
        (768, "config:[memory.caches] render_budget".into())
    );
    assert_eq!(
        sized("station_frame_cache"),
        (48, "config:[memory.caches] station_frame".into())
    );
    // A range: the default, 512 MiB, clamped into it, its floor and
    // ceiling in the endpoint and the log block, its grant within them.
    assert_eq!(
        sized("geotiff_decoded_chunk_cache"),
        (600, "bounds:[memory.caches] geotiff_decoded_chunk".into())
    );
    let rows = snapshot(&state);
    let memory = crate::admin::refresh_metrics(&state);
    let document = to_json(&rows, &memory, Some(&boot));
    let chunks = document["caches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "geotiff_decoded_chunk_cache")
        .unwrap();
    assert_eq!(chunks["floor_bytes"], 600 * MIB);
    assert_eq!(chunks["ceiling_bytes"], 1200 * MIB);
    let metatile = document["caches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "metatile_cache")
        .unwrap();
    assert_eq!(metatile["source"], "config:[memory.caches] metatile");
    assert_eq!(metatile["floor_bytes"], Value::Null);
    let block = render(&rows, "at boot", None, Some(&boot));
    assert!(
        block.contains(
            "bounds:[memory.caches] geotiff_decoded_chunk (floor 600 MiB, ceiling 1200 MiB)"
        ),
        "{block}"
    );
    let chunks_entry = Entry::cache(
        "geotiff_decoded_chunk_cache",
        Scope::Engine("geotiff"),
        SizeSource::Default,
    );
    let grant = boot
        .plan
        .as_ref()
        .unwrap()
        .grant(&chunks_entry)
        .unwrap()
        .bytes;
    assert!((600 * MIB..=1200 * MIB).contains(&grant), "{}", mib(grant));

    // A reload that changes the keys resizes in place: the meta-tile cache
    // keeps its warm tiles; the pixel cache is back at its variable's size
    // and the frame cache at its default, their keys removed.
    let tiles = state.wms.load().tile_cache.clone();
    tiles.fill_for_test("radar", 64);
    let held = tiles.weight();
    write(
        "",
        "metatile = 4096\nrender_budget = 512\n\
         geotiff_decoded_chunk = { min = 700, max = 1100 }\n",
    );
    crate::admin::do_reload(&state).unwrap();
    assert!(
        Arc::ptr_eq(&tiles, &state.wms.load().tile_cache),
        "in place"
    );
    assert_eq!(tiles.weight(), held, "its tiles kept");
    assert_eq!(
        sized("metatile_cache"),
        (4096, "config:[memory.caches] metatile".into())
    );
    assert_eq!(
        sized("pvol_pixel_cache"),
        (2048, "env:MC_PVOL_PIXEL_CACHE_MB".into())
    );
    assert_eq!(
        sized("render_budget"),
        (512, "config:[memory.caches] render_budget".into())
    );
    assert_eq!(ds_executor::budget::RENDER_MEMORY.capacity(), 512 * MIB);
    assert_eq!(sized("station_frame_cache"), (32, "default".into()));
    assert_eq!(
        ds_render::station_symbols::station_frame_cache_metrics().capacity_bytes,
        32 * MIB
    );
    assert_eq!(
        sized("geotiff_decoded_chunk_cache"),
        (700, "bounds:[memory.caches] geotiff_decoded_chunk".into())
    );

    // In auto, a range is the plan's to size: the meta-tile cache, which
    // the plan would grow past 2 GiB at this total, stops at its ceiling.
    write(
        "mode = \"auto\"\ntotal_mb = 8192\n",
        "metatile = { min = 512, max = 1536 }\n",
    );
    crate::admin::do_reload(&state).unwrap();
    let auto = memory_plan::last().unwrap();
    let entry = Entry::cache("metatile_cache", Scope::Process, SizeSource::Default);
    let ideal = auto.ideal.as_ref().unwrap().grant(&entry).unwrap();
    assert_eq!(ideal.bytes, 1536 * MIB, "{}", ideal.reason);
    assert_eq!(sized("metatile_cache"), (1536, "plan:auto".into()));
    let rows = snapshot(&state);
    let row = rows
        .iter()
        .find(|r| r.entry.id == "metatile_cache")
        .unwrap();
    assert_eq!(
        row.configured_bytes,
        1024 * MIB,
        "the default, within the range"
    );
    assert_eq!(
        row.entry.source.bounds(),
        Some(plan::Bounds::mib(512, 1536))
    );

    // An unknown key rejects the reload, naming it.
    write("", "metatil = 1\n");
    let Err(crate::admin::ReloadError::ConfigRead(error)) = crate::admin::do_reload(&state) else {
        panic!("the reload was not rejected");
    };
    assert!(
        error.contains("unknown key metatil; the keys are"),
        "{error}"
    );
    assert_eq!(sized("metatile_cache").0, 1536, "the live state kept");
}

/// #1313 review: a reload that raises `[memory.caches] station_grid`
/// loads the station grid its old size failed, on that reload, checked
/// against the size the reload gives the cache; one that lowers it below a
/// grid fails the grid with the new size rather than shrinking the cache
/// under it; and a rejected reload leaves the staged keys, the accepted
/// ones and every live size as they were.
///
/// Runs in a child process: the grid cache is process-wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_raising_station_grid_loads_its_collection() {
    const CHILD: &str = "MC_TEST_STATION_GRID_KEY_CHILD";
    const NAME: &str = "cache_plan::tests::a_reload_raising_station_grid_loads_its_collection";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{NAME} failed in its child process");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let write = |mb: u64, csv: &str| {
        std::fs::write(
            &config_path,
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
                 [memory.caches]\nstation_grid = {mb}\n\
                 [[collections]]\nid = \"weather\"\ntitle = \"w\"\ndescription = \"d\"\n\
                 engine_type = \"csv\"\ndata_path = {csv:?}\napis = [\"features\"]\n\
                 [[collections]]\nid = \"grid\"\ntitle = \"g\"\ndescription = \"d\"\n\
                 engine_type = \"station-grid\"\napis = [\"edr\", \"wms\"]\n\
                 [collections.station_grid]\nsource = \"weather\"\n\
                 parameters = [\"temperature\"]\n\
                 grid = {{ bbox = [19.0, 59.0, 25.0, 63.0], resolution = 0.005 }}\n\
                 search_radius_km = 60\ncadence = \"PT1H\"\nprecompute = 1\n"
            ),
        )
        .unwrap();
    };
    let csv = testdata("weather.csv").to_str().unwrap().to_string();
    let grid = |state: &crate::admin::AdminState| {
        state
            .health
            .read()
            .unwrap()
            .iter()
            .find(|h| h.id == "grid")
            .map(|h| (h.status, h.error.clone().unwrap_or_default()))
            .unwrap()
    };
    let capacity = || engine_station_grid::cache_metrics().capacity_bytes / MIB;
    use crate::admin::CollectionStatus;

    // 1200 × 800 cells, 3.7 MiB: more than 1 MiB holds.
    write(1, &csv);
    let state = crate::watcher::tests::build_state(&config_path);
    let (status, error) = grid(&state);
    assert_eq!(status, CollectionStatus::Failed);
    assert!(error.contains("more than the 1 MiB grid cache"), "{error}");

    write(64, &csv);
    crate::admin::do_reload(&state).unwrap();
    assert_eq!(
        grid(&state).0,
        CollectionStatus::Ready,
        "on the reload that raises it"
    );
    assert_eq!(capacity(), 64);

    // A rejected reload, every collection failing, with another key.
    write(128, "/nonexistent/weather.csv");
    assert!(matches!(
        crate::admin::do_reload(&state),
        Err(crate::admin::ReloadError::NoReadyCollections { .. })
    ));
    assert_eq!(capacity(), 64, "the live size kept");
    assert_eq!(
        plan::keys::pending_bytes("station_grid", 64 * MIB),
        64 * MIB,
        "nothing left staged"
    );
    assert_eq!(
        plan::env_size("MC_STATION_GRID_CACHE_MB", 256),
        (64, SizeSource::Config("[memory.caches] station_grid")),
        "the accepted key kept"
    );
    assert_eq!(grid(&state).0, CollectionStatus::Ready);

    // Lowered below the grid: built again and failed, the cache shrunk.
    write(2, &csv);
    crate::admin::do_reload(&state).unwrap();
    let (status, error) = grid(&state);
    assert_eq!(status, CollectionStatus::Failed);
    assert!(error.contains("more than the 2 MiB grid cache"), "{error}");
}

/// #1313 review round 2: a reload on a server without a station grid
/// builds no station-grid cache or budget: they do not enter the plan as
/// unreachable entries.
///
/// Runs in a child process: the station-grid statics must be this test's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_builds_no_station_grid_statics() {
    const CHILD: &str = "MC_TEST_NO_STATION_GRID_CHILD";
    const NAME: &str = "cache_plan::tests::a_reload_builds_no_station_grid_statics";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{NAME} failed in its child process");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nhost = \"127.0.0.1\"\nport = 8000\n\
             [memory.caches]\nstation_grid = 64\n\
             [[collections]]\nid = \"weather\"\ntitle = \"w\"\ndescription = \"d\"\n\
             engine_type = \"csv\"\ndata_path = {:?}\napis = [\"features\"]\n",
            testdata("weather.csv").to_str().unwrap()
        ),
    )
    .unwrap();
    let state = crate::watcher::tests::build_state(&config_path);
    let station_grid = |state: &crate::admin::AdminState| -> Vec<&'static str> {
        snapshot(state)
            .iter()
            .map(|r| r.entry.id)
            .filter(|id| id.starts_with("station_grid"))
            .collect()
    };
    assert!(station_grid(&state).is_empty());
    crate::admin::do_reload(&state).unwrap();
    assert!(
        station_grid(&state).is_empty(),
        "{:?}",
        station_grid(&state)
    );
}
