//! Mapbox Vector Tile (MVT) encoder for `FeatureEngine` outputs.
//!
//! Encodes [`ds_core::feature::Feature`] values into MVT byte streams addressable
//! by tile coordinates. Two tile-matrix sets are supported in v1: `WebMercatorQuad`
//! (EPSG:3857) and `WorldCRS84Quad` (CRS:84). Both consume WGS84 lon/lat input.
//!
//! The crate is intentionally a thin layer over [`mvt`]; it owns:
//!
//! * **Projection** of WGS84 feature coords into a tile's local 4096-grid,
//!   honouring whichever tile-matrix set the caller specified.
//! * **Property filtering** through a [`PropertyAllowlist`].
//! * **Tag tables**: each layer's keys and values are interned in hash maps
//!   and written next to mvt's geometry, without the copy of every key and
//!   value mvt's own tag calls make. The bytes are the ones those calls
//!   produce.
//! * A small per-collection [`VectorTileCache`] keyed by the encoded inputs.
//! * What a set of features costs to encode ([`encode_memory`]) and which set
//!   it is ([`selection_hash`]), for admission and the cache key.
//!
//! Polygon clipping at tile edges is implemented via Sutherland-Hodgman with a
//! 1/16-extent buffer (see `encode.rs`). Simplification and feature-level
//! retries are out of scope for v1.

mod cache;
mod encode;
mod hash;
mod selection;
mod simplify;

pub use cache::{CachedTile, TileSelection, VectorTileCache, VectorTileKey};
pub use encode::{
    encode_tile, properties_hash, EncodeError, PropertyAllowlist, TileEncodeOptions, TmsKind,
};
pub use selection::{encode_memory, selection_hash};
