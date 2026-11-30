//! Coordinate variables are read within caps: their size checked from
//! metadata, each stored chunk's size as its store states it before the
//! read, and their chunks decoded with the bounded codecs. Nothing is
//! reserved from the read budget, so a full one never fails a build.
use std::borrow::Cow;
use std::io::Write as _;
use std::path::Path;

use zarrs::array::codec::api::BytesToBytesCodecTraits as _;
use zarrs::array::codec::{BloscCodec, BloscCompressor, BloscShuffleMode};

use super::*;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/zarr-era5-t2m");

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for item in std::fs::read_dir(from).unwrap() {
        let item = item.unwrap();
        let dest = to.join(item.file_name());
        if item.file_type().unwrap().is_dir() {
            copy_tree(&item.path(), &dest);
        } else {
            std::fs::copy(item.path(), dest).unwrap();
        }
    }
}

/// A copy of the fixture with `edit` applied to one coordinate's `zarr.json`.
fn fixture_with(dir: &Path, coordinate: &str, edit: impl FnOnce(&mut serde_json::Value)) {
    copy_tree(Path::new(FIXTURE), dir);
    let path = dir.join(coordinate).join("zarr.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut metadata);
    std::fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
}

fn build_in(dir: &Path, budget: Arc<Budget>) -> Result<Catalog, DataServerError> {
    let config = ds_core::config::ZarrConfig::auto_local(dir.to_string_lossy().into());
    build_with_codec_setup(
        Arc::new(EngineStore::plain(
            crate::build_store("coordinates", &config).unwrap(),
        )),
        "coordinates",
        None,
        Arc::new(DecodedCache::new(0)),
        budget,
        crate::codec_limits::bounded_array,
    )
}

fn build_dir(dir: &Path) -> Result<Catalog, DataServerError> {
    build_in(dir, Arc::new(Budget::new(ds_cache::MIB)))
}

fn engine_error(result: Result<Catalog, DataServerError>) -> String {
    match result {
        Err(DataServerError::Engine(message)) => message,
        Err(other) => panic!("expected an Engine error, got {other:?}"),
        Ok(_) => panic!("expected an Engine error, the catalog built"),
    }
}

#[test]
fn coordinate_chunks_decode_through_the_bounded_codecs() {
    let raw = std::fs::read(Path::new(FIXTURE).join("lat/c/0")).unwrap();
    assert_eq!(raw.len(), 12 * 8, "twelve float64 latitudes");
    let gzip = |bytes: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    };
    let with_gzip = |dir: &Path, payload: &[u8]| {
        fixture_with(dir, "lat", |metadata| {
            metadata["codecs"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"name": "gzip", "configuration": {"level": 1}}));
        });
        std::fs::write(dir.join("lat/c/0"), gzip(payload)).unwrap();
    };

    // A gzip chunk decoding to its declared size reads as before.
    let dir = tempfile::tempdir().unwrap();
    with_gzip(dir.path(), &raw);
    let original = build_dir(Path::new(FIXTURE)).unwrap();
    assert_eq!(build_dir(dir.path()).unwrap().lats, original.lats);

    // One decoding to a single value more is refused by the bounded gzip
    // read, which stops at the declared size.
    let dir = tempfile::tempdir().unwrap();
    with_gzip(dir.path(), &[&raw[..], &[0; 8]].concat());
    let message = engine_error(build_dir(dir.path()));
    assert!(
        message.contains("decoded payload exceeds its declared bound"),
        "{message}"
    );

    // A Blosc frame of another size is refused from its header, before
    // c-blosc decodes it.
    let dir = tempfile::tempdir().unwrap();
    fixture_with(dir.path(), "lat", |metadata| {
        metadata["codecs"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": "blosc",
                "configuration": {
                    "cname": "lz4", "clevel": 1, "shuffle": "shuffle", "typesize": 8, "blocksize": 0
                }
            }));
    });
    let frame = BloscCodec::new(
        BloscCompressor::LZ4,
        1.try_into().unwrap(),
        None,
        BloscShuffleMode::Shuffle,
        Some(8),
    )
    .unwrap()
    .encode(
        Cow::Owned([&raw[..], &[0; 8]].concat()),
        &single_threaded_opts(),
    )
    .unwrap();
    std::fs::write(dir.path().join("lat/c/0"), frame).unwrap();
    let message = engine_error(build_dir(dir.path()));
    assert!(
        message.contains("Blosc output does not match its declared representation"),
        "{message}"
    );
}

#[test]
fn coordinate_sizes_are_checked_from_metadata_before_a_read() {
    let past_cap = MAX_COORDINATE_VALUES + 1;
    // An axis past the cap, in one chunk of that size.
    let dir = tempfile::tempdir().unwrap();
    fixture_with(dir.path(), "lat", |metadata| {
        metadata["shape"] = serde_json::json!([past_cap]);
        metadata["chunk_grid"]["configuration"]["chunk_shape"] = serde_json::json!([past_cap]);
    });
    let message = engine_error(build_dir(dir.path()));
    assert_eq!(
        message,
        format!(
            "coordinate variable 'lat' has more than the {MAX_COORDINATE_VALUES} values a \
             coordinate may hold"
        )
    );

    // Twelve values, stored in a chunk declared past the cap: decoding the
    // chunk would take its full declared size.
    let dir = tempfile::tempdir().unwrap();
    fixture_with(dir.path(), "lat", |metadata| {
        metadata["chunk_grid"]["configuration"]["chunk_shape"] = serde_json::json!([past_cap]);
    });
    let message = engine_error(build_dir(dir.path()));
    assert_eq!(
        message,
        format!(
            "coordinate variable 'lat' is stored in chunks of more than the \
             {MAX_COORDINATE_VALUES} values a coordinate may hold"
        )
    );

    // A chunk at the cap passes the check: it is read for the twelve
    // values the array covers.
    let dir = tempfile::tempdir().unwrap();
    fixture_with(dir.path(), "lat", |metadata| {
        metadata["chunk_grid"]["configuration"]["chunk_shape"] =
            serde_json::json!([MAX_COORDINATE_VALUES]);
    });
    assert_eq!(build_dir(dir.path()).unwrap().lats.len(), 12);
}

#[test]
fn coordinate_chunks_past_their_stored_cap_are_refused_before_their_read() {
    // A sparse file: its size is stated, and none of it is written or read.
    let dir = tempfile::tempdir().unwrap();
    copy_tree(Path::new(FIXTURE), dir.path());
    let past_cap = MAX_COORDINATE_CHUNK_BYTES + 1;
    std::fs::File::create(dir.path().join("lat/c/0"))
        .unwrap()
        .set_len(past_cap)
        .unwrap();
    let message = engine_error(build_dir(dir.path()));
    assert!(
        message.contains(&format!(
            "holds {past_cap} bytes, more than the {MAX_COORDINATE_CHUNK_BYTES} this read accepts"
        )),
        "{message}"
    );
}

#[test]
fn a_catalog_builds_with_no_room_in_the_read_budget() {
    let budget = Arc::new(Budget::new(0));
    let catalog = build_in(Path::new(FIXTURE), budget.clone()).unwrap();
    assert_eq!((catalog.lats.len(), catalog.lons.len()), (12, 16));
    assert_eq!(
        budget.metrics(),
        (0, 0, 0),
        "nothing reserved, nothing refused"
    );
}
