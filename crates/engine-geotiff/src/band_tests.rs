//! #34: a configured `band` the files do not have. Read as an index into
//! the interleaved samples, it answered a one-band file's next pixel. And the
//! band read from every layout GDAL writes: bands in planes of their own, the
//! horizontal predictor, big-endian samples; local files and range reads.

use std::path::Path;

use ds_core::edr_engine::EdrEngine;
use ds_core::map_engine::{MapEngine, OutputCrs, RasterTile};
use ds_core::model::CoverageResponse;
use ds_storage::object_store::{memory::InMemory, ObjectStoreExt};
use ds_storage::DataStore;

use crate::area_tests::{geographic, write_levels, Level, Samples, TempDir, TILE};
use crate::reader::{self, DataSource, TiffMetadata};
use crate::{cache, prewarm, GeoTiffEngine};

const ONE_BAND: &str = "band_20261108T1200Z.tif";
const TWO_BANDS: &str = "band_20261108T1205Z.tif";

fn config(band: u32) -> ds_core::config::GeoTiffConfig {
    serde_json::from_value(serde_json::json!({
        "filename_template": "band_%Y%m%dT%H%MZ.tif", "parameter": "value", "unit": "1",
        "band": band
    }))
    .unwrap()
}

/// A one-band byte file of one tile, 0–10°E and 50–60°N, its pixels their
/// column.
fn write_one_band(path: &Path) {
    let samples = Samples::U8((0..TILE * TILE).map(|i| (i % TILE) as u8).collect());
    let dims = (TILE, TILE);
    let level = Level { dims, samples };
    write_levels(path, &geographic(), (0.0, 60.0), 10.0 / 64.0, &[level]);
}

/// A two-band file on the same grid, band 1 its pixels' column and band 2
/// 100 more: a float32 file whose tags then call each pixel's four bytes two
/// `u16` samples.
fn write_two_bands(path: &Path) {
    let pixel = |i: u32| f32::from_bits((i % TILE) | (i % TILE + 100) << 16);
    let samples = Samples::F32((0..TILE * TILE).map(pixel).collect());
    let dims = (TILE, TILE);
    let level = Level { dims, samples };
    write_levels(path, &geographic(), (0.0, 60.0), 10.0 / 64.0, &[level]);
    let mut tiff = std::fs::read(path).unwrap();
    for (tag, from, to) in [(258u16, 32u16, 16u16), (277, 1, 2), (339, 3, 1)] {
        let entry = |value: u16| {
            let mut entry = tag.to_le_bytes().to_vec();
            entry.extend_from_slice(&3u16.to_le_bytes());
            entry.extend_from_slice(&1u32.to_le_bytes());
            entry.extend_from_slice(&value.to_le_bytes());
            entry
        };
        let old = entry(from);
        let at = tiff.windows(old.len()).position(|w| w == old).unwrap();
        tiff[at..at + old.len()].copy_from_slice(&entry(to));
    }
    std::fs::write(path, tiff).unwrap();
}

fn times(engine: &GeoTiffEngine) -> Vec<String> {
    let times = &engine.raster_info().times;
    times.iter().map(|t| t.format("%H%M").to_string()).collect()
}

#[test]
fn a_band_no_file_has_is_a_load_error() {
    let dir = TempDir::new("no-band");
    write_one_band(&dir.0.join(ONE_BAND));
    let path = dir.0.to_str();
    assert!(GeoTiffEngine::new("bands", path, &config(1)).is_ok());

    let error = GeoTiffEngine::new("bands", path, &config(2)).err();
    let error = error.expect("a load error").to_string();
    assert!(error.contains("band = 2"), "{error}");
    assert!(error.contains(ONE_BAND), "{error}");
    assert!(error.contains("1 band"), "{error}");

    // An empty directory says nothing of the band: files may come later.
    let empty = TempDir::new("no-files");
    assert!(GeoTiffEngine::new("bands", empty.0.to_str(), &config(2)).is_ok());
}

/// Among files that have the band, one without it is skipped, as a file
/// that does not parse is.
#[test]
fn a_file_without_the_band_is_skipped() {
    let dir = TempDir::new("mixed-bands");
    write_one_band(&dir.0.join(ONE_BAND));
    write_two_bands(&dir.0.join(TWO_BANDS));
    let engine = |band| GeoTiffEngine::new("bands", dir.0.to_str(), &config(band)).unwrap();
    assert_eq!(times(&engine(1)), ["1200", "1205"]);
    let second = engine(2);
    assert_eq!(times(&second), ["1205"]);
    // Nor does a later poll take it in.
    for _ in 0..4 {
        second.poll_once();
    }
    assert_eq!(times(&second), ["1205"]);
}

