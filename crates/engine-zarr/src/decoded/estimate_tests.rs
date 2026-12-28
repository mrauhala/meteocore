//! What one cold inner chunk reserves, against what decoding it allocates,
//! and how many concurrent map tiles that lets in.
use super::*;

#[path = "peak_tests.rs"]
mod peak;

use zarrs::{
    array::{
        codec::{
            api::{ArrayToArrayCodecTraits, BytesToBytesCodecTraits},
            BloscCodec, BloscCompressor, BloscShuffleMode, GzipCodec, ShardingCodecBuilder,
            TransposeCodec, TransposeOrder,
        },
        data_type, ArrayBuilder,
    },
    filesystem::FilesystemStore,
    storage::byte_range::ByteRange,
};

type Codecs = Vec<Arc<dyn BytesToBytesCodecTraits>>;

/// Inner chunks of two forecast leads of 512 x 512 `f32` cells, 2 MiB.
const INNER: [u64; 3] = [2, 512, 512];

fn blosc(blocksize: Option<usize>) -> Codecs {
    vec![Arc::new(
        BloscCodec::new(
            BloscCompressor::Zstd,
            3.try_into().unwrap(),
            blocksize,
            BloscShuffleMode::Shuffle,
            Some(4),
        )
        .unwrap(),
    )]
}

/// Charges each payload read at its actual size, once per key and range, as
/// the Icechunk adapter does, and notes the largest Blosc scratch its frames
/// state.
struct ChargedStore {
    inner: Arc<EngineStore>,
    scratch: AtomicUsize,
    /// Everything the C codecs allocate: that scratch and their contexts.
    native: AtomicUsize,
    latency: Duration,
    gate: Option<Gate>,
}

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    wake: Condvar,
}

impl ChargedStore {
    fn charge(&self, key: &str, bytes: &[u8]) -> Result<(), StorageError> {
        if let Some(context) = crate::encoded::current() {
            context
                .object(key, bytes.len() as u64)
                .map_err(crate::store::io_err)?;
        }
        // A Blosc frame states its format version and its own length.
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        if bytes.len() > 16 && bytes[0] == 2 && word(12) == bytes.len() {
            let scratch = 3 * word(8) + 4 * bytes[3] as usize;
            self.scratch.fetch_max(scratch, Ordering::SeqCst);
            // The frame's compressor, in the header's top three flag bits:
            // zlib and zstd allocate a context to decode with.
            let context = match bytes[2] >> 5 {
                3 => 48 << 10,
                4 => zstd::zstd_safe::DCtx::create().sizeof(),
                _ => 0,
            };
            self.native.fetch_max(scratch + context, Ordering::SeqCst);
        }
        // A zstd frame's magic number.
        if bytes.len() > 4 && bytes[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
            let context = zstd::zstd_safe::DCtx::create().sizeof();
            self.native.fetch_max(context, Ordering::SeqCst);
        }
        std::thread::sleep(self.latency);
        if let Some(gate) = &self.gate {
            let (open, _) = gate
                .wake
                .wait_timeout_while(gate.open.lock().unwrap(), Duration::from_secs(20), |open| {
                    !*open
                })
                .unwrap();
            assert!(*open, "test did not release its storage gate");
        }
        Ok(())
    }
}

impl ReadableStorageTraits for ChargedStore {
    fn get(&self, key: &StoreKey) -> Result<MaybeBytes, StorageError> {
        let bytes = self.inner.get(key)?;
        if let Some(bytes) = bytes.as_ref().filter(|_| key.as_str().contains("/c/")) {
            self.charge(key.as_str(), bytes)?;
        }
        Ok(bytes)
    }

    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        byte_ranges: ByteRangeIterator<'a>,
    ) -> Result<MaybeBytesIterator<'a>, StorageError> {
        let ranges: Vec<ByteRange> = byte_ranges.collect();
        let Some(read) = self
            .inner
            .get_partial_many(key, Box::new(ranges.clone().into_iter()))?
        else {
            return Ok(None);
        };
        let mut values = Vec::new();
        for (range, bytes) in ranges.iter().zip(read) {
            let bytes = bytes?;
            self.charge(&format!("{key} {range:?}"), &bytes)?;
            values.push(Ok(bytes));
        }
        Ok(Some(Box::new(values.into_iter())))
    }

    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        self.inner.size_key(key)
    }

    fn supports_get_partial(&self) -> bool {
        true
    }
}

