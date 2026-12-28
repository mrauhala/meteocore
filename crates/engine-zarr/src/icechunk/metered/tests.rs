use super::*;
use futures::TryStreamExt as _;

async fn read_all(reader: Pin<Box<dyn AsyncBufRead + Send>>) -> Vec<u8> {
    let mut reader = reader;
    let mut body = Vec::new();
    reader.read_to_end(&mut body).await.unwrap();
    body
}

async fn storage(payload_bytes: u64) -> (MeteredStorage, Arc<Meter>, Settings) {
    let backend = icechunk::new_in_memory_storage().await.unwrap();
    let settings = backend.default_settings().await.unwrap();
    let ctx = StorageContext::unattributed(&settings);
    let chunk: Vec<u8> = (0..100).collect();
    for (path, body) in [
        ("chunks/0123456789ABCDEF", chunk),
        ("manifests/0123456789ABCDEF", b"manifest".to_vec()),
        ("chunksfile", b"not a chunk".to_vec()),
    ] {
        backend
            .put_object(&ctx, path, body.into(), None, vec![], None)
            .await
            .unwrap();
    }
    let meter = Arc::new(Meter::new(payload_bytes));
    (MeteredStorage::new(backend, meter.clone()), meter, settings)
}

#[tokio::test]
async fn counts_requests_and_body_bytes_of_every_read() {
    let (storage, meter, settings) = storage(1024 * 1024).await;
    let ctx = StorageContext::unattributed(&settings);

    let (stream, _) = storage
        .get_object_range(&ctx, "manifests/0123456789ABCDEF", None)
        .await
        .unwrap();
    let body: Vec<Bytes> = stream.try_collect().await.unwrap();
    assert_eq!(body.concat(), b"manifest");
    assert_eq!(meter.counts(), (1, 8));

    // Unranged and non-chunk reads take the trait's path, counted per part.
    let (reader, _) = storage.get_object(&ctx, "chunksfile", None).await.unwrap();
    assert_eq!(read_all(reader).await, b"not a chunk");
    assert_eq!(meter.counts(), (2, 19));

    match storage
        .get_object_conditional(&ctx, "manifests/0123456789ABCDEF", None)
        .await
        .unwrap()
    {
        GetModifiedResult::Modified { data, .. } => assert_eq!(read_all(data).await, b"manifest"),
        other => panic!("unconditional read returned {other}"),
    }
    assert_eq!(meter.counts(), (3, 27));

    let listed: Vec<_> = storage
        .list_objects(&ctx, "chunks")
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert!(!listed.is_empty());
    assert_eq!(
        meter.counts(),
        (4, 27),
        "a listing is a request, not body bytes"
    );
    assert_eq!(
        meter
            .take_log()
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>(),
        [
            "manifests/0123456789ABCDEF",
            "chunksfile",
            "manifests/0123456789ABCDEF",
            "chunks"
        ]
    );
}

#[tokio::test]
async fn chunk_ranges_are_cached_by_path_and_range() {
    let (storage, meter, settings) = storage(1024 * 1024).await;
    let ctx = StorageContext::unattributed(&settings);
    let path = "chunks/0123456789ABCDEF";

    let (reader, _) = storage
        .get_object(&ctx, path, Some(&(10..60)))
        .await
        .unwrap();
    assert_eq!(read_all(reader).await, (10..60).collect::<Vec<u8>>());
    // The in-memory backend's settings split a range into several parts,
    // each a request.
    let (parts, bytes) = meter.counts();
    assert!(parts >= 1);
    assert_eq!(bytes, 50);
    let (reader, _) = storage
        .get_object(&ctx, path, Some(&(10..60)))
        .await
        .unwrap();
    assert_eq!(read_all(reader).await, (10..60).collect::<Vec<u8>>());
    assert_eq!(meter.counts(), (parts, 50), "the second read is a hit");
    let (reader, _) = storage
        .get_object(&ctx, path, Some(&(0..10)))
        .await
        .unwrap();
    assert_eq!(read_all(reader).await, (0..10).collect::<Vec<u8>>());
    assert!(meter.counts().0 > parts, "another range is another entry");
    assert_eq!(meter.counts().1, 60);

    let cache = meter.payload_metrics();
    assert_eq!((cache.hits, cache.misses), (1, 2));
    assert_eq!(cache.capacity_bytes, 1024 * 1024);
    assert!(cache.bytes >= 60, "{cache:?}");
}