/// The scan of an object store checks the headers it reads anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_file_without_the_band_is_skipped() {
    let dir = TempDir::new("remote-bands");
    write_one_band(&dir.0.join(ONE_BAND));
    write_two_bands(&dir.0.join(TWO_BANDS));
    let store = InMemory::new();
    for name in [ONE_BAND, TWO_BANDS] {
        let bytes = std::fs::read(dir.0.join(name)).unwrap();
        let key = format!("d/{name}");
        store.put(&key.as_str().into(), bytes.into()).await.unwrap();
    }
    let store = DataStore::new(std::sync::Arc::new(store));
    let engine =
        |band| GeoTiffEngine::remote_for_test("bands", &config(band), store.clone(), "d").unwrap();
    assert_eq!(times(&engine(1)), ["1200", "1205"]);
    assert_eq!(times(&engine(2)), ["1205"]);
}

/// A STAC item is catalogued before its header is read, so a read may meet
/// a file without the band: it is nodata, never another pixel's value.
#[test]
fn a_read_of_a_missing_band_is_nodata() {
    let dir = TempDir::new("read-no-band");
    let path = dir.0.join(ONE_BAND);
    write_one_band(&path);
    let source = DataSource::from_path(&path);
    let metadata = TiffMetadata::from_source(&source).unwrap();
    let pixel = |m: &_, band| reader::read_pixel(&source, m, 3, 3, None, &path, band).unwrap();
    assert_eq!(pixel(&metadata, 0), Some(3.0));
    assert_eq!(pixel(&metadata, 1), None);
    let map = reader::read_bbox_map(&source, &metadata, 0, 0, 9, 9, None, &path, 1).unwrap();
    assert!(map.iter().all(|v| v.is_nan()), "{map:?}");
    // The byte path leaves it to the read above.
    let bytes = |band| reader::read_bbox_u8(&source, &metadata, None, 0, 0, 9, 9, band).unwrap();
    assert!(bytes(0).is_some() && bytes(1).is_none());
}

/// The band a file does have is the one read, by position and by map.
#[test]
fn the_second_band_is_read() {
    let dir = TempDir::new("second-band");
    write_two_bands(&dir.0.join(TWO_BANDS));
    // The centre of column 32, by position and in a map of the whole file.
    let lon = 32.5 * 10.0 / 64.0;
    for (band, value) in [(1, 32.0), (2, 132.0)] {
        let engine = GeoTiffEngine::new("bands", dir.0.to_str(), &config(band)).unwrap();
        let point = engine.query_point(55.0, lon, None, None).unwrap();
        assert_eq!(point.ranges["value"].values, [Some(value)]);
        let bbox = [0.0, 50.0, 10.0, 60.0];
        let tile = engine
            .get_raster_tile(bbox, 64, 64, None, &OutputCrs::Wgs84, None, None, None)
            .unwrap();
        assert_eq!(tile.values.value_at(32), Some(value));
    }
}

/// The files `tests/fixtures/bands/generate.sh` writes: name, bands, and the
/// factor of their values.
const LAYOUTS: [(&str, u32, f64); 9] = [
    ("uint8-band-p1-le", 2, 1.0),
    ("uint8-band-p2-le", 2, 1.0),
    ("uint8-pixel-p2-le", 2, 1.0),
    ("uint16-one-p2-le", 1, 301.0),
    ("uint16-band-p2-le", 2, 301.0),
    ("uint16-band-p2-be", 2, 301.0),
    ("uint16-pixel-p2-be", 2, 301.0),
    ("float32-band-p1-le", 2, 1.5),
    ("float32-pixel-p2-le", 2, 1.5),
];
const LAYOUT_DIR: &str = "tests/fixtures/bands";

/// The value the generator gave `band` at a full-resolution pixel.
fn generated(col: usize, row: usize, band: u32, factor: f64) -> f64 {
    ((7 * col + 13 * row + 91 * (band as usize - 1)) % 200 + 1) as f64 * factor
}