impl ListableStorageTraits for ChargedStore {
    fn list(&self) -> Result<StoreKeys, StorageError> {
        self.inner.list()
    }
    fn list_prefix(&self, prefix: &StorePrefix) -> Result<StoreKeys, StorageError> {
        self.inner.list_prefix(prefix)
    }
    fn list_dir(&self, prefix: &StorePrefix) -> Result<StoreKeysPrefixes, StorageError> {
        self.inner.list_dir(prefix)
    }
    fn size_prefix(&self, prefix: &StorePrefix) -> Result<u64, StorageError> {
        self.inner.size_prefix(prefix)
    }
}

struct Layout {
    name: &'static str,
    codecs: Codecs,
    sharded: bool,
    transposed: bool,
    inner: [u64; 3],
    /// Leads, rows, columns, in one shard when sharded. Columns that are not
    /// a multiple of the inner chunk's clip the last one.
    shape: [u64; 3],
    field: Field,
    /// Metadata that leaves out the block size the frames were written with.
    unstated_block: bool,
}

#[derive(Clone, Copy)]
enum Field {
    /// Smooth, in steps of 0.25, as packed model output.
    Smooth,
    Noise,
    /// Encoded to almost nothing: only the native and codec buffers count.
    Constant,
}

/// Write `layout` to `dir`, and open it as a catalog does.
fn write(dir: &std::path::Path, layout: &Layout) -> Arc<EngineStore> {
    let shape = layout.shape;
    let inner = layout.inner.map(|n| n.try_into().unwrap()).to_vec();
    let shard: Vec<u64> = shape
        .iter()
        .zip(layout.inner)
        .map(|(n, inner)| n.next_multiple_of(inner))
        .collect();
    let transpose = || {
        vec![Arc::new(TransposeCodec::new(
            TransposeOrder::new(&[2, 0, 1]).unwrap(),
        )) as Arc<dyn ArrayToArrayCodecTraits>]
    };
    let mut builder = ArrayBuilder::new(
        shape.to_vec(),
        if layout.sharded {
            shard
        } else {
            layout.inner.to_vec()
        },
        data_type::float32(),
        f32::NAN,
    );
    if layout.sharded {
        let mut sharding = ShardingCodecBuilder::new(inner, &data_type::float32());
        sharding.bytes_to_bytes_codecs(layout.codecs.clone());
        if layout.transposed {
            sharding.array_to_array_codecs(transpose());
        }
        builder.array_to_bytes_codec(Arc::new(sharding.build()));
    } else {
        builder.bytes_to_bytes_codecs(layout.codecs.clone());
        if layout.transposed {
            builder.array_to_array_codecs(transpose());
        }
    }
    let writer = builder
        .build(Arc::new(FilesystemStore::new(dir).unwrap()), "/a")
        .unwrap();
    writer.store_metadata().unwrap();
    let cells = writer.subset_all().num_elements();
    let mut state = 1u32;
    let values: Vec<f32> = (0..cells)
        .map(|n| match layout.field {
            Field::Smooth => ((n % shape[2]) / 32 + n / shape[2] / 32) as f32 * 0.25,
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
    if layout.unstated_block {
        let path = dir.join("a/zarr.json");
        let stated = std::fs::read_to_string(&path).unwrap();
        let unstated = [2u32 << 20, 4 << 20]
            .iter()
            .fold(stated.clone(), |text, block| {
                text.replace(&format!("\"blocksize\": {block}"), "\"blocksize\": 0")
            });
        assert_ne!(stated, unstated);
        std::fs::write(&path, unstated).unwrap();
    }
    Arc::new(EngineStore::new(writer.storage()))
}

fn open(
    inner: Arc<EngineStore>,
    latency: Duration,
    gate: Option<Gate>,
) -> (Array<EngineStore>, Arc<ChargedStore>) {
    let store = Arc::new(ChargedStore {
        inner,
        scratch: AtomicUsize::new(0),
        native: AtomicUsize::new(0),
        latency,
        gate,
    });
    let array = crate::codec_limits::bounded_array(
        Array::open(Arc::new(EngineStore::new(store.clone())), "/a").unwrap(),
    )
    .unwrap();
    (array, store)
}

fn reader(array: &Array<EngineStore>) -> DecodedArray {
    // Each reader has its own cache: whole inner chunks are read, and no
    // reader waits for another's fill.
    DecodedArray::new(
        array,
        Some("snapshot"),
        "a",
        Arc::new(DecodedCache::new(256 * MIB)),
    )
    .unwrap()
}

#[test]
fn a_cold_chunk_reserves_at_least_what_decoding_it_allocates() {
    let layout = |name, codecs, sharded| Layout {
        name,
        codecs,
        sharded,
        transposed: false,
        inner: INNER,
        shape: [2, 512, 1024],
        field: Field::Smooth,
        unstated_block: false,
    };
    let stacked = || blosc(None).into_iter().chain(blosc(None)).collect();
    let gzip = || vec![Arc::new(GzipCodec::new(1).unwrap()) as _];
    let zstd = || vec![Arc::new(crate::codec_limits::ZstdCodec::new(1, false)) as _];
    let layouts = [
        layout("blosc shard", blosc(None), true),
        layout("blosc chunk", blosc(None), false),
        layout("blosc shard, whole-chunk block", blosc(Some(2 << 20)), true),
        layout(
            "blosc chunk, whole-chunk block",
            blosc(Some(2 << 20)),
            false,
        ),
        layout("stacked blosc shard", stacked(), true),
        layout("stacked blosc chunk", stacked(), false),
        layout("gzip shard", gzip(), true),
        layout("gzip chunk", gzip(), false),
        layout("zstd shard", zstd(), true),
        layout("zstd chunk", zstd(), false),
        Layout {
            unstated_block: true,
            ..layout("blosc shard, unstated block", blosc(Some(2 << 20)), true)
        },
        Layout {
            transposed: true,
            ..layout("transposed blosc shard", blosc(None), true)
        },
        Layout {
            transposed: true,
            ..layout("transposed blosc chunk", blosc(None), false)
        },
        Layout {
            field: Field::Noise,
            ..layout("incompressible blosc shard", blosc(None), true)
        },
        Layout {
            field: Field::Constant,
            ..layout("constant blosc shard", blosc(None), true)
        },
        Layout {
            field: Field::Constant,
            ..layout(
                "constant blosc shard, whole-chunk block",
                blosc(Some(2 << 20)),
                true,
            )
        },
        Layout {
            field: Field::Constant,
            ..layout("constant gzip shard", gzip(), true)
        },
        Layout {
            field: Field::Constant,
            ..layout("constant zstd shard", zstd(), true)
        },
        Layout {
            shape: [2, 512, 1000],
            ..layout("clipped blosc shard", blosc(None), true)
        },
        Layout {
            shape: [2, 512, 513],
            ..layout("one-column blosc shard", blosc(None), true)
        },
    ];
    // What zstd's one-shot decode allocates for itself, in Blosc too.
    let context = zstd::zstd_safe::DCtx::create().sizeof() as u64;
    let options = crate::catalog::single_threaded_opts();
    for layout in &layouts {
        let dir = tempfile::tempdir().unwrap();
        let written = write(dir.path(), layout);
        for resident in [false, true] {
            let (array, store) = open(written.clone(), Duration::ZERO, None);
            let reader = reader(&array);
            if resident {
                let Some(shards) = reader.shard_indexes() else {
                    continue;
                };
                shards.load(&array, &[0, 0, 0], &options).unwrap();
            }
            // One cell of the array's last inner chunk.
            let last = layout.shape[2] - 1;
            let subset = ArraySubset::new_with_ranges(&[0..1, 0..1, last..last + 1]);
            let budget = Arc::new(Budget::new(1024 * MIB));
            store.scratch.store(0, Ordering::SeqCst);
            let (_, rust) = crate::alloc_meter::peak(|| {
                let _encoded = crate::encoded::enter(Some(budget.clone()));
                reader.read(&array, &subset, &options, 1).unwrap()
            });
            let reserved = budget.take_peak();
            let native = store.scratch.load(Ordering::SeqCst) as u64;
            let held = rust + native + context;
            println!(
                "{:<40} resident={resident:<5} reserved {reserved:>9} held {held:>9} ({:.2}x)",
                layout.name,
                reserved as f64 / held as f64
            );
            assert!(
                reserved >= held,
                "{}, resident {resident}: reserved {reserved}, held {rust} + {native} + {context}",
                layout.name
            );
        }
    }
}

/// An array's metadata states the block size its writer asked for, not what
/// its frames hold, and c-blosc releases before 1.11 choose blocks of up to
/// 4 MiB and more. The frame's header governs: at any budget, a chunk of 4 MiB
/// blocks is read with its scratch reserved, or refused before Blosc runs.
#[test]
fn a_frames_own_block_size_is_reserved_or_refused_at_any_budget() {
    const NATIVE: u64 = 8 * MIB;
    const SCRATCH: u64 = 3 * (4 * MIB) + 4 * 4;
    let context = zstd::zstd_safe::DCtx::create().sizeof() as u64;
    let options = crate::catalog::single_threaded_opts();
    for unstated_block in [true, false] {
        for sharded in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let layout = Layout {
                name: "4 MiB blocks",
                codecs: blosc(Some(4 << 20)),
                sharded,
                transposed: false,
                inner: [8, 512, 512],
                shape: [8, 512, 1024],
                // Encoded to almost nothing, so no slack hides a shortfall.
                field: Field::Constant,
                unstated_block,
            };
            let written = write(dir.path(), &layout);
            let subset = ArraySubset::new_with_ranges(&[0..1, 0..1, 0..1]);
            // The outcome, the most reserved, and the Rust heap at a budget.
            let read = |capacity: u64| {
                let (array, store) = open(written.clone(), Duration::ZERO, None);
                let reader = reader(&array);
                if let Some(shards) = reader.shard_indexes() {
                    shards.load(&array, &[0, 0, 0], &options).unwrap();
                }
                store.scratch.store(0, Ordering::SeqCst);
                let budget = Arc::new(Budget::new(capacity));
                let (result, rust) = crate::alloc_meter::peak(|| {
                    let _encoded = crate::encoded::enter(Some(budget.clone()));
                    reader.read(&array, &subset, &options, 1).map(drop)
                });
                assert_eq!(budget.metrics().0, 0);
                let stated = store.scratch.load(Ordering::SeqCst) as u64;
                (result, budget.take_peak(), rust, stated)
            };
            let (result, ample, ..) = read(1024 * MIB);
            result.unwrap();
            assert!(ample >= 4 * NATIVE + SCRATCH + context);
            let steps = [0, 1, 64 << 10, 128 << 10, 256 << 10, 300 << 10, 1 << 20];
            let budgets = steps
                .into_iter()
                .chain((1..=11).map(|n| n * 4 * MIB))
                .map(|less| ample - less);
            let mut outcomes = [0; 2];
            for capacity in budgets {
                let (result, reserved, rust, stated) = read(capacity);
                let case = format!(
                    "unstated {unstated_block}, sharded {sharded}, {} below {ample}: \
                     reserved {reserved}, Rust heap {rust}",
                    ample - capacity
                );
                match result {
                    Ok(()) => {
                        outcomes[0] += 1;
                        assert_eq!(stated, SCRATCH, "{case}");
                        assert!(reserved >= rust + SCRATCH + context, "{case}");
                    }
                    Err(DataServerError::ResourceExhausted) => {
                        outcomes[1] += 1;
                        // Blosc's output buffer, allocated just before its
                        // scratch, is not there: a shard read holds only the
                        // chunk it decodes into, a plain read nothing.
                        let before = if sharded { NATIVE } else { 0 };
                        assert!(rust < before + NATIVE, "{case}");
                        // Indices and errors take a few KB nothing reserves.
                        assert!(reserved + (64 << 10) >= rust, "{case}");
                    }
                    Err(error) => panic!("{case}: {error}"),
                }
            }
            println!(
                "unstated {unstated_block}, sharded {sharded}: ample {ample}, \
                 {} read, {} refused",
                outcomes[0], outcomes[1]
            );
            assert!(outcomes.iter().all(|&n| n > 0));
        }
    }
}

/// The default 1 GiB budget holds 86 of ICON-EU's 11.9 MiB inner chunks
/// (#777). Five tiles, each over four cold chunks, at the same proportion,
/// whether or not the chunks compress: a tile's chunks beside its first never
/// take what another tile's first needs.
#[test]
fn five_concurrent_cold_tiles_fit_the_default_budgets_proportion() {
    for field in [Field::Smooth, Field::Noise] {
        five_cold_tiles(field);
    }
}

fn five_cold_tiles(field: Field) {
    const TILES: usize = 5;
    let _exclusive = GATED_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout {
        name: "tiles",
        codecs: blosc(None),
        sharded: true,
        transposed: false,
        inner: [4, 512, 512],
        shape: [4, 512, 2048],
        field,
        unstated_block: false,
    };
    let options = crate::catalog::single_threaded_opts();
    let (array, gated) = open(
        write(dir.path(), &layout),
        Duration::ZERO,
        Some(Gate::default()),
    );
    let gate = gated.gate.as_ref().unwrap();
    let set = |open: bool| {
        *gate.open.lock().unwrap() = open;
        gate.wake.notify_all();
    };
    set(true);
    let readers: Vec<_> = (0..TILES).map(|_| reader(&array)).collect();
    for reader in &readers {
        let shards = reader.shard_indexes().unwrap();
        shards.load(&array, &[0, 0, 0], &options).unwrap();
    }
    set(false);
    // One lead, one row band across all four chunks.
    let subset = ArraySubset::new_with_ranges(&[0..1, 0..8, 0..2048]);
    let budget = Arc::new(Budget::new(86 * 4 * MIB));
    // Until nothing has been reserved or released for a while.
    let settle = || {
        let mut last = (budget.metrics().0, Instant::now());
        while last.1.elapsed() < Duration::from_millis(200) {
            std::thread::sleep(Duration::from_millis(5));
            if budget.metrics().0 != last.0 {
                last = (budget.metrics().0, Instant::now());
            }
        }
    };
    let results: Vec<_> = std::thread::scope(|scope| {
        // Each tile takes all the fan-out it can before the next one asks,
        // and none finishes until storage answers.
        let workers: Vec<_> = readers
            .iter()
            .map(|reader| {
                let (array, subset, options, budget) = (&array, &subset, &options, &budget);
                let worker = scope.spawn(move || {
                    let source = budget.reserve(array, subset, Some(0), true)?;
                    let _encoded = crate::encoded::enter(Some(budget.clone()));
                    reader
                        .read(array, subset, options, source.parallelism())
                        .map(drop)
                });
                settle();
                worker
            })
            .collect();
        println!("{:?} reserved, capacity, refused", budget.metrics());
        set(true);
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    let refused = results.iter().filter(|result| result.is_err()).count();
    assert_eq!((refused, budget.metrics().2), (0, 0));
    assert_eq!(budget.metrics().0, 0);
}

/// The six tiles of #777's production burst over a store laid out as
/// ICON-EU's, at the default budget and decoded cache, each chunk taking
/// 50 ms to fetch. Counts the refused tiles of ten cold bursts, of a field
/// that compresses to almost nothing and of one that hardly compresses:
/// real ones lie between.
#[test]
#[ignore = "manual probe: writes two 320 MiB fixtures; run with --release"]
fn icon_eu_tile_burst_probe() {
    for (name, field) in [("smooth", Field::Smooth), ("noise", Field::Noise)] {
        println!("{name}:");
        icon_eu_tile_bursts(field);
    }
}

fn icon_eu_tile_bursts(field: Field) {
    const ROWS: u64 = 657;
    const COLUMNS: u64 = 1377;
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout {
        name: "ICON-EU",
        codecs: blosc(None),
        sharded: true,
        transposed: false,
        inner: [93, 219, 153],
        shape: [93, ROWS, COLUMNS],
        field,
        unstated_block: false,
    };
    let options = crate::catalog::single_threaded_opts();
    let (array, _) = open(write(dir.path(), &layout), Duration::from_millis(50), None);
    // (zoom, row, column); the grid is 0.0625 degrees from 70.5 N, 23.5 W.
    let tiles = [
        (3, 3, 5),
        (3, 3, 3),
        (3, 3, 4),
        (3, 2, 3),
        (4, 5, 7),
        (4, 4, 9),
    ];
    let subsets = tiles.map(|(zoom, row, column)| {
        let n = f64::from(1u32 << zoom);
        let lon = |x: f64| x / n * 360.0 - 180.0;
        let half = ds_core::web_mercator::lon_to_x(180.0);
        let lat = |y: f64| ds_core::web_mercator::y_to_lat(half - y / n * 2.0 * half);
        let index = |cells: f64, most: u64| (cells / 0.0625).clamp(0.0, most as f64) as u64;
        let (row, column) = (f64::from(row), f64::from(column));
        ArraySubset::new_with_ranges(&[
            40..41,
            index(70.5 - lat(row), ROWS)..index(70.5 - lat(row + 1.0), ROWS),
            index(lon(column) + 23.5, COLUMNS)..index(lon(column + 1.0) + 23.5, COLUMNS),
        ])
    });
    for _ in 0..10 {
        let reader = reader(&array);
        let shards = reader.shard_indexes().unwrap();
        shards.load(&array, &[0, 0, 0], &options).unwrap();
        let budget = Arc::new(Budget::new(1024 * MIB));
        let start = std::sync::Barrier::new(tiles.len());
        let began = Instant::now();
        let refused = std::thread::scope(|scope| {
            let workers: Vec<_> = subsets
                .iter()
                .map(|subset| {
                    let (array, reader, options) = (&array, &reader, &options);
                    let (budget, start) = (&budget, &start);
                    scope.spawn(move || {
                        start.wait();
                        let source = budget.reserve(array, subset, Some(0), true)?;
                        let _encoded = crate::encoded::enter(Some(budget.clone()));
                        reader
                            .read(array, subset, options, source.parallelism())
                            .map(drop)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(Result::is_err)
                .count()
        });
        println!(
            "{refused} of {} tiles refused, at most {} MiB reserved, {} ms",
            tiles.len(),
            budget.take_peak() / MIB,
            began.elapsed().as_millis()
        );
    }
}
