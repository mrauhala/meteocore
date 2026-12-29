use super::*;
use zarrs::{
    array::codec::bytes_to_bytes::blosc::{BloscCompressor, BloscShuffleMode},
    storage::byte_range::ByteRange,
};

#[cfg(feature = "icechunk")]
#[path = "blosc_async_tests.rs"]
mod asynchronous;

pub(super) fn codec() -> BoundedCodec {
    configured(BloscCompressor::LZ4, BloscShuffleMode::Shuffle, 4)
}

pub(super) fn configured(
    compressor: BloscCompressor,
    shuffle: BloscShuffleMode,
    typesize: usize,
) -> BoundedCodec {
    BoundedCodec {
        inner: Arc::new(
            BloscCodec::new(
                compressor,
                1.try_into().unwrap(),
                Some(64),
                shuffle,
                Some(typesize),
            )
            .unwrap(),
        ),
        kind: Kind::Blosc,
    }
}

#[test]
fn blosc_full_and_partial_reads_preserve_compressors_and_shuffle_modes() {
    let options = crate::catalog::single_threaded_opts();
    let raw: Vec<u8> = (0..1024u32).flat_map(u32::to_le_bytes).collect();
    for compressor in [
        BloscCompressor::BloscLZ,
        BloscCompressor::LZ4,
        BloscCompressor::Zlib,
        BloscCompressor::Zstd,
    ] {
        for shuffle in [
            BloscShuffleMode::NoShuffle,
            BloscShuffleMode::Shuffle,
            BloscShuffleMode::BitShuffle,
        ] {
            let codec = Arc::new(configured(compressor, shuffle, 4));
            let encoded = codec
                .encode(Cow::Borrowed(&raw), &options)
                .unwrap()
                .into_owned();
            let repr = BytesRepresentation::FixedSize(raw.len() as u64);
            assert_eq!(
                codec
                    .decode(Cow::Borrowed(&encoded), &repr, &options)
                    .unwrap(),
                raw
            );
            let partial = codec
                .partial_decoder(Arc::new(Cow::Owned(encoded)), &repr, &options)
                .unwrap();
            assert!(partial.supports_partial_decode(), "retain Blosc getitem");
            let values = partial
                .partial_decode_many(
                    Box::new(
                        [
                            ByteRange::FromStart(4, Some(12)),
                            ByteRange::FromStart(60, Some(20)),
                            ByteRange::Suffix(8),
                        ]
                        .into_iter(),
                    ),
                    &options,
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                values,
                [
                    Cow::Borrowed(&raw[4..16]),
                    Cow::Borrowed(&raw[60..80]),
                    Cow::Borrowed(&raw[raw.len() - 8..])
                ]
            );
        }
    }
}

