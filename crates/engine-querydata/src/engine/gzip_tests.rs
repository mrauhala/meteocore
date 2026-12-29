//! Compressed runs (#39): a `.sqd.gz` or `.sqd.bz2` answers as its plain
//! file does, is unpacked once per version, and is watched by its compressed
//! file.

use super::wind_tests::KENYA;
use super::*;
use crate::parse::tests::packed;

const T2M: &str = "2 Metre Temperature (2t)";

fn fixture() -> Vec<u8> {
    let (dir, file) = KENYA;
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata")
        .join(dir)
        .join(file);
    std::fs::read(source).unwrap()
}

fn gzipped(bytes: &[u8]) -> Vec<u8> {
    packed(bytes, Packing::Gzip)
}

/// Put `bytes` at `path` as a publisher does: written aside, then renamed.
fn publish(path: &Path, bytes: &[u8]) {
    let staged = path.with_file_name(".staged");
    std::fs::write(&staged, bytes).unwrap();
    std::fs::rename(&staged, path).unwrap();
}

fn engine(dir: &Path) -> QueryDataEngine {
    QueryDataEngine::new(dir, "gz", Some(T2M), 30, 4).unwrap()
}

/// A map's and a position query's values.
fn answers(engine: &QueryDataEngine) -> (Vec<Option<f64>>, Vec<Option<f64>>) {
    let map = engine
        .get_raster_tile(
            [35.0, -4.0, 40.0, 4.0],
            16,
            16,
            None,
            &OutputCrs::Wgs84,
            None,
            None,
            None,
        )
        .unwrap();
    let CoverageResponse::Single(point) = engine
        .query_position("POINT(36.8 -1.3)", None, Some(&[T2M.into()]), None, None)
        .unwrap()
    else {
        panic!("expected one coverage");
    };
    (
        map.values.iter_values().collect(),
        point.ranges[T2M].values.clone(),
    )
}

#[test]
fn a_compressed_run_answers_as_its_plain_file() {
    let bytes = fixture();
    let plain = tempfile::tempdir().unwrap();
    std::fs::write(plain.path().join("run.sqd"), &bytes).unwrap();
    let plain = engine(plain.path());
    for (name, packing) in [
        ("run.SQD.GZ", Packing::Gzip),
        ("run.SQD.BZ2", Packing::Bzip2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), packed(&bytes, packing)).unwrap();
        let engine = engine(dir.path());
        assert_eq!(answers(&engine), answers(&plain), "{name}");
        assert_eq!(engine.newest_time(), plain.newest_time(), "{name}");
    }
}

/// The plain file wins over a compressed one, gzip over bzip2; a hidden or partial name is no
/// run.
#[test]
fn a_compressed_run_is_listed_unless_its_plain_file_is() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "a.sqd.gz",
        "b.sqd",
        "b.sqd.gz",
        ".c.sqd.gz",
        "d.sqd.gz.part",
        "e.gz",
        "f.sqd.bz2",
        "g.sqd.bz2",
        "g.sqd.gz",
        "h.sqd",
        "h.sqd.bz2",
        "h.sqd.gz",
        "i.bz2",
    ] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    let names: Vec<String> = list_sqd_files(dir.path())
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        ["a.sqd.gz", "b.sqd", "f.sqd.bz2", "g.sqd.gz", "h.sqd"]
    );
}

/// A poll keeps an unchanged compressed run without unpacking it again, and
/// loads a replaced one.
#[test]
fn a_poll_watches_the_compressed_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.sqd.gz");
    let bytes = fixture();
    publish(&path, &gzipped(&bytes));
    let engine = engine(dir.path());
    let first = engine.latest_data().unwrap();
    engine.poll_once();
    assert!(Arc::ptr_eq(&first, &engine.latest_data().unwrap()));

    // The same run republished: the unpacked length and header are the same,
    // only the compressed file differs.
    publish(
        &path,
        &[gzipped(&bytes[..100]), gzipped(&bytes[100..])].concat(),
    );
    engine.poll_once();
    let second = engine.latest_data().unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(second.origin_time, first.origin_time);
}

/// The same for bzip2, and a gzip copy published beside it takes over.
#[test]
fn a_poll_watches_a_bzip2_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.sqd.bz2");
    let bytes = fixture();
    let bzip2 = |bytes: &[u8]| packed(bytes, Packing::Bzip2);
    publish(&path, &bzip2(&bytes));
    let engine = engine(dir.path());
    let first = engine.latest_data().unwrap();
    engine.poll_once();
    assert!(Arc::ptr_eq(&first, &engine.latest_data().unwrap()));

    publish(
        &path,
        &[bzip2(&bytes[..100]), bzip2(&bytes[100..])].concat(),
    );
    engine.poll_once();
    assert!(!Arc::ptr_eq(&first, &engine.latest_data().unwrap()));

    let gzip = dir.path().join("run.sqd.gz");
    publish(&gzip, &gzipped(&bytes));
    engine.poll_once();
    assert_eq!(engine.runs.load().latest().unwrap().path, gzip);
}

/// A compressed file that does not load is not unpacked again every poll,
/// only once it changes; the runs already loaded stay.
#[test]
fn a_damaged_compressed_run_is_tried_again_only_once_it_changes() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = fixture();
    publish(&dir.path().join("1.sqd"), &bytes);
    let engine = engine(dir.path());
    let damaged = dir.path().join("2.sqd.gz");
    let packed = gzipped(&bytes);
    publish(&damaged, &packed[..packed.len() / 2]);

    let refused = || engine.refused.lock().unwrap().clone();
    engine.poll_once();
    let version = FileVersion::of(&std::fs::metadata(&damaged).unwrap());
    assert_eq!(refused(), Refused::from([(damaged.clone(), version)]));
    assert!(engine.has_data());

    // Skipped: with the version it was refused at, even a good file is not
    // opened, which is what shows that this one is not.
    let good = dir.path().join("3.sqd.gz");
    publish(&good, &packed);
    let good_version = FileVersion::of(&std::fs::metadata(&good).unwrap());
    engine
        .refused
        .lock()
        .unwrap()
        .insert(good.clone(), good_version);
    engine.poll_once();
    let path = || engine.runs.load().latest().unwrap().path.clone();
    assert_eq!(path(), dir.path().join("1.sqd"));

    // Changed, it is read; the names no longer listed are forgotten.
    publish(
        &good,
        &[gzipped(&bytes[..9]), gzipped(&bytes[9..])].concat(),
    );
    std::fs::remove_file(&damaged).unwrap();
    engine.poll_once();
    assert_eq!(path(), good);
    assert_eq!(refused(), Refused::new());
}
