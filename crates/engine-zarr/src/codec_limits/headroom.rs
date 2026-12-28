//! Metadata estimates for the encoded/codec allowances of one cold chunk.
//! These are admission hints, not new frame limits. Storage and codecs still
//! admit actual sizes, including representations larger than an encoder bound.
use super::*;
use zarrs::array::{
    codec::{BytesCodec, Crc32cCodec, TransposeCodec},
    ArrayShardedExt, ArraySubset,
};
use zarrs::metadata_ext::codec::blosc::BloscCodecConfiguration;

/// The largest block c-blosc's `compute_blocksize` picks by itself since
/// 1.11, in its default split mode. A guess at the writer, not a limit: older
/// releases pick up to 4 MiB for elements of up to 8 bytes, and more for wider
/// ones, c-blosc2 has its own rule, and `BLOSC_BLOCKSIZE` overrides them all.
/// `blosc::validate_and_admit` reserves by each frame's own header.
const BLOSC_AUTO_BLOCK: u64 = 1024 * 1024;

/// What a decoder allocates for itself, which the encoder bounds' slack used
/// to cover: a zstd context, about 96 KB and also inside Blosc, or gzip's
/// window and tables. `decoded/estimate_tests.rs` measures it.
const DECODER_CONTEXT: u64 = 256 * 1024;

pub(crate) enum Plan {
    Chunk(Chain),
    Shard {
        shape: Vec<u64>,
        inner: Chain,
        index: Chain,
    },
    Unknown,
}

pub(crate) struct Chain(Vec<Step>);

/// One cold chunk's allowance beside its native workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Estimate {
    /// Prepaid for what storage and codecs admit at its actual size.
    pub(crate) credit: u64,
    /// The decoders' own state, which nothing admits: reserved, but never
    /// spent as credit.
    pub(crate) context: u64,
}

impl Estimate {
    pub(crate) fn total(self) -> Option<u64> {
        self.credit.checked_add(self.context)
    }

    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            credit: self.credit.checked_add(other.credit)?,
            context: self.context.checked_add(other.context)?,
        })
    }
}

struct Step {
    codec: Arc<dyn BytesToBytesCodecTraits>,
    compressed: bool,
    /// For Blosc, the largest block its encoder is expected to write.
    blosc_block: Option<u64>,
}

impl Plan {
    /// Parse once with the catalog, rather than rebuilding codecs per tile.
    pub(crate) fn new(array: &Array<EngineStore>) -> Self {
        let chain = array.codecs();
        if array.is_exclusively_sharded() {
            let shard = (|| {
                let config = chain
                    .array_to_bytes_codec()
                    .configuration_v3(&CodecMetadataOptions::default())?;
                let ShardingCodecConfiguration::V1(config) =
                    ShardingCodecConfiguration::try_from_configuration(config).ok()?
                else {
                    return None;
                };
                Some(Self::Shard {
                    shape: config.chunk_shape.iter().map(|n| n.get()).collect(),
                    inner: Chain::new(&CodecChain::from_metadata(&config.codecs).ok()?)?,
                    index: Chain::new(&CodecChain::from_metadata(&config.index_codecs).ok()?)?,
                })
            })();
            shard.unwrap_or(Self::Unknown)
        } else {
            Chain::new(&chain).map_or(Self::Unknown, Self::Chunk)
        }
    }

    /// `encoded` is the stored length of the one inner chunk `subset` lies
    /// in, where its shard's resident index gives it: the read then fetches
    /// exactly that range, so it stands in for the encoder's bound.
    pub(crate) fn bytes(
        &self,
        array: &Array<EngineStore>,
        subset: &ArraySubset,
        encoded: Option<u64>,
    ) -> Option<Estimate> {
        let element = array.data_type().fixed_size()? as u64;
        let chunks = array.chunks_in_array_subset(subset).ok()??;
        let mut total = Estimate::default();
        for indices in chunks.indices() {
            deadline::check().ok()?;
            let outer = array.chunk_shape(&indices).ok()?;
            let current = match self {
                Self::Chunk(chain) => chain.bytes(
                    outer
                        .iter()
                        .try_fold(element, |n, d| n.checked_mul(d.get()))?,
                    None,
                )?,
                Self::Shard {
                    shape,
                    inner,
                    index,
                } => {
                    let native = shape.iter().try_fold(element, |n, &d| n.checked_mul(d))?;
                    let index_bytes = outer
                        .iter()
                        .zip(shape)
                        .try_fold(16u64, |n, (o, &i)| n.checked_mul(o.get().div_ceil(i)))?;
                    inner
                        .bytes(native, encoded)?
                        .checked_add(index.bytes(index_bytes, None)?)?
                }
                Self::Unknown => return None,
            };
            total = total.checked_add(current)?;
        }
        Some(total)
    }
}

