use super::*;
use crate::ZarrEngine;
use ds_core::{
    edr_engine::EdrEngine,
    map_engine::{MapEngine, OutputCrs},
};
use zarrs::{
    array::{
        codec::{GzipCodec, ShardingCodecBuilder},
        data_type, Array, ArrayBuilder, ArraySubset,
    },
    group::GroupBuilder,
};

/// External chunk objects and compressed inner chunks exercise the range-read
/// path used by remote maps (the original tiny fixture is entirely inline).
async fn fixture(dir: &std::path::Path) -> Repository {
    fixture_with_codec(dir, Arc::new(GzipCodec::new(1).unwrap())).await
}

async fn fixture_with_codec(
    dir: &std::path::Path,
    codec: Arc<dyn zarrs::array::codec::api::BytesToBytesCodecTraits>,
) -> Repository {
    fixture_with_codecs(dir, vec![codec]).await
}

async fn fixture_with_codecs(
    dir: &std::path::Path,
    codecs: Vec<Arc<dyn zarrs::array::codec::api::BytesToBytesCodecTraits>>,
) -> Repository {
    let storage = icechunk::new_local_filesystem_storage(dir).await.unwrap();
    let repo = Repository::create(storage)
        .config(RepositoryConfig {
            inline_chunk_threshold_bytes: Some(0),
            caching: Some(icechunk::config::CachingConfig {
                // The reader's cache_mb=0 must override this persisted setting.
                num_bytes_chunks: Some(1024 * 1024),
                ..Default::default()
            }),
            ..Default::default()
        })
        .execute()
        .await
        .unwrap();
    let store = Arc::new(AsyncIcechunkStore::new(
        repo.writable_session("main").await.unwrap(),
    ));
    GroupBuilder::new()
        .build(store.clone(), "/")
        .unwrap()
        .async_store_metadata()
        .await
        .unwrap();
    for (name, values, units) in [
        ("time", vec![0.0, 6.0], "hours since 2026-01-01"),
        ("lat", vec![59.0, 60.0], "degrees_north"),
        ("lon", vec![0.0, 1.0, 100.0], "degrees_east"),
    ] {
        let array = ArrayBuilder::new(
            vec![values.len() as u64],
            vec![values.len() as u64],
            data_type::float64(),
            f64::NAN,
        )
        .dimension_names(Some([name]))
        .attributes(
            serde_json::json!({"units": units})
                .as_object()
                .unwrap()
                .clone(),
        )
        .build(store.clone(), &format!("/{name}"))
        .unwrap();
        array.async_store_metadata().await.unwrap();
        array.async_store_chunk(&[0], values).await.unwrap();
    }
    let shard = ShardingCodecBuilder::new(
        vec![
            2.try_into().unwrap(),
            1.try_into().unwrap(),
            1.try_into().unwrap(),
        ],
        &data_type::float32(),
    )
    .bytes_to_bytes_codecs(codecs)
    .build();
    let array = ArrayBuilder::new(vec![2, 2, 3], vec![2, 2, 3], data_type::float32(), f32::NAN)
        .array_to_bytes_codec(Arc::new(shard))
        .dimension_names(Some(["time", "lat", "lon"]))
        .build(store.clone(), "/temp")
        .unwrap();
    array.async_store_metadata().await.unwrap();
    array
        .async_store_array_subset(
            &ArraySubset::new_with_shape(vec![2, 2, 3]),
            vec![10.0f32; 12],
        )
        .await
        .unwrap();
    store
        .session()
        .write()
        .await
        .commit("fixture")
        .execute()
        .await
        .unwrap();
    repo
}

fn config(dir: &std::path::Path) -> ZarrConfig {
    let mut config = ZarrConfig::auto_local(dir.to_string_lossy().into_owned());
    config.cache_mb = Some(ds_core::config::CacheSize::Mib(4));
    config.icechunk = Some(IcechunkConfig {
        decoded_cache_mb: Some(ds_core::config::CacheSize::Mib(0)),
        branch: Some("main".into()),
        tag: None,
        snapshot: None,
        region: None,
        force_path_style: None,
    });
    config
}