#[test]
fn blosc_partial_reads_return_exact_unaligned_byte_ranges() {
    let options = crate::catalog::single_threaded_opts();
    // Lengths 519 and 517 leave a final partial element that getitem's element
    // indices cannot address; every frame spans several 128-byte blocks.
    for (typesize, length) in [(4, 512), (4, 519), (8, 517)] {
        let raw: Vec<u8> = (0..length as u32 / 4 + 1)
            .flat_map(|n| (n / 3).to_le_bytes())
            .take(length)
            .collect();
        let size = length as u64;
        let mut ranges: Vec<_> = (0..=size).map(ByteRange::Suffix).collect();
        for start in 0..=size {
            ranges.push(ByteRange::FromStart(start, None));
            for len in [0, 1, 2, 3, 5, 7, 9, 17, 127, 128, 129] {
                if start + len <= size {
                    ranges.push(ByteRange::FromStart(start, Some(len)));
                }
            }
        }
        for shuffle in [
            BloscShuffleMode::NoShuffle,
            BloscShuffleMode::Shuffle,
            BloscShuffleMode::BitShuffle,
        ] {
            let codec = Arc::new(configured(BloscCompressor::LZ4, shuffle, typesize));
            let encoded = codec
                .encode(Cow::Borrowed(&raw), &options)
                .unwrap()
                .into_owned();
            assert_eq!(usize::from(encoded[3]), typesize);
            for repr in [
                BytesRepresentation::FixedSize(size),
                BytesRepresentation::BoundedSize(size + 16),
            ] {
                let decoder = codec
                    .clone()
                    .partial_decoder(Arc::new(Cow::Owned(encoded.clone())), &repr, &options)
                    .unwrap();
                let values = decoder
                    .partial_decode_many(Box::new(ranges.iter().copied()), &options)
                    .unwrap()
                    .unwrap();
                assert_eq!(values.len(), ranges.len());
                for (range, value) in ranges.iter().zip(values) {
                    let bytes = range.to_range(size);
                    assert_eq!(
                        value.as_ref(),
                        &raw[bytes.start as usize..bytes.end as usize],
                        "{range:?} of {length} bytes, typesize {typesize}, {shuffle:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn blosc_unaligned_ranges_stay_block_level_except_the_final_partial_element() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let raw: Vec<u8> = (0..130u32).flat_map(u32::to_le_bytes).take(519).collect();
    let mut encoded = codec
        .encode(Cow::Borrowed(&raw), &options)
        .unwrap()
        .into_owned();
    let block = u32::from_le_bytes(encoded[8..12].try_into().unwrap()) as usize;
    let last = raw.len().div_ceil(block) - 1;
    const MEMCPYED: u8 = 0x02;
    assert!(last > 1 && encoded[2] & MEMCPYED == 0, "compressed blocks");
    // Point the last block outside the frame. c-blosc rejects that offset, so
    // a full decode fails while getitem over earlier blocks never reads it.
    encoded[16 + 4 * last..20 + 4 * last].copy_from_slice(&u32::MAX.to_le_bytes());
    let decoder = codec
        .partial_decoder(
            Arc::new(Cow::Owned(encoded)),
            &BytesRepresentation::BoundedSize(1024),
            &options,
        )
        .unwrap();
    for (start, end) in [
        (0, 4),
        (1, 7),
        (block - 3, block + 3),
        (2, last * block - 1),
    ] {
        let range = ByteRange::FromStart(start as u64, Some((end - start) as u64));
        let value = decoder.partial_decode(range, &options).unwrap().unwrap();
        assert_eq!(value.as_ref(), &raw[start..end], "{range:?}");
    }
    // The final partial element (bytes 516..519) needs the corrupt block.
    for range in [
        ByteRange::FromStart(0, None),
        ByteRange::Suffix(1),
        ByteRange::FromStart(517, Some(1)),
    ] {
        assert!(
            decoder.partial_decode(range, &options).is_err(),
            "{range:?}"
        );
    }
}

/// Counts full decodes by the partial decoder's fallback, and leaves the
/// last `short` bytes out of each.
#[derive(Debug)]
struct CountingDecodes {
    inner: Arc<dyn BytesToBytesCodecTraits>,
    decodes: std::sync::atomic::AtomicUsize,
    short: usize,
}

impl ExtensionName for CountingDecodes {
    fn name(&self, version: ZarrVersion) -> Option<Cow<'static, str>> {
        self.inner.name(version)
    }
}

impl CodecTraits for CountingDecodes {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn configuration(
        &self,
        version: ZarrVersion,
        options: &CodecMetadataOptions,
    ) -> Option<Configuration> {
        self.inner.configuration(version, options)
    }

    fn partial_decoder_capability(&self) -> PartialDecoderCapability {
        self.inner.partial_decoder_capability()
    }

    fn partial_encoder_capability(&self) -> PartialEncoderCapability {
        self.inner.partial_encoder_capability()
    }
}

impl BytesToBytesCodecTraits for CountingDecodes {
    fn into_dyn(self: Arc<Self>) -> Arc<dyn BytesToBytesCodecTraits> {
        self
    }

    fn recommended_concurrency(
        &self,
        representation: &BytesRepresentation,
    ) -> Result<RecommendedConcurrency, CodecError> {
        self.inner.recommended_concurrency(representation)
    }

    fn encoded_representation(&self, representation: &BytesRepresentation) -> BytesRepresentation {
        self.inner.encoded_representation(representation)
    }

    fn encode<'a>(
        &self,
        bytes: ArrayBytesRaw<'a>,
        options: &CodecOptions,
    ) -> Result<ArrayBytesRaw<'a>, CodecError> {
        self.inner.encode(bytes, options)
    }

    fn decode<'a>(
        &self,
        bytes: ArrayBytesRaw<'a>,
        representation: &BytesRepresentation,
        options: &CodecOptions,
    ) -> Result<ArrayBytesRaw<'a>, CodecError> {
        self.decodes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut output = self
            .inner
            .decode(bytes, representation, options)?
            .into_owned();
        output.truncate(output.len() - self.short);
        Ok(output.into())
    }
}