impl Chain {
    fn new(chain: &CodecChain) -> Option<Self> {
        // Transpose and endian conversion preserve byte counts. Nested shards
        // and other transforms retain serial, actual-size admission for now.
        if !chain.array_to_bytes_codec().as_any().is::<BytesCodec>()
            || chain
                .array_to_array_codecs()
                .iter()
                .any(|c| !c.as_any().is::<TransposeCodec>())
        {
            return None;
        }
        let steps = chain
            .bytes_to_bytes_codecs()
            .iter()
            .map(|codec| {
                let any = codec.as_any();
                let bounded = any.downcast_ref::<BoundedCodec>();
                let blosc_block = (any.is::<BloscCodec>()
                    || bounded.is_some_and(|c| matches!(c.kind, Kind::Blosc)))
                .then(|| encoder_block(codec.as_ref()));
                let compressed = blosc_block.is_some()
                    || any.is::<GzipCodec>()
                    || any.is::<ZstdCodec>()
                    || bounded.is_some();
                (compressed || any.is::<Crc32cCodec>()).then(|| Step {
                    codec: codec.clone(),
                    compressed,
                    blosc_block,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self(steps))
    }

    fn bytes(&self, native: u64, encoded: Option<u64>) -> Option<Estimate> {
        let mut representation = BytesRepresentation::FixedSize(native);
        let mut codec_bytes = 0u64;
        let mut whole_scratch = 0u64;
        let mut scratch = 0u64;
        for step in &self.0 {
            let size = representation.size()?;
            // The recognized encoder bounds use small additions/multipliers.
            // Guard their unchecked arithmetic before calling upstream code.
            size.checked_mul(4)?.checked_add(1024)?;
            if step.compressed && matches!(representation, BytesRepresentation::BoundedSize(_)) {
                codec_bytes = codec_bytes.checked_add(size.checked_mul(2)?)?;
            }
            if let Some(block) = step.blosc_block {
                // A block never exceeds the decoded length, and a frame's
                // typesize is one byte. Cover getitem as well as full decode.
                // A frame with a larger block still admits its actual scratch
                // before the native call.
                let whole = size.checked_mul(3)?.checked_add(4 * 255)?;
                whole_scratch = whole_scratch.max(whole);
                scratch = scratch.max(whole.min(block.checked_mul(3)?.checked_add(4 * 255)?));
            }
            representation = step.codec.encoded_representation(&representation);
        }
        // The collected body, encoded copy, and intermediates remain admitted
        // through retrieval. Serial codec-chain steps release their scratch
        // before the next step acquires it: full decode advances only after
        // each call returns, and partial decode obtains its input before
        // admitting its own scratch. Prepay the peak, keeping all encoded and
        // intermediate allowances additive. Independent chunk jobs still need
        // independent credit; unknown/nested layouts keep their serial fallback.
        let bound = representation.size()?;
        let loose = codec_bytes
            .checked_add(bound.checked_mul(2)?)?
            .checked_add(whole_scratch)?;
        let known = codec_bytes
            .checked_add(encoded.unwrap_or(bound).checked_mul(2)?)?
            .checked_add(scratch)?;
        // Never more than the bounds alone give, whose slack has room for the
        // decoder's own state.
        Some(if known.checked_add(DECODER_CONTEXT)? < loose {
            Estimate {
                credit: known,
                context: DECODER_CONTEXT,
            }
        } else {
            Estimate {
                credit: loose,
                context: 0,
            }
        })
    }
}

/// The largest block `codec` is expected to write: the array metadata's explicit
/// `blocksize`, or c-blosc's own choice. No bound, so the whole chunk
/// counts, when the metadata cannot be read.
fn encoder_block(codec: &dyn BytesToBytesCodecTraits) -> u64 {
    codec
        .configuration_v3(&CodecMetadataOptions::default())
        .and_then(|config| BloscCodecConfiguration::try_from_configuration(config).ok())
        .map_or(u64::MAX / 4, |config| match config {
            BloscCodecConfiguration::V1(config) => BLOSC_AUTO_BLOCK.max(config.blocksize as u64),
            _ => u64::MAX / 4,
        })
}

#[cfg(test)]
mod tests;