#[tokio::test]
async fn a_zero_payload_budget_keeps_nothing() {
    let (storage, meter, settings) = storage(0).await;
    let ctx = StorageContext::unattributed(&settings);
    let mut requests = Vec::new();
    for _ in 0..2 {
        let (reader, _) = storage
            .get_object(&ctx, "chunks/0123456789ABCDEF", Some(&(0..100)))
            .await
            .unwrap();
        assert_eq!(read_all(reader).await.len(), 100);
        requests.push(meter.counts().0);
    }
    assert_eq!(requests[1], 2 * requests[0], "both reads are fetched");
    assert_eq!(meter.counts().1, 200);
    let cache = meter.payload_metrics();
    assert_eq!((cache.hits, cache.misses, cache.bytes), (0, 2, 0));
    assert_eq!(cache.capacity_bytes, 0);
}

/// Fetch `range` ahead as a query's prefetch does: plan it, read it in its
/// own scope, finish it.
async fn ahead(storage: &MeteredStorage, ctx: &StorageContext<'_>, range: Range<u64>) -> bool {
    let Some(ahead) = storage.meter.plan_ahead(range.end - range.start) else {
        return false;
    };
    let read = async {
        let (reader, _) = storage
            .get_object(ctx, "chunks/0123456789ABCDEF", Some(&range))
            .await
            .unwrap();
        read_all(reader).await;
    };
    let ahead = Arc::new(ahead);
    PREFETCH.scope(ahead.clone(), read).await;
    ahead.end(Prefetched::Skipped);
    true
}

/// A range fetched ahead waits outside the payload cache and touches it
/// only as its decode's read does: that read misses, takes the range, and
/// fills the cache as a read from storage would (#1353).
#[tokio::test]
async fn a_range_fetched_ahead_reaches_the_payload_cache_as_its_decodes_miss() {
    let (storage, meter, settings) = storage(1024 * 1024).await;
    let ctx = StorageContext::unattributed(&settings);
    let path = "chunks/0123456789ABCDEF";
    let read = |range: Range<u64>| {
        let storage = &storage;
        let ctx = &ctx;
        async move {
            let (reader, _) = storage.get_object(ctx, path, Some(&range)).await.unwrap();
            read_all(reader).await
        }
    };
    let cache = |meter: &Meter| {
        let cache = meter.payload_metrics();
        (cache.hits, cache.misses, cache.bytes)
    };

    assert!(ahead(&storage, &ctx, 0..40).await);
    let requests = meter.counts().0;
    assert!(requests > 0);
    assert_eq!(cache(&meter), (0, 0, 0), "staged, not cached");
    assert_eq!(meter.staged_bytes(), staging::weight(40));
    assert!(ahead(&storage, &ctx, 0..40).await, "staged once");
    assert_eq!(meter.counts().0, requests);
    assert_eq!(meter.prefetched(), [0, 0, 1, 0, 0, 0], "the second skipped");

    // The decode: a miss, served from staging, filling the cache.
    assert_eq!(read(0..40).await, (0..40).collect::<Vec<u8>>());
    assert_eq!(meter.counts().0, requests, "no request");
    let (hits, misses, bytes) = cache(&meter);
    assert_eq!((hits, misses), (0, 1));
    assert!(bytes >= 40);
    assert_eq!(meter.staged_bytes(), 0);
    assert_eq!(meter.prefetched(), [1, 0, 1, 0, 0, 0], "used");
    // Taken: the next read hits the cache, and a fetch ahead of a cached
    // range is skipped and touches nothing.
    read(0..40).await;
    assert!(ahead(&storage, &ctx, 0..40).await);
    assert_eq!(cache(&meter), (1, 1, bytes));
    assert_eq!(meter.counts().0, requests);
    assert_eq!(meter.prefetched(), [1, 0, 2, 0, 0, 0]);
}

