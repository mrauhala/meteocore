//! #34: a configured `band` the files do not have. Read as an index into
//! the interleaved samples, it answered a one-band file's next pixel.

use std::path::Path;

use ds_core::map_engine::{MapEngine, OutputCrs};
use ds_storage::object_store::{memory::InMemory, ObjectStoreExt};
use ds_storage::DataStore;

use crate::area_tests::{geographic, write_levels, Level, Samples, TempDir, TILE};
use crate::reader::{self, DataSource, TiffMetadata};
use crate::GeoTiffEngine;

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