/// The collection over one fixture: its local file, and the same bytes in an
/// object store read by range. A nodata value no pixel holds sends local
/// bytes through the byte path.
async fn layout_engines(name: &str, band: u32) -> [(&'static str, GeoTiffEngine); 2] {
    let config: ds_core::config::GeoTiffConfig = serde_json::from_value(serde_json::json!({
        "filename_template": format!("{name}_%Y%m%dT%H%MZ.tif"), "parameter": "value",
        "unit": "1", "band": band, "nodata": 254
    }))
    .unwrap();
    let file = format!("{name}_20261108T1200Z.tif");
    let bytes = std::fs::read(Path::new(LAYOUT_DIR).join(&file)).unwrap();
    let store = InMemory::new();
    let key = format!("d/{file}");
    store.put(&key.as_str().into(), bytes.into()).await.unwrap();
    let store = DataStore::new(std::sync::Arc::new(store));
    let local = GeoTiffEngine::new(name, Some(LAYOUT_DIR), &config).unwrap();
    let remote = GeoTiffEngine::remote_for_test(name, &config, store, "d").unwrap();
    let catalog = remote.catalog.load();
    let source = catalog.entries.values().next().unwrap().source().unwrap();
    assert!(matches!(**source, DataSource::Remote { .. }), "{source:?}");
    [("local", local), ("by range", remote)]
}

/// A map of the whole fixture, `step` full-resolution pixels a map pixel,
/// draws each one's top-left source pixel.
fn assert_map(tile: &RasterTile, step: usize, expected: impl Fn(usize, usize) -> f64, what: &str) {
    let width = 100 / step;
    for i in 0..width * (70 / step) {
        let (col, row) = (i % width, i / width);
        let want = expected(col * step, row * step);
        assert_eq!(tile.values.value_at(i), Some(want), "{what} {col},{row}");
    }
}

/// Each band of each layout, by position, area and map at full resolution
/// and from the overview, over tiles clipped on both edges.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_layout_answers_the_configured_band() {
    for (name, bands, factor) in LAYOUTS {
        for band in 1..=bands {
            for (source, engine) in layout_engines(name, band).await {
                let what = format!("{name} band {band} {source}");
                let expected = |col, row| generated(col, row, band, factor);

                for (col, row) in [(3, 5), (70, 5), (3, 66), (99, 69)] {
                    let (lon, lat) = (col as f64 * 0.1 + 0.05, 60.0 - row as f64 * 0.1 - 0.05);
                    let point = engine.query_point(lat, lon, None, None).unwrap();
                    let value = point.ranges["value"].values[0];
                    assert_eq!(value, Some(expected(col, row)), "{what} {col},{row}");
                }

                // Columns 60 to 69, rows 60 to 65: the corner of four tiles.
                let ring = "POLYGON((6.01 53.41,6.99 53.41,6.99 53.99,6.01 53.99,6.01 53.41))";
                let area = engine.query_area(ring, None, None, None, None).unwrap();
                let CoverageResponse::Single(area) = area else {
                    panic!("one coverage");
                };
                let mut answered = area.ranges["value"].values.clone();
                let mut wanted: Vec<_> = (60..66)
                    .flat_map(|row| (60..70).map(move |col| Some(expected(col, row))))
                    .collect();
                // Whichever way the answer's y axis runs.
                answered.sort_by(|a, b| a.partial_cmp(b).unwrap());
                wanted.sort_by(|a, b| a.partial_cmp(b).unwrap());
                assert_eq!(answered, wanted, "{what} area");

                for step in [1, 2] {
                    let size = (100 / step as u32, 70 / step as u32);
                    let bbox = [0.0, 53.0, 10.0, 60.0];
                    let tile = engine
                        .get_raster_tile(
                            bbox,
                            size.0,
                            size.1,
                            None,
                            &OutputCrs::Wgs84,
                            None,
                            None,
                            None,
                        )
                        .unwrap();
                    assert_map(&tile, step, expected, &format!("{what} map 1:{step}"));
                }
            }
        }
    }
}

/// The pre-warm of a file with its bands in planes fetches the configured
/// band's tiles alone, and the views after it find every one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prewarm_reads_the_configured_bands_plane() {
    let mut warmed_bytes = Vec::new();
    for band in [1, 2] {
        let [_, (_, engine)] = layout_engines("uint16-band-p2-le", band).await;
        let catalog = engine.catalog.load();
        let entry = catalog.entries.values().next().unwrap();
        let (metadata, source) = (entry.metadata().unwrap(), entry.source().unwrap());
        let cache = cache::SourceTileCache::new(1024 * 1024);
        let plan = |cap| {
            prewarm::plan_frame(
                &entry.path,
                metadata,
                source,
                engine.band_index,
                &cache,
                cap,
            )
        };
        let budget = std::time::Duration::from_secs(60);
        let warmed = prewarm::warm(&[plan(usize::MAX).unwrap()], &cache, budget, || false).await;
        // Four tiles of the full resolution, one of the overview.
        assert_eq!((warmed.tiles, warmed.failed), (5, 0));
        warmed_bytes.push(warmed.bytes);

        let (hits, misses) = cache.stats();
        let read = |col, row| {
            let index = engine.band_index;
            reader::read_pixel(source, metadata, col, row, Some(&cache), &entry.path, index)
        };
        for (col, row) in [(3, 5), (70, 5), (3, 66), (99, 69)] {
            let value = generated(col as usize, row as usize, band, 301.0);
            assert_eq!(read(col, row).unwrap(), Some(value));
        }
        assert_eq!(cache.stats(), (hits + 4, misses));
    }
    let file = std::fs::metadata("tests/fixtures/bands/uint16-band-p2-le_20261108T1200Z.tif");
    assert!((warmed_bytes[0] + warmed_bytes[1]) as u64 <= file.unwrap().len());
}