/// Without a payload cache there is no room to stage in: nothing is
/// fetched ahead, and the plan counts it serial.
#[tokio::test]
async fn without_a_payload_cache_nothing_is_fetched_ahead() {
    let (storage, meter, settings) = storage(0).await;
    let ctx = StorageContext::unattributed(&settings);
    assert!(!ahead(&storage, &ctx, 0..40).await);
    assert_eq!(meter.counts().0, 0);
    assert_eq!(meter.prefetched(), [0, 0, 0, 1, 0, 0]);
}

/// Staging empties at the scrapes of an idle repository: what waited out
/// its time is dropped, counted unused, and the gauge falls.
#[tokio::test]
async fn an_idle_repositorys_staged_ranges_are_dropped_at_its_scrapes() {
    let (storage, meter, settings) = storage(1024 * 1024).await;
    let ctx = StorageContext::unattributed(&settings);
    assert!(ahead(&storage, &ctx, 0..40).await);
    let now = Instant::now();
    assert_eq!(meter.staged_bytes_at(now), staging::weight(40));
    assert_eq!(meter.staged_bytes_at(now + staging::HELD_FOR), 0);
    assert_eq!(meter.prefetched(), [0, 1, 0, 0, 0, 0], "unused");
}

/// A chunk range is read whole into a buffer of its length, which a
/// manifest gives: past the longest a chunk read may take, it is refused
/// before a buffer or a request.
#[tokio::test]
async fn chunk_ranges_past_the_longest_chunk_read_are_refused_before_a_request() {
    let (storage, meter, settings) = storage(1024 * 1024).await;
    let ctx = StorageContext::unattributed(&settings);
    let path = "chunks/0123456789ABCDEF";
    // Past the 100-byte object too, so no read could succeed either way.
    for range in [1000..1001 + MAX_CHUNK_RANGE_BYTES, 0..u64::MAX] {
        let error = storage
            .get_object(&ctx, path, Some(&range))
            .await
            .err()
            .expect("refused");
        assert!(
            error.to_string().contains("bytes a chunk read may take"),
            "{error}"
        );
    }
    assert_eq!(meter.counts(), (0, 0));
    assert!(meter.take_log().is_empty());
    let (reader, _) = storage
        .get_object(&ctx, path, Some(&(0..100)))
        .await
        .unwrap();
    assert_eq!(read_all(reader).await, (0..100).collect::<Vec<u8>>());
}

/// A ranged metadata read, as of a manifest at the size its snapshot gives
/// it, past the largest metadata object is refused before a request.
#[tokio::test]
async fn metadata_ranges_past_the_largest_metadata_object_are_refused_before_a_request() {
    let (storage, meter, settings) = storage(0).await;
    let ctx = StorageContext::unattributed(&settings);
    let path = "manifests/0123456789ABCDEF";
    let error = storage
        .get_object(&ctx, path, Some(&(1000..1001 + MAX_METADATA_BYTES)))
        .await
        .err()
        .expect("refused");
    assert!(
        error
            .to_string()
            .contains("bytes a metadata object may hold"),
        "{error}"
    );
    assert_eq!(meter.counts(), (0, 0));
    let (reader, _) = storage.get_object(&ctx, path, Some(&(0..8))).await.unwrap();
    assert_eq!(read_all(reader).await, b"manifest");
}

