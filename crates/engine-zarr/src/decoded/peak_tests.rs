//! What a whole variable read reserves, from its source window to its last
//! chunk, against what it allocates: every codec chain the engine reads, in
//! chunks down to a few hundred bytes, on the plain path and the Icechunk one.
use super::*;
use zarrs::array::codec::api::ArrayToBytesCodecTraits;
use zarrs::array::codec::{BytesCodec, Crc32cCodec};

/// One array of 2 x 2 chunks of `chunk`.
struct Case {
    chunk: [u64; 3],
    /// Inner chunks of a shard, then of a shard nested in it.
    shards: Vec<[u64; 3]>,
    inner: Codecs,
    outer: Codecs,
    field: Field,
}

fn compressor(kind: BloscCompressor) -> Codecs {
    vec![Arc::new(
        BloscCodec::new(
            kind,
            5.try_into().unwrap(),
            None,
            BloscShuffleMode::Shuffle,
            Some(4),
        )
        .unwrap(),
    )]
}

fn gzip() -> Codecs {
    vec![Arc::new(GzipCodec::new(1).unwrap())]
}

fn zstd() -> Codecs {
    vec![Arc::new(crate::codec_limits::ZstdCodec::new(1, false))]
}

fn build(dir: &std::path::Path, case: &Case) -> Arc<EngineStore> {
    let mut codec: Arc<dyn ArrayToBytesCodecTraits> = Arc::new(BytesCodec::little());
    let mut within = case.inner.clone();
    for shape in case.shards.iter().rev() {
        let shape = shape.map(|n| n.try_into().unwrap()).to_vec();
        codec = Arc::new(
            ShardingCodecBuilder::new(shape, &data_type::float32())
                .array_to_bytes_codec(codec)
                .bytes_to_bytes_codecs(std::mem::take(&mut within))
                .build(),
        );
    }
    let outer = if case.shards.is_empty() {
        within
    } else {
        case.outer.clone()
    };
    let [t, y, x] = case.chunk;
    let writer = ArrayBuilder::new(
        vec![t, 2 * y, 2 * x],
        case.chunk.to_vec(),
        data_type::float32(),
        f32::NAN,
    )
    .array_to_bytes_codec(codec)
    .bytes_to_bytes_codecs(outer)
    .build(Arc::new(FilesystemStore::new(dir).unwrap()), "/a")
    .unwrap();
    writer.store_metadata().unwrap();
    let mut state = 1u32;
    let values: Vec<f32> = (0..writer.subset_all().num_elements())
        .map(|n| match case.field {
            Field::Smooth => (n / 32) as f32 * 0.25,
            Field::Noise => {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                f32::from_bits(state >> 2)
            }
            Field::Constant => 1.0,
        })
        .collect();
    writer
        .store_array_subset_opt(
            &writer.subset_all(),
            values,
            &crate::catalog::single_threaded_opts(),
        )
        .unwrap();
    Arc::new(EngineStore::new(writer.storage()))
}

/// Reserved and held, for one read of `subset` as a catalog makes it.
///
/// Storage sees only the outermost frames, so `hidden` is what the C codec of
/// an inner stage allocates at least.
fn measure(written: &Arc<EngineStore>, icechunk: bool, whole: bool, hidden: u64) -> (u64, u64) {
    let (array, store) = open(written.clone(), Duration::ZERO, None);
    let reader = icechunk.then(|| reader(&array));
    // As the catalog has it: an array its reader declines is read serially.
    let subset = if whole {
        array.subset_all()
    } else {
        ArraySubset::new_with_ranges(&[0..1, 0..1, 0..1])
    };
    let budget = Arc::new(Budget::new(1024 * MIB));
    let (_, rust) = crate::alloc_meter::peak(|| {
        let source = budget
            .reserve(&array, &subset, Some(0), reader.is_some())
            .unwrap();
        let _encoded = crate::encoded::enter(Some(budget.clone()));
        // One chunk at a time: the meter counts one thread.
        crate::catalog::retrieve_raw_f64(&array, &subset, reader.as_ref(), 1).unwrap();
        drop(source);
    });
    (
        budget.take_peak(),
        rust + hidden.max(store.native.load(Ordering::SeqCst) as u64),
    )
}

#[test]
fn every_read_reserves_at_least_what_it_holds() {
    let crc = || vec![Arc::new(Crc32cCodec::new()) as _];
    let chains: Vec<(&'static str, Codecs)> = vec![
        ("uncompressed", vec![]),
        ("crc32c", crc()),
        ("gzip", gzip()),
        ("zstd", zstd()),
        ("blosc blosclz", compressor(BloscCompressor::BloscLZ)),
        ("blosc lz4", compressor(BloscCompressor::LZ4)),
        ("blosc lz4hc", compressor(BloscCompressor::LZ4HC)),
        ("blosc snappy", compressor(BloscCompressor::Snappy)),
        ("blosc zlib", compressor(BloscCompressor::Zlib)),
        ("blosc zstd", compressor(BloscCompressor::Zstd)),
        ("zstd crc32c", zstd().into_iter().chain(crc()).collect()),
        ("gzip zstd", gzip().into_iter().chain(zstd()).collect()),
        (
            "blosc zstd gzip",
            blosc(None).into_iter().chain(gzip()).collect(),
        ),
    ];
    let mut short = Vec::new();
    let context = zstd::zstd_safe::DCtx::create().sizeof() as u64;
    for (name, chain) in chains {
        let hidden = if name.contains("zstd") { context } else { 0 };
        for chunk in [[4, 16, 16], [4, 128, 128]] {
            for field in [Field::Smooth, Field::Noise, Field::Constant] {
                let half = [chunk[0], chunk[1] / 2, chunk[2] / 2];
                let quarter = [chunk[0], chunk[1] / 4, chunk[2] / 4];
                for (layout, shards, outer) in [
                    ("chunk", vec![], vec![]),
                    ("shard", vec![half], vec![]),
                    ("outer gzip shard", vec![half], gzip()),
                    ("nested shard", vec![half, quarter], vec![]),
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    let written = build(
                        dir.path(),
                        &Case {
                            chunk,
                            shards,
                            inner: chain.clone(),
                            outer,
                            field,
                        },
                    );
                    for icechunk in [false, true] {
                        // The reader declines outer transforms.
                        if icechunk && layout.starts_with("outer") {
                            continue;
                        }
                        for whole in [false, true] {
                            let (reserved, held) = measure(&written, icechunk, whole, hidden);
                            println!(
                                "{name:<16} {layout:<16} {chunk:?} {} icechunk={icechunk:<5} whole={whole:<5} reserved {reserved:>9} held {held:>9} ({:.2}x)",
                                match field { Field::Smooth => "smooth", Field::Noise => "noise", Field::Constant => "const" },
                                reserved as f64 / held as f64
                            );
                            if reserved < held {
                                short.push((name, layout, chunk, icechunk, whole, reserved, held));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(short.is_empty(), "{} short: {short:#?}", short.len());
}