#[test]
fn a_blosc_decode_is_as_long_as_its_frame_states_under_every_representation() {
    let options = crate::catalog::single_threaded_opts();
    let raw = vec![7u8; 1026];
    for (short, ok) in [(0, true), (1, false)] {
        let codec = Arc::new(BoundedCodec {
            inner: Arc::new(CountingDecodes {
                inner: codec().inner,
                decodes: Default::default(),
                short,
            }),
            kind: Kind::Blosc,
        });
        let encoded = codec
            .encode(Cow::Borrowed(&raw), &options)
            .unwrap()
            .into_owned();
        for repr in [
            BytesRepresentation::FixedSize(1026),
            BytesRepresentation::BoundedSize(1026),
            BytesRepresentation::BoundedSize(4096),
        ] {
            let full = codec.decode(Cow::Borrowed(&encoded), &repr, &options);
            // Typesize 4: the last two bytes take the partial decoder's own
            // full decode.
            let partial = codec
                .clone()
                .partial_decoder(Arc::new(Cow::Owned(encoded.clone())), &repr, &options)
                .unwrap()
                .partial_decode(ByteRange::FromStart(0, Some(1026)), &options)
                .map(|bytes| bytes.unwrap().into_owned());
            if ok {
                assert_eq!(full.unwrap(), raw);
                assert_eq!(partial.unwrap(), raw);
            } else {
                for error in [full.unwrap_err(), partial.unwrap_err()] {
                    assert!(
                        error.to_string().contains("does not match its frame"),
                        "{repr:?}: {error}"
                    );
                }
            }
        }
    }
}

#[test]
fn blosc_partial_batches_share_one_full_decode_for_the_final_partial_element() {
    use std::sync::atomic::Ordering::SeqCst;
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(CountingDecodes {
        inner: codec().inner,
        decodes: Default::default(),
        short: 0,
    });
    let whole = ByteRange::FromStart(0, None);
    let tail = ByteRange::Suffix(3);
    let inner = ByteRange::FromStart(1, Some(6));
    for (length, batches, decodes) in [
        (
            519,
            vec![
                vec![whole, tail],
                vec![tail, whole],
                vec![whole, whole],
                vec![
                    whole,
                    inner,
                    ByteRange::FromStart(510, Some(8)),
                    whole,
                    tail,
                ],
            ],
            1,
        ),
        // Aligned frames and ranges before the partial element stay on getitem.
        (512, vec![vec![whole, tail, whole]], 0),
        (
            519,
            vec![vec![inner, ByteRange::FromStart(0, Some(516))]],
            0,
        ),
    ] {
        let raw: Vec<u8> = (0..130u32)
            .flat_map(u32::to_le_bytes)
            .take(length)
            .collect();
        let encoded = codec
            .encode(Cow::Borrowed(&raw), &options)
            .unwrap()
            .into_owned();
        let input: Arc<dyn BytesPartialDecoderTraits> = Arc::new(Cow::Owned(encoded));
        let decoder = super::blosc::PartialDecoder::new(
            input,
            codec.clone(),
            BytesRepresentation::BoundedSize(1024),
        );
        for ranges in batches {
            let before = codec.decodes.load(SeqCst);
            let values = decoder
                .partial_decode_many(Box::new(ranges.clone().into_iter()), &options)
                .unwrap()
                .unwrap();
            assert_eq!(codec.decodes.load(SeqCst) - before, decodes, "{ranges:?}");
            assert_eq!(values.len(), ranges.len());
            for (range, value) in ranges.iter().zip(values) {
                let bytes = range.to_range(length as u64);
                assert_eq!(
                    value.as_ref(),
                    &raw[bytes.start as usize..bytes.end as usize],
                    "{range:?} in {ranges:?}"
                );
            }
        }
    }
}