#[tokio::test]
async fn metadata_bodies_stop_at_their_limit() {
    let body = || -> Pin<Box<dyn AsyncBufRead + Send>> {
        Box::pin(Cursor::new(Bytes::from_static(b"0123456789")))
    };
    assert_eq!(
        read_metadata(body(), "refs/main", 10).await.unwrap(),
        (Bytes::from_static(b"0123456789"), 10)
    );
    let error = read_metadata(body(), "refs/main", 9).await.unwrap_err();
    assert!(
        error.to_string().contains("larger than the 9 bytes"),
        "{error}"
    );
}

/// A zstd frame of `blocks` one-byte RLE blocks: with `declared`, a single
/// segment declaring that many decoded bytes; without, no size and a
/// 128 KiB window, so each block may decode to 128 KiB.
fn rle_frame(declared: Option<u64>, blocks: usize) -> Vec<u8> {
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD];
    match declared {
        Some(size) => {
            frame.push(0b1110_0000);
            frame.extend(size.to_le_bytes());
        }
        None => frame.extend([0, 7 << 3]),
    }
    for block in 0..blocks {
        let last = u32::from(block + 1 == blocks);
        let header = last | (1 << 1) | (1 << 3);
        frame.extend(&header.to_le_bytes()[..3]);
        frame.push(0);
    }
    frame
}

/// An Icechunk binary object: its header, then `frame`.
fn icechunk_object(frame: &[u8]) -> Vec<u8> {
    use icechunk::format::format_constants::{
        ICECHUNK_FILE_HEADER_LEN, ICECHUNK_FORMAT_MAGIC_BYTES,
    };
    let mut object = ICECHUNK_FORMAT_MAGIC_BYTES.to_vec();
    object.resize(ICECHUNK_FILE_HEADER_LEN, 0);
    object.extend(frame);
    object
}

/// Icechunk decodes a metadata object whole once it has read it, sized by
/// what its frame declares or growing without one. Here an object that may
/// decode past the ceiling is refused before Icechunk has its bytes; none
/// is decoded.
#[tokio::test]
async fn metadata_that_may_decode_past_the_ceiling_is_refused_before_icechunk_has_it() {
    let (storage, _meter, settings) = storage(0).await;
    let ctx = StorageContext::unattributed(&settings);
    let past_in_blocks = usize::try_from(MAX_METADATA_DECODED_BYTES / (128 << 10)).unwrap() + 1;
    let written = zstd::bulk::compress(b"a snapshot", 3).unwrap();
    let objects = [
        (
            "snapshots/declared",
            icechunk_object(&rle_frame(Some(MAX_METADATA_DECODED_BYTES + 1), 1)),
            false,
        ),
        (
            "snapshots/blocks",
            icechunk_object(&rle_frame(None, past_in_blocks)),
            false,
        ),
        (
            "snapshots/unbounded",
            icechunk_object(b"not a frame"),
            false,
        ),
        (
            "snapshots/at-ceiling",
            icechunk_object(&rle_frame(Some(MAX_METADATA_DECODED_BYTES), 1)),
            true,
        ),
        (
            "snapshots/within-blocks",
            icechunk_object(&rle_frame(None, past_in_blocks - 1)),
            true,
        ),
        ("snapshots/written", icechunk_object(&written), true),
        (
            "config.yaml",
            b"inline_chunk_threshold_bytes: 0\n".to_vec(),
            true,
        ),
    ];
    for (path, body, readable) in objects {
        storage
            .backend
            .put_object(&ctx, path, body.clone().into(), None, vec![], None)
            .await
            .unwrap();
        let read = storage.get_object(&ctx, path, None).await;
        let conditional = storage.get_object_conditional(&ctx, path, None).await;
        if readable {
            assert_eq!(read_all(read.unwrap().0).await, body, "{path}");
            match conditional.unwrap() {
                GetModifiedResult::Modified { data, .. } => {
                    assert_eq!(read_all(data).await, body, "{path}")
                }
                other => panic!("{path}: {other}"),
            }
        } else {
            for error in [read.err().unwrap(), conditional.err().unwrap()] {
                assert!(
                    error.to_string().contains("may decode to more than"),
                    "{path}: {error}"
                );
            }
        }
    }
}