/// Icechunk names the URL of a request that failed: an error shows none of
/// the endpoint's secrets (#1609).
#[test]
fn a_failed_open_shows_no_secret_of_the_endpoint() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            let _ = socket.read(&mut [0; 4096]);
            let _ = socket.write_all(
                b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
        }
    });
    let mut config = config(std::path::Path::new("unused"));
    config.data_path = None;
    config.endpoint = Some(format!("http://user:s3cret@{address}").into());
    config.bucket = Some("bucket".into());
    config.path = Some("repo".into());
    let error = Source::open("signed", &config).err().unwrap();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains(&address.to_string()), "{shown}");
    assert!(!shown.contains("s3cret"), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blosc_maps_reject_oversized_inner_frames_and_recover_after_refresh() {
    use zarrs::{
        array::codec::{BloscCodec, BloscCompressor, BloscShuffleMode},
        storage::{AsyncReadableStorageTraits, AsyncWritableStorageTraits},
    };
    let dir = tempfile::tempdir().unwrap();
    let codec = BloscCodec::new(
        BloscCompressor::Zstd,
        1.try_into().unwrap(),
        None,
        BloscShuffleMode::BitShuffle,
        Some(4),
    )
    .unwrap();
    let repo = fixture_with_codec(dir.path(), Arc::new(codec)).await;
    let engines: Vec<_> = [0, 1]
        .into_iter()
        .map(|decoded_mb| {
            let mut config = config(dir.path());
            config.icechunk.as_mut().unwrap().decoded_cache_mb =
                Some(ds_core::config::CacheSize::Mib(decoded_mb));
            let engine = ZarrEngine::new("blosc", &config).unwrap();
            for _ in 0..2 {
                assert!(render(&engine)
                    .unwrap()
                    .values
                    .iter_values()
                    .all(|v| v == Some(10.)));
            }
            engine
        })
        .collect();
    let writer = AsyncIcechunkStore::new(repo.writable_session("main").await.unwrap());
    let key = StoreKey::new("temp/c/0/0/0").unwrap();
    let original = writer.get(&key).await.unwrap().unwrap();
    let mut corrupt = original.to_vec();
    // Six inner chunks; the default shard index is six (offset,length) pairs
    // plus CRC32C at the end. Keep offsets, encoded sizes and the index intact.
    let index_start = corrupt.len() - (6 * 16 + 4);
    for chunk in 0..6 {
        let entry = index_start + chunk * 16;
        let offset = u64::from_le_bytes(corrupt[entry..entry + 8].try_into().unwrap()) as usize;
        assert_eq!(
            u32::from_le_bytes(corrupt[offset + 4..offset + 8].try_into().unwrap()),
            8
        );
        corrupt[offset + 4..offset + 8].copy_from_slice(&16u32.to_le_bytes());
    }
    writer.set(&key, corrupt.into()).await.unwrap();
    writer
        .session()
        .write()
        .await
        .commit("oversized Blosc inner frames")
        .execute()
        .await
        .unwrap();
    for engine in &engines {
        engine.poll_once();
        assert!(
            matches!(render(engine), Err(DataServerError::Engine(message))
            if message.contains("Blosc output does not match"))
        );
    }
    let writer = AsyncIcechunkStore::new(repo.writable_session("main").await.unwrap());
    writer.set(&key, original).await.unwrap();
    writer
        .session()
        .write()
        .await
        .commit("repair inner frames")
        .execute()
        .await
        .unwrap();
    for engine in &engines {
        engine.poll_once();
        assert!(render(engine)
            .unwrap()
            .values
            .iter_values()
            .all(|v| v == Some(10.)));
    }
}

fn render(engine: &ZarrEngine) -> Result<ds_core::map_engine::RasterTile, DataServerError> {
    engine.get_raster_tile(
        [49.0, 59.1, 51.0, 59.9],
        4,
        4,
        None,
        &OutputCrs::Wgs84,
        Some("temp"),
        None,
        None,
    )
}

async fn commit_values(repo: &Repository, value: f32) {
    let store = Arc::new(AsyncIcechunkStore::new(
        repo.writable_session("main").await.unwrap(),
    ));
    let array = Array::async_open(store.clone(), "/temp").await.unwrap();
    array
        .async_store_array_subset(&ArraySubset::new_with_shape(vec![2, 2, 3]), vec![value; 12])
        .await
        .unwrap();
    store
        .session()
        .write()
        .await
        .commit("replace field")
        .execute()
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persisted_config_sets_none_of_the_engines_limits() {
    use icechunk::{
        config::{CompressionConfig, ManifestPreloadCondition, ObjectStoreConfig, S3Options},
        format::format_constants::SpecVersionBin,
        virtual_chunks::VirtualChunkContainer,
    };

    // V1 stores config.yaml; V2 embeds configuration in the repo info object.
    for version in [SpecVersionBin::V1, SpecVersionBin::V2] {
        let dir = tempfile::tempdir().unwrap();
        let storage = icechunk::new_local_filesystem_storage(dir.path())
            .await
            .unwrap();
        let mut persisted = RepositoryConfig {
            inline_chunk_threshold_bytes: Some(17),
            get_partial_values_concurrency: Some(u16::MAX),
            max_concurrent_requests: Some(u16::MAX),
            max_concurrent_decodes: Some(u16::MAX),
            compression: Some(CompressionConfig {
                level: Some(1),
                ..Default::default()
            }),
            caching: Some(CachingConfig {
                num_snapshot_nodes: Some(1 << 40),
                num_chunk_refs: Some(1 << 40),
                num_transaction_changes: Some(1 << 40),
                num_bytes_attributes: Some(1 << 40),
                num_bytes_chunks: Some(1 << 40),
            }),
            storage: Some(Settings {
                concurrency: Some(ConcurrencySettings {
                    max_concurrent_requests_for_object: Some(u16::MAX.try_into().unwrap()),
                    ideal_concurrent_request_size: Some(1.try_into().unwrap()),
                }),
                retries: Some(RetriesSettings {
                    max_tries: Some(u16::MAX.try_into().unwrap()),
                    initial_backoff_ms: Some(u32::MAX),
                    max_backoff_ms: Some(u32::MAX),
                }),
                storage_class: Some("PRESERVED".into()),
                ..Default::default()
            }),
            manifest: Some(ManifestConfig {
                preload: Some(ManifestPreloadConfig {
                    max_total_refs: Some(u32::MAX),
                    preload_if: Some(ManifestPreloadCondition::True),
                    max_arrays_to_scan: Some(u32::MAX),
                }),
                max_concurrent_manifest_fetches_during_commit: Some(u16::MAX),
                ..Default::default()
            }),
            repo_update_retries: Some(RepoUpdateRetryConfig {
                default: Some(RetriesSettings {
                    max_tries: Some(u16::MAX.try_into().unwrap()),
                    initial_backoff_ms: Some(u32::MAX),
                    max_backoff_ms: Some(u32::MAX),
                }),
            }),
            ..Default::default()
        };
        persisted
            .set_virtual_chunk_container(
                VirtualChunkContainer::new(
                    "s3://preserved-virtual-data/".into(),
                    ObjectStoreConfig::S3(S3Options::default().with_region("us-east-1")),
                )
                .unwrap(),
            )
            .unwrap();
        let repo = Repository::create(storage.clone())
            .config(persisted)
            .spec_version(version)
            .execute()
            .await
            .unwrap();
        let original = repo.config().clone();
        drop(repo);
        let backend = storage.default_settings().await.unwrap();

        for cache_mb in [0, 4] {
            let mut config = config(dir.path());
            config.cache_mb = Some(ds_core::config::CacheSize::Mib(cache_mb));
            let source = Source::open("config-merge", &config).unwrap();
            let actual = source.repo.config();
            // What Icechunk uses for a repository that persists nothing.
            let default = RepositoryConfig::default();
            assert_eq!(actual.get_partial_values_concurrency(), 10);
            assert_eq!(actual.max_concurrent_requests(), 256);
            assert_eq!(
                actual.max_concurrent_decodes(),
                default.max_concurrent_decodes()
            );
            assert_eq!(
                actual.caching(),
                &CachingConfig {
                    num_snapshot_nodes: Some(500_000),
                    num_chunk_refs: Some(15_000_000),
                    num_transaction_changes: Some(0),
                    num_bytes_attributes: Some(0),
                    num_bytes_chunks: Some(0),
                }
            );
            let settings = actual.storage().unwrap();
            assert_eq!(settings.concurrency(), backend.concurrency());
            let (ours, theirs) = (settings.retries(), backend.retries());
            assert_eq!(
                (
                    ours.max_tries(),
                    ours.initial_backoff_ms(),
                    ours.max_backoff_ms()
                ),
                (
                    theirs.max_tries(),
                    theirs.initial_backoff_ms(),
                    theirs.max_backoff_ms()
                )
            );
            // The clients read through these, not through the config.
            assert_eq!(
                source.repo.asset_manager().storage_settings(),
                settings,
                "effective"
            );
            let preload = actual.manifest().preload();
            assert_eq!(preload.max_total_refs(), 10_000);
            assert_eq!(preload.max_arrays_to_scan(), 50);
            assert_eq!(preload.preload_if, None);
            assert_eq!(
                actual
                    .manifest()
                    .max_concurrent_manifest_fetches_during_commit(),
                1
            );
            assert_eq!(
                actual.repo_update_retries().retries(),
                default.repo_update_retries().retries()
            );
            // What is no limit stays the repository's.
            assert_eq!(actual.inline_chunk_threshold_bytes, Some(17));
            assert_eq!(actual.compression, original.compression);
            assert_eq!(settings.storage_class, Some("PRESERVED".into()));
            assert_eq!(
                actual.virtual_chunk_containers,
                original.virtual_chunk_containers
            );
            assert_eq!(
                source.meter().payload_metrics().capacity_bytes,
                cache_mb * ds_cache::MIB
            );
        }
        // Opening a reader must not persist its own limits.
        let reopened = Repository::open(storage).execute().await.unwrap();
        assert_eq!(reopened.config(), &original);
    }
}

/// Icechunk counts what it caches of a repository's metadata in nodes and
/// chunk references; what that takes in bytes is bounded by the meter
/// (#1615).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn icechunks_metadata_caches_stay_within_the_meters_byte_bound() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let source = Source::open("held", &config(dir.path())).unwrap();
    let store = source.snapshot(None).unwrap().unwrap();
    // How many manifests looking up the chunk of `array` reads.
    let manifests = |array: &str| {
        source.meter().take_log();
        let key = StoreKey::new(format!(
            "{array}/c/0{}",
            if array == "temp" { "/0/0" } else { "" }
        ));
        assert!(store.size_key(&key.unwrap()).unwrap().unwrap() > 0);
        let log = source.meter().take_log();
        log.iter()
            .filter(|(path, _)| path.starts_with("manifests/"))
            .count()
    };
    // Opening the session loads the coordinates' manifests in the background:
    // wait for the snapshot and all three.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while source.meter().held().len() < 4 {
        assert!(std::time::Instant::now() < end, "preload");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(manifests("temp"), 1);
    assert_eq!(manifests("temp"), 0, "cached");
    assert_eq!(manifests("time"), 0, "cached");
    assert_eq!(source.meter().held().len(), 5);

    // No room for two: the next one read replaces every other.
    source.meter().held().set_limit(1);
    source.repo.asset_manager().clear_manifest_cache();
    assert_eq!(manifests("temp"), 1);
    assert_eq!(source.meter().held().len(), 1);
    assert_eq!(manifests("time"), 1);
    assert_eq!(manifests("temp"), 1, "no longer cached");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn payload_cache_obeys_budget_and_zero_disables_retention() {
    for enabled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path()).await;
        let mut config = config(dir.path());
        if !enabled {
            config.cache_mb = Some(ds_core::config::CacheSize::Mib(0));
        }
        let engine = ZarrEngine::new("cache", &config).unwrap();
        assert!(render(&engine)
            .unwrap()
            .values
            .iter_values()
            .all(|v| v == Some(10.0)));
        std::fs::remove_dir_all(dir.path().join("chunks")).unwrap();
        let second = render(&engine);
        assert_eq!(second.is_ok(), enabled, "cache_mb={:?}", config.cache_mb);
        if enabled {
            assert!(second
                .unwrap()
                .values
                .iter_values()
                .all(|v| v == Some(10.0)));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoded_full_and_range_reads_reserve_before_external_payload_io() {
    use crate::{encoded, read_budget::Budget};
    use zarrs::storage::byte_range::ByteRange;
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let mut config = config(dir.path());
    config.cache_mb = Some(ds_core::config::CacheSize::Mib(0));
    let source = Source::open("encoded", &config).unwrap();
    let store = source.snapshot(None).unwrap().unwrap();
    let key = StoreKey::new("temp/c/0/0/0").unwrap();
    let size = store.size_key(&key).unwrap().unwrap();
    let budget = Arc::new(Budget::new(size * 4));
    let full = {
        let _scope = encoded::enter(Some(budget.clone()));
        let full = store.get(&key).unwrap().unwrap();
        assert_eq!(budget.metrics().0, size * 2);
        full
    };
    assert_eq!(budget.metrics().0, 0);
    let ranges = [
        ByteRange::from(0..8),
        ByteRange::Suffix(4),
        ByteRange::FromStart(8, None),
    ];
    {
        let _scope = encoded::enter(Some(budget.clone()));
        let bytes = store
            .get_partial_many(&key, Box::new(ranges.into_iter()))
            .unwrap()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            bytes,
            vec![
                full.slice(..8),
                full.slice(full.len() - 4..),
                full.slice(8..)
            ]
        );
        assert_eq!(budget.metrics().0, (size + 4) * 2);
    }
    assert_eq!(budget.metrics().0, 0);
    std::fs::remove_dir_all(dir.path().join("chunks")).unwrap();
    for partial in [false, true] {
        let limit = if partial {
            (size + 4) * 2 - 1
        } else {
            size * 2 - 1
        };
        let budget = Arc::new(Budget::new(limit));
        {
            let _scope = encoded::enter(Some(budget.clone()));
            let error = if partial {
                store
                    .get_partial_many(&key, Box::new(ranges.into_iter()))
                    .err()
                    .unwrap()
            } else {
                store.get(&key).unwrap_err()
            };
            assert!(
                matches!(error, StorageError::IOError(error) if matches!(
                    error.get_ref().and_then(|e| e.downcast_ref::<DataServerError>()),
                    Some(DataServerError::ResourceExhausted)
                )),
                "admission must precede the now-missing payload read"
            );
        }
        assert_eq!(budget.metrics(), (0, limit, 1));
    }
    assert!(
        store.get(&key).is_err(),
        "without admission the deleted payload is a storage failure"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decoded_cache_hits_need_no_encoded_reservation_and_misses_keep_typed_errors() {
    use crate::{
        decoded::{DecodedArray, DecodedCache},
        encoded,
        read_budget::Budget,
    };
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let mut config = config(dir.path());
    config.cache_mb = Some(ds_core::config::CacheSize::Mib(0));
    let source = Source::open("encoded", &config).unwrap();
    let store = source.snapshot(None).unwrap().unwrap();
    let array = Array::open(store.clone(), "/temp").unwrap();
    let reader = DecodedArray::new(
        &array,
        store.revision.as_deref(),
        "temp",
        Arc::new(DecodedCache::new(ds_cache::MIB)),
    )
    .unwrap();
    let subset = array.subset_all();
    let options = crate::catalog::single_threaded_opts();
    let budget = Arc::new(Budget::new(0));
    {
        let _scope = encoded::enter(Some(budget.clone()));
        assert!(matches!(
            reader.read(&array, &subset, &options, 4),
            Err(DataServerError::ResourceExhausted)
        ));
    }
    // A rejected admission must not poison a later cache fill.
    let expected = reader
        .read(&array, &subset, &options, 4)
        .unwrap()
        .into_fixed()
        .unwrap()
        .into_owned();
    std::fs::remove_dir_all(dir.path().join("chunks")).unwrap();
    // All six cached 8-byte inner chunks fit, but even one cold read's
    // native/index workspace (416 bytes) cannot. No encoded payloads remain.
    let budget = Arc::new(Budget::new(48));
    let _scope = encoded::enter(Some(budget.clone()));
    let actual = reader
        .read(&array, &subset, &options, 4)
        .unwrap()
        .into_fixed()
        .unwrap()
        .into_owned();
    assert_eq!(actual, expected);
    assert_eq!(budget.metrics().0, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_shards_keep_encoded_and_blosc_scratch_headroom_under_tight_budgets() {
    use crate::{
        decoded::{DecodedArray, DecodedCache},
        encoded,
        read_budget::Budget,
    };
    use zarrs::array::{
        codec::{BloscCodec, BloscCompressor, BloscShuffleMode},
        FromArrayBytes,
    };

    let codecs: Vec<Arc<dyn zarrs::array::codec::api::BytesToBytesCodecTraits>> = vec![
        Arc::new(GzipCodec::new(1).unwrap()),
        Arc::new(
            BloscCodec::new(
                BloscCompressor::LZ4,
                1.try_into().unwrap(),
                None,
                BloscShuffleMode::Shuffle,
                Some(4),
            )
            .unwrap(),
        ),
    ];
    for codec in codecs {
        let dir = tempfile::tempdir().unwrap();
        fixture_with_codec(dir.path(), codec).await;
        let mut config = config(dir.path());
        config.cache_mb = Some(ds_core::config::CacheSize::Mib(0));
        let source = Source::open("headroom", &config).unwrap();
        let store = source.snapshot(None).unwrap().unwrap();
        let array =
            crate::codec_limits::bounded_array(Array::open(store.clone(), "/temp").unwrap())
                .unwrap();
        let subset = array.subset_all();
        let reader = DecodedArray::new(
            &array,
            store.revision.as_deref(),
            "temp",
            Arc::new(DecodedCache::new(0)),
        )
        .unwrap();
        // Source: 12 f32 values. Each inner chunk: 8 native bytes + 96
        // index bytes, times four buffers. Native-only admission filled the
        // entire transient budget with four chunks and rejected encoded I/O.
        let capacity = 288 + 4 * 416 + crate::read_budget::DECODER_STATE;
        let budget = Arc::new(Budget::new(capacity));
        let permit = budget.reserve(&array, &subset, Some(0), true).unwrap();
        {
            let _encoded = encoded::enter(Some(budget.clone()));
            let bytes = reader
                .read(
                    &array,
                    &subset,
                    &crate::catalog::single_threaded_opts(),
                    permit.parallelism(),
                )
                .unwrap();
            assert_eq!(
                Vec::<f32>::from_array_bytes(bytes, subset.shape(), array.data_type()).unwrap(),
                vec![10.; 12]
            );
        }
        assert_eq!(budget.metrics(), (288, capacity, 0));
        drop(permit);
        assert_eq!(budget.metrics().0, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stacked_blosc_shards_fit_peak_scratch_headroom_with_cold_and_cached_payloads() {
    use crate::{
        decoded::{DecodedArray, DecodedCache},
        encoded,
        read_budget::Budget,
    };
    use zarrs::array::{
        codec::{BloscCodec, BloscCompressor, BloscShuffleMode},
        FromArrayBytes,
    };

    let dir = tempfile::tempdir().unwrap();
    let codecs: Vec<Arc<dyn zarrs::array::codec::api::BytesToBytesCodecTraits>> = [
        (BloscShuffleMode::Shuffle, 4),
        (BloscShuffleMode::NoShuffle, 1),
    ]
    .into_iter()
    .map(|(shuffle, typesize)| {
        Arc::new(
            BloscCodec::new(
                BloscCompressor::LZ4,
                1.try_into().unwrap(),
                None,
                shuffle,
                Some(typesize),
            )
            .unwrap(),
        ) as Arc<dyn zarrs::array::codec::api::BytesToBytesCodecTraits>
    })
    .collect();
    fixture_with_codecs(dir.path(), codecs).await;
    let options = crate::catalog::single_threaded_opts();
    for cache_mb in [0, 4] {
        let mut config = config(dir.path());
        config.cache_mb = Some(ds_core::config::CacheSize::Mib(cache_mb));
        let source = Source::open("peak-scratch", &config).unwrap();
        let store = source.snapshot(None).unwrap().unwrap();
        let array =
            crate::codec_limits::bounded_array(Array::open(store.clone(), "/temp").unwrap())
                .unwrap();
        let reader = DecodedArray::new(
            &array,
            store.revision.as_deref(),
            "temp",
            Arc::new(DecodedCache::new(0)),
        )
        .unwrap();
        for subset in [
            array.subset_all(),
            ArraySubset::new_with_ranges(&[0..1, 0..2, 0..3]),
        ] {
            let source_bytes = subset.num_elements() * 24;
            // Each eight-byte inner chunk: 416 native/index workspace bytes,
            // 328 retained encoded/intermediate bytes, 1092 peak scratch bytes.
            // The previous sum also reserved the first Blosc stage's 1044.
            let per_chunk = 416 + 328 + 1092 + crate::read_budget::DECODER_STATE;
            let budget = Arc::new(Budget::new(source_bytes + 2 * per_chunk));
            let permit = budget.reserve(&array, &subset, Some(0), true).unwrap();
            let scope = encoded::enter(Some(budget.clone()));
            for _ in 0..2 {
                let bytes = reader
                    .read(&array, &subset, &options, permit.parallelism())
                    .unwrap();
                assert_eq!(
                    Vec::<f32>::from_array_bytes(bytes, subset.shape(), array.data_type()).unwrap(),
                    vec![10.; subset.num_elements() as usize]
                );
                assert_eq!(
                    budget.metrics(),
                    (source_bytes, source_bytes + 2 * per_chunk, 0)
                );
            }
            drop(scope);
            drop(permit);
            assert_eq!(budget.metrics().0, 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outer_compressed_shards_release_temporary_admission_between_chunks() {
    use crate::{
        decoded::{DecodedArray, DecodedCache},
        encoded,
        read_budget::Budget,
    };
    use zarrs::array::{ArrayBytes, FromArrayBytes};

    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let store = Arc::new(AsyncIcechunkStore::new(
        repo.writable_session("main").await.unwrap(),
    ));
    let writer = ArrayBuilder::new(
        vec![2, 2, 3],
        vec![1, 2, 1],
        data_type::float32(),
        -999.0f32,
    )
    .array_to_bytes_codec(Arc::new(
        ShardingCodecBuilder::new(vec![1.try_into().unwrap(); 3], &data_type::float32())
            .bytes_to_bytes_codecs(vec![Arc::new(GzipCodec::new(1).unwrap())])
            .build(),
    ))
    .bytes_to_bytes_codecs(vec![Arc::new(GzipCodec::new(1).unwrap())])
    .dimension_names(Some(["time", "lat", "lon"]))
    .build(store.clone(), "/outer")
    .unwrap();
    writer.async_store_metadata().await.unwrap();
    writer
        .async_store_array_subset(&writer.subset_all(), vec![17.0f32; 12])
        .await
        .unwrap();
    store
        .session()
        .write()
        .await
        .commit("outer compressed shards")
        .execute()
        .await
        .unwrap();
    let options = crate::catalog::single_threaded_opts();
    for cache_mb in [0, 4] {
        let mut config = config(dir.path());
        config.cache_mb = Some(ds_core::config::CacheSize::Mib(cache_mb));
        // Even with decoded retention enabled, outer transforms use the serial
        // path and admit full stored chunks plus intermediate shard bodies.
        config.icechunk.as_mut().unwrap().decoded_cache_mb =
            Some(ds_core::config::CacheSize::Mib(1));
        let open = || {
            let source = Source::open("scopes", &config).unwrap();
            let store = source.snapshot(None).unwrap().unwrap();
            crate::codec_limits::bounded_array(Array::open(store, "/outer").unwrap()).unwrap()
        };
        for subset in [
            writer.subset_all(),
            ArraySubset::new_with_ranges(&[0..1, 0..1, 0..3]),
        ] {
            let array = open();
            assert!(DecodedArray::new(
                &array,
                Some("snapshot"),
                "outer",
                Arc::new(DecodedCache::new(ds_cache::MIB))
            )
            .is_none());
            let probe = Arc::new(Budget::new(ds_cache::MIB));
            let permit = probe.reserve(&array, &subset, Some(0), false).unwrap();
            let baseline = probe.metrics().0;
            let mut maximum = 0;
            for indices in array
                .chunks_in_array_subset(&subset)
                .unwrap()
                .unwrap()
                .indices()
            {
                let overlap = array
                    .chunk_subset(&indices)
                    .unwrap()
                    .overlap(&subset)
                    .unwrap();
                let _scope = encoded::enter(Some(probe.clone()));
                let _: ArrayBytes = array.retrieve_array_subset_opt(&overlap, &options).unwrap();
                maximum = maximum.max(probe.metrics().0 - baseline);
            }
            drop(permit);
            let array = open(); // Fresh payload cache for the first read.
            let budget = Arc::new(Budget::new(baseline + maximum));
            let permit = budget.reserve(&array, &subset, Some(0), false).unwrap();
            let scope = encoded::enter(Some(budget.clone()));
            for _ in 0..2 {
                let bytes = crate::retrieval::serial(&array, &subset, &options).unwrap();
                assert_eq!(
                    Vec::<f32>::from_array_bytes(bytes, subset.shape(), array.data_type()).unwrap(),
                    vec![17.; subset.num_elements() as usize]
                );
                assert_eq!(budget.metrics(), (baseline, baseline + maximum, 0));
            }
            assert!(matches!(
                array
                    .retrieve_array_subset_opt::<ArrayBytes>(&subset, &options)
                    .map_err(crate::catalog::chunk_read_error),
                Err(DataServerError::ResourceExhausted)
            ));
            drop(scope);
            assert_eq!(budget.metrics().0, baseline);
            drop(permit);
            assert_eq!(budget.metrics().0, 0);
        }
        let engine = ZarrEngine::new("outer", &config).unwrap();
        assert!(engine
            .get_raster_tile(
                [0., 59., 100., 60.],
                3,
                2,
                None,
                &OutputCrs::Wgs84,
                Some("outer"),
                None,
                None
            )
            .unwrap()
            .values
            .iter_values()
            .all(|value| value == Some(17.)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_icechunk_payloads_still_return_fill_under_encoded_admission() {
    use crate::{encoded, read_budget::Budget};
    use zarrs::storage::{byte_range::ByteRange, AsyncWritableStorageTraits};
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let writer = AsyncIcechunkStore::new(repo.writable_session("main").await.unwrap());
    let key = StoreKey::new("temp/c/0/0/0").unwrap();
    writer.erase(&key).await.unwrap();
    writer
        .session()
        .write()
        .await
        .commit("missing shard")
        .execute()
        .await
        .unwrap();
    let source = Source::open("missing", &config(dir.path())).unwrap();
    let store = source.snapshot(None).unwrap().unwrap();
    let array = Array::open(store.clone(), "/temp").unwrap();
    let budget = Arc::new(Budget::new(0));
    let _scope = encoded::enter(Some(budget.clone()));
    assert!(store.get(&key).unwrap().is_none());
    let ranges = [ByteRange::from(16..32), ByteRange::Suffix(16)];
    assert!(store
        .get_partial_many(&key, Box::new(ranges.into_iter()))
        .unwrap()
        .is_none());
    let values = array
        .retrieve_array_subset_opt::<Vec<f32>>(
            &array.subset_all(),
            &crate::catalog::single_threaded_opts(),
        )
        .unwrap();
    assert!(values.iter().all(|value| value.is_nan()));
    assert_eq!(budget.metrics().0, 0);
}

/// A catalog build reserves nothing from the read budget: its coordinate
/// chunks are checked against their cap at the length the manifest gives
/// them, before Icechunk reads or allocates any of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_build_checks_coordinate_chunks_against_their_cap_from_the_manifest() {
    use crate::{catalog::MAX_COORDINATE_CHUNK_BYTES, decoded::DecodedCache, read_budget::Budget};
    use icechunk::format::{
        manifest::{ChunkPayload, ChunkRef},
        ChunkIndices, Path,
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let source = Source::open("declared", &config(dir.path())).unwrap();
    // No room in the budget at all.
    let budget = Arc::new(Budget::new(0));
    let build = |store| {
        crate::catalog::build_with_codec_setup(
            store,
            "declared",
            None,
            Arc::new(DecodedCache::new(0)),
            budget.clone(),
            crate::codec_limits::bounded_array,
        )
    };
    let catalog = build(source.snapshot(None).unwrap().unwrap()).unwrap();
    assert_eq!(catalog.times.len(), 2);
    assert_eq!(budget.metrics(), (0, 0, 0), "nothing reserved or refused");

    let mut session = repo.writable_session("main").await.unwrap();
    let (path, coords) = (Path::try_from("/lat").unwrap(), ChunkIndices(vec![0]));
    let Some(ChunkPayload::Ref(chunk)) = session.get_chunk_ref(&path, &coords).await.unwrap()
    else {
        panic!("an external latitude chunk");
    };
    assert_eq!(chunk.length, 16, "two float64 latitudes");
    // The object still holds 16 bytes; only the manifest says more.
    let length = MAX_COORDINATE_CHUNK_BYTES + 1;
    session
        .set_chunk_ref(
            path,
            coords,
            Some(ChunkPayload::Ref(ChunkRef { length, ..chunk })),
        )
        .await
        .unwrap();
    session
        .commit("declare a longer latitude chunk")
        .execute()
        .await
        .unwrap();

    let store = source.snapshot(None).unwrap().unwrap();
    source.meter().take_log();
    let error = build(store).err().expect("refused");
    assert!(
        matches!(&error, DataServerError::Engine(message) if message.contains(&format!(
            "holds {length} bytes, more than the {MAX_COORDINATE_CHUNK_BYTES} this read accepts"
        ))),
        "{error:?}"
    );
    assert_eq!(budget.metrics(), (0, 0, 0));
    let log = source.meter().take_log();
    assert!(
        log.iter().all(|(path, _)| !path.starts_with("chunks/")),
        "refused before the chunk read: {log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_maps_read_icechunk_through_render_executor() {
    // Maps, WMS, and Tiles all use acquire_raster + RenderJob::run. Exercise
    // actual async file/range reads and shard decoding inside spawn_blocking,
    // with more requests than render slots and both cold and warm payloads.
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    for (cache_mb, decoded_mb) in [(0, 0), (4, 0), (0, 4)] {
        let mut config = config(dir.path());
        config.cache_mb = Some(ds_core::config::CacheSize::Mib(cache_mb));
        config.icechunk.as_mut().unwrap().decoded_cache_mb =
            Some(ds_core::config::CacheSize::Mib(decoded_mb));
        let engine = Arc::new(ZarrEngine::new("render-executor", &config).unwrap());
        let slots = Arc::new(tokio::sync::Semaphore::new(4));
        for _ in 0..3 {
            let start = Arc::new(tokio::sync::Barrier::new(8));
            let mut requests = tokio::task::JoinSet::new();
            for _ in 0..8 {
                let (engine, slots, start) = (engine.clone(), slots.clone(), start.clone());
                requests.spawn(async move {
                    start.wait().await;
                    let (job, memory) = ds_executor::RenderJob::acquire_raster(slots, 4, 4)
                        .await
                        .unwrap();
                    let worker_memory = memory.clone();
                    let tile = job
                        .run(move || {
                            let _memory = worker_memory;
                            assert!(ds_core::deadline::current().is_some());
                            render(&engine)
                        })
                        .await
                        .expect("Icechunk render worker must complete without a panic")
                        .expect("Icechunk range reads and decoding must succeed");
                    assert!(tile.values.iter_values().all(|v| v == Some(10.0)));
                });
            }
            while let Some(result) = requests.join_next().await {
                result.unwrap();
            }
            assert_eq!(slots.available_permits(), 4);
        }
        if decoded_mb > 0 {
            let metrics = engine.decoded_cache_metrics();
            assert_eq!(
                metrics.misses, 6,
                "one fill per inner chunk across all requests"
            );
            assert!(metrics.hits > 0);
            assert!(metrics.bytes <= metrics.capacity_bytes);
        }
    }
}

/// #1309: an Icechunk store's decoded-chunk cache demands sixteen of its
/// inner chunks, each weighed as the cache weighs it: the fixture's are
/// 2 × 1 × 1 f32 values under a key of the snapshot id, the array's name
/// and three indices.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_decoded_cache_demands_sixteen_inner_chunks() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let engine = ZarrEngine::new("demand", &config(dir.path())).unwrap();
    let demand = engine.decoded_cache_demand().expect("published at load");
    assert_eq!(demand.setting, "[zarr.icechunk] decoded_cache_mb");
    assert_eq!(demand.inputs[..2], [("fields", 16), ("variables", 1)]);
    let (name, chunk) = demand.inputs[2];
    assert_eq!(name, "chunk_bytes");
    // 8 bytes of values, "temp", three u64 indices and 160 of overhead,
    // plus the snapshot id.
    let known = 8 + 4 + 3 * 8 + 160;
    assert!((known + 1..known + 64).contains(&chunk), "{chunk}");
    assert_eq!(demand.bytes, 16 * chunk);
    // #1314: its keep floor, on the payload cache, the stored chunks' own.
    let keep = engine.chunk_cache_keep().expect("published at load");
    assert_eq!((keep.keep, keep.quiet_bytes), (true, 0));
    assert_eq!(keep.inputs[0].0, "chunks");
    assert!(keep.inputs[0].1 > 0 && keep.bytes > 0, "{keep:?}");
    assert_eq!(
        engine.source.chunk_cache_id(),
        "zarr_icechunk_payload_cache"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decoded_inner_chunks_reuse_other_leads_and_preserve_deadlines_without_payload_cache() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let mut config = config(dir.path());
    config.cache_mb = Some(ds_core::config::CacheSize::Mib(0));
    config.icechunk.as_mut().unwrap().decoded_cache_mb = Some(ds_core::config::CacheSize::Mib(4));
    let engine = ZarrEngine::new("decoded", &config).unwrap();
    render(&engine).unwrap();
    let metrics = engine.decoded_cache_metrics();
    assert_eq!(metrics.misses, 6);
    assert!(
        metrics.bytes < 4096,
        "retain the small native chunks, not expanded f64 windows"
    );
    std::fs::remove_dir_all(dir.path().join("chunks")).unwrap();
    let tile = engine
        .get_raster_tile(
            [49.2, 59.2, 51.2, 59.8],
            8,
            8,
            Some(engine.get_available_times().unwrap()[1]),
            &OutputCrs::Wgs84,
            Some("temp"),
            None,
            None,
        )
        .unwrap();
    assert!(tile.values.iter_values().all(|v| v == Some(10.0)));
    assert!(engine
        .query_position("POINT(50 59.5)", None, Some(&["temp".into()]), None, None)
        .is_ok());
    assert_eq!(engine.decoded_cache_metrics().misses, 6);
    let _deadline = ds_core::deadline::enter(Some(std::time::Instant::now()));
    assert!(matches!(
        render(&engine),
        Err(DataServerError::DeadlineExceeded)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renders_reject_expired_deadlines_on_cold_and_warm_reads() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let engine = ZarrEngine::new("deadline", &config(dir.path())).unwrap();
    for _ in 0..2 {
        let scope = ds_core::deadline::enter(Some(
            std::time::Instant::now() - std::time::Duration::from_secs(1),
        ));
        assert!(matches!(
            render(&engine),
            Err(DataServerError::DeadlineExceeded)
        ));
        drop(scope);
        assert!(render(&engine).is_ok());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_payloads_stay_cached_across_snapshot_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let engine = ZarrEngine::new("cache-refresh", &config(dir.path())).unwrap();
    render(&engine).unwrap();
    let version = engine.content_version();
    let writer = Arc::new(AsyncIcechunkStore::new(
        repo.writable_session("main").await.unwrap(),
    ));
    let mut group = zarrs::group::Group::async_open(writer.clone(), "/")
        .await
        .unwrap();
    group
        .attributes_mut()
        .insert("description".into(), "metadata revision".into());
    group.async_store_metadata().await.unwrap();
    writer
        .session()
        .write()
        .await
        .commit("metadata only")
        .execute()
        .await
        .unwrap();
    std::fs::remove_dir_all(dir.path().join("chunks")).unwrap();
    engine.poll_once();
    assert_ne!(
        version,
        engine.content_version(),
        "new snapshot must publish"
    );
    assert!(render(&engine)
        .unwrap()
        .values
        .iter_values()
        .all(|v| v == Some(10.0)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn irregular_grid_map_matches_position_sample() {
    let dir = tempfile::tempdir().unwrap();
    fixture(dir.path()).await;
    let engine = ZarrEngine::new("irregular", &config(dir.path())).unwrap();
    let ds_core::model::CoverageResponse::Single(result) = engine
        .query_position("POINT(50 59.5)", None, Some(&["temp".into()]), None, None)
        .unwrap()
    else {
        panic!("single coverage")
    };
    assert_eq!(result.ranges["temp"].values, vec![Some(10.0); 2]);
    assert!(render(&engine)
        .unwrap()
        .values
        .iter_values()
        .all(|v| v == Some(10.0)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_swaps_snapshots_preserves_old_readers_and_versions_render_content() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let mut config = config(dir.path());
    config.cache_mb = Some(ds_core::config::CacheSize::Mib(0));
    config.icechunk.as_mut().unwrap().decoded_cache_mb = Some(ds_core::config::CacheSize::Mib(4));
    let engine = ZarrEngine::new("refresh", &config).unwrap();
    render(&engine).unwrap();
    let old = engine.catalog.load_full();
    let version = engine.content_version();
    assert_ne!(version, 0);
    engine.poll_once();
    assert!(
        Arc::ptr_eq(&old, &engine.catalog.load_full()),
        "unchanged HEAD retains the catalog and caches"
    );
    assert_eq!(version, engine.content_version());
    assert_eq!(
        version,
        ZarrEngine::new("rebuild", &config)
            .unwrap()
            .content_version()
    );

    commit_values(&repo, 20.0).await;
    engine.poll_once();
    assert_ne!(
        version,
        engine.content_version(),
        "same-time correction invalidates rendered images"
    );
    assert!(render(&engine)
        .unwrap()
        .values
        .iter_values()
        .all(|v| v == Some(20.0)));
    let old_window = old
        .read_window(&old.vars[0], None, 0, [49.0, 59.1, 51.0, 59.9])
        .unwrap()
        .unwrap();
    assert_eq!(
        old_window.sample(50.0, 59.5),
        Some(10.0),
        "in-flight readers remain pinned"
    );
    let version = engine.content_version();
    engine.poll_once();
    assert_eq!(version, engine.content_version());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_snapshot_and_tag_do_not_follow_branch_commits() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let snapshot = repo
        .resolve_version(&VersionInfo::BranchTipRef("main".into()))
        .await
        .unwrap();
    repo.create_tag("fixed", &snapshot).await.unwrap();
    let mut pinned_config = config(dir.path());
    let ic = pinned_config.icechunk.as_mut().unwrap();
    ic.branch = None;
    ic.snapshot = Some(snapshot.to_string());
    let pinned = ZarrEngine::new("pinned", &pinned_config).unwrap();
    let ic = pinned_config.icechunk.as_mut().unwrap();
    ic.snapshot = None;
    ic.tag = Some("fixed".into());
    let tagged = ZarrEngine::new("tagged", &pinned_config).unwrap();
    commit_values(&repo, 20.0).await;
    for engine in [pinned, tagged] {
        let version = engine.content_version();
        engine.poll_once();
        assert_eq!(version, engine.content_version());
        assert!(render(&engine)
            .unwrap()
            .values
            .iter_values()
            .all(|v| v == Some(10.0)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_refresh_keeps_catalog_and_retries_the_same_revision() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path()).await;
    let engine = ZarrEngine::new("retry", &config(dir.path())).unwrap();
    let old = engine.catalog.load_full();
    let writer = Arc::new(AsyncIcechunkStore::new(
        repo.writable_session("main").await.unwrap(),
    ));
    let time = Array::async_open(writer.clone(), "/time").await.unwrap();
    time.async_store_chunk(&[0], vec![24.0f64, 30.0])
        .await
        .unwrap();
    writer
        .session()
        .write()
        .await
        .commit("new times")
        .execute()
        .await
        .unwrap();
    // A temporary backend failure must not advance the published snapshot ID.
    let chunks = dir.path().join("chunks");
    let held = dir.path().join("held-chunks");
    std::fs::rename(&chunks, &held).unwrap();
    engine.poll_once();
    assert!(Arc::ptr_eq(&old, &engine.catalog.load_full()));
    std::fs::rename(held, chunks).unwrap();
    engine.poll_once();
    assert_ne!(old.revision, engine.catalog.load().revision);
    assert_ne!(old.times, engine.catalog.load().times);
}

fn public_aifs_config() -> ZarrConfig {
    ZarrConfig {
        data_path: None,
        endpoint: Some("https://s3.us-west-2.amazonaws.com".into()),
        bucket: Some("dynamical-ecmwf-aifs-single".into()),
        path: Some("ecmwf-aifs-single-forecast/v0.1.0.icechunk".into()),
        zarr_version: None,
        parameters: Some(vec!["temperature_2m".into()]),
        poll_interval_secs: 300,
        cache_mb: Some(ds_core::config::CacheSize::Mib(0)),
        icechunk: Some(IcechunkConfig {
            decoded_cache_mb: Some(ds_core::config::CacheSize::Mib(0)),
            branch: Some("main".into()),
            tag: None,
            snapshot: None,
            region: Some("us-west-2".into()),
            force_path_style: Some(true),
        }),
    }
}

/// Compare cold/repeated/panned/animated engine reads at one fixed snapshot.
/// Network and debug-build timings are observations, never CI assertions.
#[ignore = "public S3 access; manual performance probe"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn map_cache_latency_probe() {
    use std::time::Instant;
    let mut config = public_aifs_config();
    let mut baseline = Vec::new();
    for (cache_mb, decoded_mb) in [(0, 0), (256, 0), (256, 256)] {
        config.cache_mb = Some(ds_core::config::CacheSize::Mib(cache_mb));
        config.icechunk.as_mut().unwrap().decoded_cache_mb =
            Some(ds_core::config::CacheSize::Mib(decoded_mb));
        let engine = ZarrEngine::new("cache-probe", &config).unwrap();
        let cat = engine.catalog.load_full();
        let ic = config.icechunk.as_mut().unwrap();
        ic.branch = None;
        ic.snapshot = cat.revision.clone();
        eprintln!(
            "snapshot={:?} cache_mb={cache_mb} decoded_mb={decoded_mb}",
            cat.revision
        );
        let times = engine.get_available_times().unwrap();
        for (i, (name, bbox, time)) in [
            ("cold", [20., 55., 30., 65.], times[0]),
            ("repeat", [20., 55., 30., 65.], times[0]),
            ("pan", [20.1, 55., 30.1, 65.], times[0]),
            ("next lead", [20., 55., 30., 65.], times[1]),
        ]
        .into_iter()
        .enumerate()
        {
            let start = Instant::now();
            let tile = engine
                .get_raster_tile(
                    bbox,
                    128,
                    128,
                    Some(time),
                    &OutputCrs::Wgs84,
                    Some("temperature_2m"),
                    None,
                    None,
                )
                .unwrap();
            let elapsed = start.elapsed();
            let values: Vec<_> = tile.values.iter_values().collect();
            assert!(values.iter().any(Option::is_some));
            eprintln!(
                "cache_mb={cache_mb} decoded_mb={decoded_mb} {name}: {} ms {:?}",
                elapsed.as_millis(),
                engine.decoded_cache_metrics()
            );
            if cache_mb == 0 {
                baseline.push(values);
            } else {
                assert_eq!(values, baseline[i], "cache must not change pixels");
            }
        }
    }
}

/// Four cold inner chunks, fresh clients/caches, alternating measurement order.
#[ignore = "public S3 access; manual performance probe"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunk_concurrency_latency_probe() {
    use crate::decoded::{DecodedArray, DecodedCache};
    use zarrs::array::ArrayShardedExt;
    let mut config = public_aifs_config();
    let mut baseline = None;
    for parallelism in [1, 4, 4, 1, 1, 4] {
        let source = Source::open("chunk-probe", &config).unwrap();
        let store = source.snapshot(None).unwrap().unwrap();
        let ic = config.icechunk.as_mut().unwrap();
        ic.branch = None;
        ic.snapshot = store.revision.clone();
        let array = Array::open(store.clone(), "/temperature_2m").unwrap();
        let inner = array.effective_subchunk_shape().unwrap();
        let ndim = array.shape().len();
        let mut ranges = vec![0..1; ndim];
        for axis in ndim - 2..ndim {
            ranges[axis] = 0..array.shape()[axis].min(inner[axis].get() + 1);
        }
        let subset = ArraySubset::new_with_ranges(&ranges);
        let cache = Arc::new(DecodedCache::new(0));
        let reader =
            DecodedArray::new(&array, store.revision.as_deref(), "temperature_2m", cache).unwrap();
        let permit = crate::read_budget::BUDGET
            .reserve(&array, &subset, Some(0), true)
            .unwrap();
        assert!(permit.parallelism() >= parallelism);
        let _encoded = crate::encoded::enter(Some(crate::read_budget::BUDGET.clone()));
        let started = std::time::Instant::now();
        let bytes = reader
            .read(
                &array,
                &subset,
                &crate::catalog::single_threaded_opts(),
                parallelism,
            )
            .unwrap()
            .into_fixed()
            .unwrap()
            .into_owned();
        eprintln!(
            "snapshot={:?} subset={ranges:?} parallelism={parallelism} elapsed_ms={}",
            store.revision,
            started.elapsed().as_millis()
        );
        if let Some(expected) = &baseline {
            assert_eq!(
                &bytes, expected,
                "parallelism must not change native values"
            );
        } else {
            baseline = Some(bytes);
        }
    }
}