#[test]
fn stacked_gzip_blosc_zstd_partial_reads_return_exact_intermediate_bytes() {
    let options = crate::catalog::single_threaded_opts();
    let [gzip, zstd] = super::tests::codecs().map(Arc::new);
    // Blosc typesize 4 over an opaque gzip stream whose length is usually
    // not a multiple of four (#780).
    let blosc = Arc::new(configured(
        BloscCompressor::LZ4,
        BloscShuffleMode::Shuffle,
        4,
    ));
    let mut unaligned = 0;
    for count in 16..24u32 {
        let raw: Vec<u8> = (0..count).flat_map(|n| (n as f32).to_le_bytes()).collect();
        let fixed = BytesRepresentation::FixedSize(raw.len() as u64);
        let gzip_repr = gzip.encoded_representation(&fixed);
        let blosc_repr = blosc.encoded_representation(&gzip_repr);
        let stream = gzip
            .encode(Cow::Borrowed(&raw), &options)
            .unwrap()
            .into_owned();
        let stored = zstd
            .encode(
                blosc.encode(Cow::Borrowed(&stream), &options).unwrap(),
                &options,
            )
            .unwrap()
            .into_owned();
        unaligned += usize::from(stream.len() % 4 != 0);
        let input = zstd
            .clone()
            .partial_decoder(Arc::new(Cow::Owned(stored)), &blosc_repr, &options)
            .unwrap();
        let intermediate = blosc
            .clone()
            .partial_decoder(input, &gzip_repr, &options)
            .unwrap();
        let size = stream.len() as u64;
        let ranges = [
            ByteRange::FromStart(0, None),
            ByteRange::FromStart(1, Some(6)),
            ByteRange::FromStart(size - 5, Some(3)),
            ByteRange::Suffix(3),
            ByteRange::FromStart(size, None),
        ];
        let values = intermediate
            .partial_decode_many(Box::new(ranges.into_iter()), &options)
            .unwrap()
            .unwrap();
        for (range, value) in ranges.iter().zip(values) {
            let bytes = range.to_range(size);
            assert_eq!(
                value.as_ref(),
                &stream[bytes.start as usize..bytes.end as usize],
                "{range:?} of a {size}-byte gzip stream"
            );
        }
        let decoded = gzip
            .clone()
            .partial_decoder(intermediate, &fixed, &options)
            .unwrap();
        assert_eq!(decoded.decode(&options).unwrap().unwrap(), raw);
        assert_eq!(
            decoded
                .partial_decode(ByteRange::FromStart(4, Some(8)), &options)
                .unwrap()
                .unwrap()
                .as_ref(),
            &raw[4..12]
        );
    }
    assert!(unaligned > 0, "some gzip stream leaves a partial element");
}

#[test]
fn blosc_frame_size_mismatches_fail_before_full_or_partial_decoding() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let encoded = codec
        .encode(Cow::Owned(vec![0; 1024 * 1024]), &options)
        .unwrap()
        .into_owned();
    for repr in [
        BytesRepresentation::FixedSize(16),
        BytesRepresentation::BoundedSize(16),
        BytesRepresentation::UnboundedSize,
    ] {
        // Zero capacity also proves invalid frame/representation pairs fail
        // before admission and any output or native scratch allocation.
        let budget = Arc::new(crate::read_budget::Budget::new(0));
        let _scope = crate::encoded::enter(Some(budget.clone()));
        let error = codec
            .decode(Cow::Borrowed(&encoded), &repr, &options)
            .unwrap_err();
        assert!(matches!(
            crate::catalog::chunk_read_error(error.into()),
            DataServerError::Engine(_)
        ));
        let partial = codec
            .clone()
            .partial_decoder(Arc::new(Cow::Owned(encoded.clone())), &repr, &options)
            .unwrap();
        let error = partial
            .partial_decode(ByteRange::FromStart(0, Some(4)), &options)
            .unwrap_err();
        assert!(matches!(
            crate::catalog::chunk_read_error(error.into()),
            DataServerError::Engine(_)
        ));
        assert_eq!(budget.metrics(), (0, 0, 0));
    }
    let small = codec.encode(Cow::Owned(vec![0; 16]), &options).unwrap();
    assert!(codec
        .decode(small, &BytesRepresentation::FixedSize(32), &options)
        .is_err());
}

#[test]
fn blosc_rejects_malformed_headers_without_reserving_scratch() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let good = codec
        .encode(Cow::Owned(vec![0; 1024]), &options)
        .unwrap()
        .into_owned();
    let mut frames = vec![vec![], good[..15].to_vec(), good[..good.len() - 1].to_vec()];
    for block in [0u32, 2048, u32::MAX] {
        let mut bad = good.clone();
        bad[8..12].copy_from_slice(&block.to_le_bytes());
        frames.push(bad);
    }
    for (offset, value) in [(0, 0), (3, 0)] {
        let mut bad = good.clone();
        bad[offset] = value;
        frames.push(bad);
    }
    for frame in frames {
        let budget = Arc::new(crate::read_budget::Budget::new(0));
        let _scope = crate::encoded::enter(Some(budget.clone()));
        let repr = BytesRepresentation::FixedSize(1024);
        assert!(codec
            .decode(Cow::Borrowed(&frame), &repr, &options)
            .is_err());
        let partial = codec
            .clone()
            .partial_decoder(Arc::new(Cow::Owned(frame)), &repr, &options)
            .unwrap();
        assert!(partial
            .partial_decode(ByteRange::FromStart(0, Some(4)), &options)
            .is_err());
        assert_eq!(budget.metrics(), (0, 0, 0));
    }
}

#[test]
fn blosc_block_sizes_must_be_whole_elements_before_any_native_call() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let good = codec
        .encode(Cow::Owned(vec![0; 1024]), &options)
        .unwrap()
        .into_owned();
    assert_eq!(
        (good[3], u32::from_le_bytes(good[8..12].try_into().unwrap())),
        (4, 128),
        "typesize and block size of the encoded frame"
    );
    let header = |typesize: u8, block: u32| {
        let mut frame = good.clone();
        frame[3] = typesize;
        frame[8..12].copy_from_slice(&block.to_le_bytes());
        frame
    };
    let repr = BytesRepresentation::FixedSize(1024);
    // A zero read budget refuses the scratch of any frame that passes the
    // header checks, so no frame here reaches c-blosc.
    let decode = |frame: Vec<u8>| {
        let budget = Arc::new(crate::read_budget::Budget::new(0));
        let _scope = crate::encoded::enter(Some(budget.clone()));
        let full = codec
            .decode(Cow::Borrowed(&frame), &repr, &options)
            .unwrap_err();
        let partial = codec
            .clone()
            .partial_decoder(Arc::new(Cow::Owned(frame)), &repr, &options)
            .unwrap()
            .partial_decode(ByteRange::FromStart(0, Some(4)), &options)
            .unwrap_err();
        let errors = [full, partial].map(|error| crate::catalog::chunk_read_error(error.into()));
        (errors, budget.metrics())
    };
    for block in [130, 514, 1022] {
        let (errors, metrics) = decode(header(4, block));
        for error in errors {
            assert!(
                matches!(&error, DataServerError::Engine(message)
                    if message.contains("Blosc block size is not a whole number of elements")),
                "block {block}: {error:?}"
            );
        }
        assert_eq!(metrics, (0, 0, 0), "refused before admission");
    }
    // Whole elements, or a block of at most one element as the encoder
    // writes for input shorter than its typesize, pass to admission.
    for (typesize, block) in [(4, 128), (4, 1024), (255, 128), (8, 5)] {
        let (errors, metrics) = decode(header(typesize, block));
        for error in errors {
            assert!(
                matches!(error, DataServerError::ResourceExhausted),
                "typesize {typesize}, block {block}: {error:?}"
            );
        }
        assert_eq!(metrics.2, 2, "both scratch admissions were refused");
    }
}

/// c-blosc writes through its scratch allocation unchecked, so a header may
/// not state a block larger than any encoder chooses, however long its frame.
#[test]
fn blosc_blocks_past_the_ceiling_are_refused_before_any_native_call() {
    const LENGTH: u32 = 512 << 20;
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let good = codec
        .encode(Cow::Owned(vec![0; 1024]), &options)
        .unwrap()
        .into_owned();
    let ceiling = u32::try_from(super::blosc::MAX_BLOCK).unwrap();
    for (block, refused) in [
        (ceiling, false),
        (ceiling + 4, true),
        (LENGTH / 2, true),
        (LENGTH, true),
    ] {
        let mut frame = good.clone();
        frame[4..8].copy_from_slice(&LENGTH.to_le_bytes());
        frame[8..12].copy_from_slice(&block.to_le_bytes());
        for repr in [
            BytesRepresentation::FixedSize(LENGTH.into()),
            BytesRepresentation::BoundedSize(LENGTH.into()),
        ] {
            // An empty read budget refuses the scratch of a frame that passes
            // the header checks, so none here reaches c-blosc.
            let budget = Arc::new(crate::read_budget::Budget::new(0));
            let _scope = crate::encoded::enter(Some(budget.clone()));
            let full = codec
                .decode(Cow::Borrowed(&frame), &repr, &options)
                .unwrap_err();
            let partial = codec
                .clone()
                .partial_decoder(Arc::new(Cow::Owned(frame.clone())), &repr, &options)
                .unwrap()
                .partial_decode(ByteRange::FromStart(0, Some(4)), &options)
                .unwrap_err();
            for error in [full, partial] {
                let error = crate::catalog::chunk_read_error(error.into());
                if refused {
                    assert!(
                        matches!(&error, DataServerError::Engine(message)
                            if message.contains("invalid Blosc block/type size")),
                        "block {block}: {error:?}"
                    );
                } else {
                    assert!(
                        matches!(error, DataServerError::ResourceExhausted),
                        "block {block}: {error:?}"
                    );
                }
            }
            assert_eq!(budget.metrics(), (0, 0, if refused { 0 } else { 2 }));
        }
    }
}

#[test]
fn blosc_scratch_and_intermediate_admission_is_typed_and_released() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let raw = vec![0; 1024];
    let encoded = codec
        .encode(Cow::Borrowed(&raw), &options)
        .unwrap()
        .into_owned();
    for partial in [false, true] {
        for repr in [
            BytesRepresentation::FixedSize(1024),
            BytesRepresentation::BoundedSize(2048),
        ] {
            let budget = Arc::new(crate::read_budget::Budget::new(8192));
            let decode = || {
                if partial {
                    codec
                        .clone()
                        .partial_decoder(Arc::new(Cow::Owned(encoded.clone())), &repr, &options)?
                        .partial_decode(ByteRange::FromStart(0, Some(4)), &options)
                        .map(|v| v.unwrap().into_owned())
                } else {
                    codec
                        .decode(Cow::Borrowed(&encoded), &repr, &options)
                        .map(Cow::into_owned)
                }
            };
            {
                let _scope = crate::encoded::enter(Some(budget.clone()));
                let output = decode().unwrap();
                assert_eq!(output, raw[..if partial { 4 } else { raw.len() }]);
                let retained = if matches!(repr, BytesRepresentation::BoundedSize(_)) {
                    2048
                } else {
                    0
                };
                assert_eq!(budget.metrics().0, retained, "native scratch has ended");
                drop(output);
                assert_eq!(
                    budget.metrics().0,
                    retained,
                    "intermediate copies still live through retrieval"
                );
            }
            assert_eq!(budget.metrics().0, 0);
            let budget = Arc::new(crate::read_budget::Budget::new(0));
            let _scope = crate::encoded::enter(Some(budget.clone()));
            let error = decode().unwrap_err();
            assert!(matches!(
                crate::catalog::chunk_read_error(error.into()),
                DataServerError::ResourceExhausted
            ));
            assert_eq!(budget.metrics().0, 0);
            let _deadline = deadline::enter(Some(std::time::Instant::now()));
            let error = decode().unwrap_err();
            assert!(matches!(
                crate::catalog::chunk_read_error(error.into()),
                DataServerError::DeadlineExceeded
            ));
        }
    }
}

#[test]
fn sequential_blosc_calls_reuse_scratch_while_encoded_buffers_remain_admitted() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let raw = vec![0; 1024];
    let encoded = codec.encode(Cow::Borrowed(&raw), &options).unwrap();
    let block = u32::from_le_bytes(encoded[8..12].try_into().unwrap()) as u64;
    let typesize = u64::from(encoded[3]);
    let repr = BytesRepresentation::FixedSize(1024);
    let decoder = codec
        .clone()
        .partial_decoder(Arc::new(Cow::Owned(encoded.to_vec())), &repr, &options)
        .unwrap();
    for partial in [false, true] {
        let scratch = block * if partial { 3 } else { 2 } + 4 * typesize;
        let budget = Arc::new(crate::read_budget::Budget::new(14 + scratch));
        let scope = crate::encoded::enter(Some(budget.clone()));
        crate::encoded::current()
            .unwrap()
            .object("payload", 7)
            .unwrap();
        for _ in 0..8 {
            let output = if partial {
                let regions = std::iter::once_with(|| {
                    assert_eq!(
                        budget.metrics().0,
                        14 + scratch,
                        "getitem is still admitted"
                    );
                    ByteRange::FromStart(60, Some(12))
                });
                decoder
                    .partial_decode_many(Box::new(regions), &options)
                    .unwrap()
                    .unwrap()
                    .remove(0)
            } else {
                codec
                    .decode(Cow::Borrowed(&encoded), &repr, &options)
                    .unwrap()
            };
            assert_eq!(output.as_ref(), &raw[..if partial { 12 } else { 1024 }]);
            assert_eq!(budget.metrics(), (14, 14 + scratch, 0));
        }
        drop(scope);
        assert_eq!(budget.metrics().0, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_multichunk_reads_fit_one_scratch_allowance_with_cold_and_cached_payloads() {
    use zarrs::{
        array::{data_type, ArrayBuilder, FromArrayBytes},
        filesystem::FilesystemStore,
    };

    let dir = tempfile::tempdir().unwrap();
    let options = crate::catalog::single_threaded_opts();
    let writer = ArrayBuilder::new(vec![8, 8], vec![4, 4], data_type::float32(), -999.0f32)
        .bytes_to_bytes_codecs(vec![codec().inner])
        .build(Arc::new(FilesystemStore::new(dir.path()).unwrap()), "/a")
        .unwrap();
    writer.store_metadata().unwrap();
    let subset = writer.subset_all();
    let expected: Vec<f32> = (0..64).map(|n| n as f32).collect();
    writer
        .store_array_subset_opt(&subset, expected.clone(), &options)
        .unwrap();
    let mut encoded_bytes = 0;
    let mut scratch = 0;
    let mut paths = Vec::new();
    for indices in [[0, 0], [0, 1], [1, 0], [1, 1]] {
        let path = dir.path().join(writer.chunk_key(&indices).as_str());
        let bytes = std::fs::read(&path).unwrap();
        encoded_bytes = encoded_bytes.max(2 * bytes.len() as u64);
        scratch = scratch.max(
            3 * u64::from(u32::from_le_bytes(bytes[8..12].try_into().unwrap()))
                + 4 * u64::from(bytes[3]),
        );
        paths.push(path);
    }
    let config = ds_core::config::ZarrConfig::auto_local(dir.path().to_string_lossy().into_owned());
    let store = Arc::new(EngineStore::plain(
        crate::build_store("scratch", &config).unwrap(),
    ));
    let array = bounded_array(Array::open(store, "/a").unwrap()).unwrap();
    // 64 source values * 24 bytes, plus four 64-byte native buffers and the
    // decoders' state. Temporary capacity fits one chunk's encoded copies and one native scratch buffer.
    let baseline = 1536 + 256 + crate::read_budget::DECODER_STATE;
    let budget = Arc::new(crate::read_budget::Budget::new(
        baseline + encoded_bytes + scratch,
    ));
    let source = budget.reserve(&array, &subset, Some(0), false).unwrap();
    assert_eq!(budget.metrics().0, baseline);
    for cached in [false, true] {
        if cached {
            for path in &paths {
                std::fs::remove_file(path).unwrap();
            }
        }
        let scope = crate::encoded::enter(Some(budget.clone()));
        let bytes = crate::retrieval::serial(&array, &subset, &options).unwrap();
        let actual =
            Vec::<f32>::from_array_bytes(bytes, subset.shape(), array.data_type()).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(budget.metrics().0, baseline);
        assert_eq!(budget.metrics().2, 0);
        drop(scope);
        assert_eq!(budget.metrics().0, baseline);
    }
    drop(source);
    assert_eq!(budget.metrics().0, 0);
}

#[test]
fn partial_scratch_releases_on_invalid_ranges_and_unwinding() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let encoded = codec
        .encode(Cow::Owned(vec![0; 1024]), &options)
        .unwrap()
        .into_owned();
    let scratch = 3 * u64::from(u32::from_le_bytes(encoded[8..12].try_into().unwrap()))
        + 4 * u64::from(encoded[3]);
    let decoder = codec
        .partial_decoder(
            Arc::new(Cow::Owned(encoded)),
            &BytesRepresentation::FixedSize(1024),
            &options,
        )
        .unwrap();
    let budget = Arc::new(crate::read_budget::Budget::new(scratch));
    let _scope = crate::encoded::enter(Some(budget.clone()));
    for bad in [
        ByteRange::FromStart(1025, None),
        ByteRange::FromStart(1020, Some(8)),
        ByteRange::FromStart(u64::MAX, Some(1)),
        ByteRange::Suffix(1025),
    ] {
        let regions = [ByteRange::FromStart(0, Some(4)), bad];
        let result = decoder.partial_decode_many(Box::new(regions.into_iter()), &options);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("outside the frame"));
        assert_eq!(budget.metrics(), (0, scratch, 0));
    }
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let regions = std::iter::once_with(|| {
            assert_eq!(
                budget.metrics().0,
                scratch,
                "scratch covers the upstream decoder call"
            );
            panic!("upstream iterator panic");
        });
        decoder.partial_decode_many(Box::new(regions), &options)
    }));
    assert!(unwound.is_err());
    assert_eq!(budget.metrics(), (0, scratch, 0));
    assert_eq!(
        decoder
            .partial_decode(ByteRange::Suffix(4), &options)
            .unwrap()
            .unwrap()
            .as_ref(),
        &[0; 4]
    );
    assert_eq!(budget.metrics(), (0, scratch, 0));
}

#[cfg(feature = "icechunk")]
#[tokio::test]
async fn blosc_async_partial_reads_preserve_values_and_bounds() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let raw: Vec<_> = (0..128u32).flat_map(u32::to_le_bytes).collect();
    let encoded = codec
        .encode(Cow::Borrowed(&raw), &options)
        .unwrap()
        .into_owned();
    for (size, valid) in [(512, true), (4, false)] {
        let partial = codec
            .clone()
            .async_partial_decoder(
                Arc::new(Cow::Owned(encoded.clone())),
                &BytesRepresentation::FixedSize(size),
                &options,
            )
            .await
            .unwrap();
        assert!(partial.supports_partial_decode());
        let budget = Arc::new(crate::read_budget::Budget::new(8192));
        let scope = crate::encoded::enter(Some(budget.clone()));
        let result = partial
            .partial_decode(ByteRange::FromStart(60, Some(12)), &options)
            .await;
        if valid {
            assert_eq!(result.unwrap().unwrap().as_ref(), &raw[60..72]);
            assert_eq!(budget.metrics().0, 0, "getitem scratch is released");
        } else {
            assert!(matches!(
                crate::catalog::chunk_read_error(result.unwrap_err().into()),
                DataServerError::Engine(_)
            ));
            assert_eq!(budget.metrics().0, 0);
        }
        drop(scope);
        assert_eq!(budget.metrics().0, 0);
    }
}

#[cfg(feature = "icechunk")]
#[tokio::test]
async fn blosc_async_partial_reads_return_exact_unaligned_ranges() {
    let options = crate::catalog::single_threaded_opts();
    let codec = Arc::new(codec());
    let raw: Vec<u8> = (0..128u32).flat_map(u32::to_le_bytes).take(511).collect();
    let encoded = codec
        .encode(Cow::Borrowed(&raw), &options)
        .unwrap()
        .into_owned();
    let partial = codec
        .async_partial_decoder(
            Arc::new(Cow::Owned(encoded)),
            &BytesRepresentation::BoundedSize(512),
            &options,
        )
        .await
        .unwrap();
    let ranges = [
        ByteRange::FromStart(61, Some(7)),
        ByteRange::FromStart(0, None),
        ByteRange::Suffix(3),
        ByteRange::FromStart(2, Some(0)),
    ];
    let values = partial
        .partial_decode_many(Box::new(ranges.into_iter()), &options)
        .await
        .unwrap()
        .unwrap();
    for (range, value) in ranges.iter().zip(values) {
        let bytes = range.to_range(511);
        assert_eq!(
            value.as_ref(),
            &raw[bytes.start as usize..bytes.end as usize],
            "{range:?}"
        );
    }
}
