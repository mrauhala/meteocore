//! Weighted LRU cache for encoded MVT tile bytes.
//!
//! Mirrors the shape of `ds_render::RenderedCache` but keyed on tile coordinates
//! instead of (bbox, width, height, style). Sized by bytes — eviction is driven
//! by total weight, not entry count.

use bytes::Bytes;
use ds_cache::ByteBoundedCache;
use ds_core::feature::DatetimeInterval;

use crate::encode::TmsKind;

/// Cache key for an encoded vector tile.
///
/// `tms` is the strongly-typed `TmsKind` rather than a string so callers
/// can't silently miss the cache by passing a different stringification
/// (e.g. `"WebMercator"` vs `"WebMercatorQuad"`); the compiler enforces a
/// 1:1 match between encode-time and lookup-time. `properties_hash` lets
/// two callers with different property allowlists share the cache safely:
/// a different allowlist hashes differently and lands in a distinct slot.
/// `data_version` is an opaque token (file mtime, refresh counter, …)
/// supplied by the source engine: bumping it after a reload invalidates
/// previously-issued ETags so clients re-fetch instead of stalling on
/// `304 Not Modified`. `selection` is which of the tile's features it holds.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct VectorTileKey {
    pub collection: String,
    pub tms: TmsKind,
    pub z: u32,
    pub x: u64,
    pub y: u64,
    pub properties_hash: u64,
    pub data_version: u64,
    pub selection: TileSelection,
}

/// Which features of its box a tile holds.
///
/// A request with a time looks its tile up by [`Self::Time`], known before
/// the features are. The tile itself is stored under [`Self::Features`],
/// what that time selected, and the requested key only names it, so requests
/// whose times select the same features share one tile (#1611).
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum TileSelection {
    /// A request without a time, which an engine may answer differently
    /// from an unbounded interval (#946).
    Default,
    /// The time the features were filtered by, exactly as the engine got it
    /// (`FeatureQuery::datetime`): equal selections (`datetime=t` and
    /// `subset=datetime("t")`) are equal keys.
    Time(DatetimeInterval),
    /// The features selected, by their [`crate::selection_hash`].
    Features(u64),
}

impl VectorTileKey {
    /// The same tile's key by the features it holds.
    fn holding(&self, features: u64) -> Self {
        Self {
            selection: TileSelection::Features(features),
            ..self.clone()
        }
    }
}

/// What the cache holds for a key.
#[derive(Clone)]
enum Entry {
    Tile(CachedTile),
    /// The tile is the one of the same key holding these features.
    Holding(u64),
}

/// Cached tile payload plus its content-derived ETag.
///
/// The ETag hashes the bytes themselves so two cache entries under the same
/// `VectorTileKey` with different content (e.g. data refresh, encoder change)
/// produce different ETags. A stable key-derived ETag would let stale browser
/// caches survive a server-side fix indefinitely, since `If-None-Match` would
/// keep returning 304 against fresh-but-empty content.
#[derive(Debug, Clone)]
pub struct CachedTile {
    pub bytes: Bytes,
    /// Private so the only path that sets it is `CachedTile::new`, which seals
    /// the invariant `etag == W/FNV-1a(bytes)`. Without this seal, a workspace
    /// crate could construct `CachedTile { bytes, etag: "wrong".into() }` and
    /// silently break `If-None-Match` for that entry (a browser holding the
    /// real ETag would get a full 200 response instead of 304, or vice
    /// versa).
    etag: String,
}

impl CachedTile {
    /// Build a cache entry from encoded bytes, deriving the ETag from the
    /// content: `ds_core::http_cache::weak_etag_of`, FNV-1a marked weak. A
    /// vector tile is gzipped by the server's `CompressionLayer` after the
    /// handler tagged it, so one tag names the plain and the gzipped bytes
    /// (#1500). FNV-1a (not `DefaultHasher`) so the ETag is stable across
    /// rustc versions — a binary rebuild against unchanged content keeps
    /// the same ETag and browser caches survive the redeploy.
    pub fn new(bytes: Bytes) -> Self {
        let etag = ds_core::http_cache::weak_etag_of(&bytes);
        Self { bytes, etag }
    }

    /// Weak `W/"<16 hex>"` ETag string for the `ETag` response header,
    /// compared by `ds_core::http_cache::if_none_match_matches`.
    pub fn etag(&self) -> &str {
        &self.etag
    }
}

/// Weight function: the entry's own size and its slot in the store, plus the
/// collection id, the payload and the quoted hex64 ETag string on the heap.
fn weigh(key: &VectorTileKey, entry: &Entry) -> u64 {
    const SLOT: usize = size_of::<VectorTileKey>() + size_of::<Entry>() + 32;
    let heap = match entry {
        Entry::Tile(tile) => tile.bytes.len() + tile.etag.len(),
        Entry::Holding(_) => 0,
    };
    (SLOT + key.collection.len() + heap) as u64
}

/// Thread-safe weighted LRU cache for MVT bytes.
pub struct VectorTileCache {
    cache: ByteBoundedCache<VectorTileKey, Entry>,
}

impl VectorTileCache {
    /// Build a cache with the given byte budget. A `capacity_mb` of 0 disables
    /// caching entirely (every `get` is a miss, every `insert` is a no-op).
    pub fn new(capacity_mb: u64) -> Self {
        // ~8 KB per encoded tile for initial hash map sizing; eviction is
        // driven by the weight budget.
        Self {
            // A ghost ring, as every cache the memory plan sizes keeps
            // (#1314).
            cache: ByteBoundedCache::new(capacity_mb.saturating_mul(ds_cache::MIB), 8192, weigh)
                .with_ghosts(),
        }
    }

    /// The tile of `key`, counted as a hit or a miss.
    pub fn get(&self, key: &VectorTileKey) -> Option<CachedTile> {
        let tile = self.get_untracked(key);
        match tile {
            Some(_) => self.record_hit(),
            None => self.record_miss(key),
        }
        tile
    }

    /// The tile of `key` without counting, for a caller that counts once it
    /// knows whether it joined a fill ([`Self::record_hit`],
    /// [`Self::record_miss`]).
    pub fn get_untracked(&self, key: &VectorTileKey) -> Option<CachedTile> {
        let held = match self.cache.get_untracked(key)? {
            Entry::Tile(tile) => return Some(tile),
            Entry::Holding(features) => key.holding(features),
        };
        match self.cache.get_untracked(&held)? {
            Entry::Tile(tile) => Some(tile),
            Entry::Holding(_) => None,
        }
    }

    pub fn record_hit(&self) {
        self.cache.record_hit();
    }

    /// Count a miss of `key`, and look for the tile among recent evictions:
    /// under the key it was stored by, when `key` only names it.
    pub fn record_miss(&self, key: &VectorTileKey) {
        match self.cache.peek(key) {
            Some(Entry::Holding(features)) => self.cache.record_miss_for(&key.holding(features)),
            _ => self.cache.record_miss_for(key),
        }
    }

    pub fn insert(&self, key: VectorTileKey, val: CachedTile) {
        self.cache.insert(key, Entry::Tile(val));
    }

    /// The tile already held for the `features` that `key`'s time selected,
    /// which `key` names from now on.
    pub fn get_holding(&self, key: &VectorTileKey, features: u64) -> Option<CachedTile> {
        let tile = self.get_untracked(&key.holding(features))?;
        self.cache.insert(key.clone(), Entry::Holding(features));
        Some(tile)
    }

    /// Hold `val` for the `features` that `key`'s time selected, and name it
    /// from `key`.
    pub fn insert_holding(&self, key: VectorTileKey, features: u64, val: CachedTile) {
        self.cache.insert(key.holding(features), Entry::Tile(val));
        self.cache.insert(key, Entry::Holding(features));
    }

    /// Count one encoded tile that took `elapsed`, its feature query and its
    /// encode: the cache's miss cost (#1314).
    pub fn record_fill(&self, elapsed: std::time::Duration) {
        self.cache.record_fills(1, elapsed);
    }

    pub fn capacity_bytes(&self) -> u64 {
        self.cache.capacity_bytes()
    }

    /// Resize to `capacity_mb` in place, keeping the tiles that fit
    /// ([`ds_cache::ByteBoundedCache::set_capacity`], #1311).
    pub fn resize(&self, capacity_mb: u64) {
        self.cache
            .set_capacity(capacity_mb.saturating_mul(ds_cache::MIB));
    }

    /// Whether to keep this cache and [`Self::resize`] it to `capacity_mb`
    /// rather than build one at that size
    /// ([`ds_cache::ByteBoundedCache::resizes_in_place_to`]).
    pub fn resizes_in_place_to(&self, capacity_mb: u64) -> bool {
        self.cache
            .resizes_in_place_to(capacity_mb.saturating_mul(ds_cache::MIB))
    }

    pub fn hits(&self) -> u64 {
        self.cache.stats().0
    }

    pub fn misses(&self) -> u64 {
        self.cache.stats().1
    }

    /// Hits, misses, resident bytes and capacity, for `/metrics` (#1307).
    pub fn metrics(&self) -> ds_cache::CacheMetrics {
        self.cache.metrics()
    }

    /// Entries currently held: tiles, and the times that name one.
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Enter this cache in the memory plan (#1306), sized from `source`,
    /// which gives it `configured_mb`: a reload keeps the cache, and in
    /// `[memory] mode = "auto"` its capacity may be the plan's (#1312).
    pub fn register(&self, source: ds_cache::plan::SizeSource, configured_mb: u64) {
        self.cache.register_sized(
            "vector_tile_cache",
            ds_cache::plan::Scope::Process,
            source,
            configured_mb.saturating_mul(ds_cache::MIB),
        );
    }

    /// Drop every cached tile belonging to `collection` — targeted
    /// invalidation for a reload that rebuilt (or removed) one collection. A
    /// rebuilt engine restarts its `data_version` counter, so old entries
    /// could otherwise collide with (and shadow) fresh content under the same
    /// key. Exact id match: MVT keys carry real collection ids, never derived
    /// layer names.
    pub fn evict_collection(&self, collection: &str) {
        self.evict_collections(std::slice::from_ref(&collection));
    }

    /// Batch form: one `retain` pass over the cache for N collections.
    pub fn evict_collections(&self, collections: &[&str]) {
        if collections.is_empty() {
            return;
        }
        self.cache
            .retain(|k, _| !collections.iter().any(|c| k.collection == *c));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(z: u32, x: u64, y: u64) -> VectorTileKey {
        VectorTileKey {
            collection: "demo".into(),
            tms: TmsKind::WebMercatorQuad,
            z,
            x,
            y,
            properties_hash: 0,
            data_version: 0,
            selection: TileSelection::Default,
        }
    }

    /// #1314: the vector-tile cache keeps a ghost ring, so a miss of a tile
    /// it evicted counts as a ghost hit; and a timed fill counts.
    #[test]
    fn a_miss_of_an_evicted_tile_is_a_ghost_hit_and_its_fill_is_timed() {
        let cache = VectorTileCache::new(1);
        let tile = || CachedTile::new(Bytes::from(vec![0u8; 64 * 1024]));
        // 24 tiles of 64 KiB through a 1 MiB cache evict some, well within
        // the ring's reach of twice the capacity.
        for x in 0..24 {
            cache.insert(key(10, x, 0), tile());
            cache.record_fill(std::time::Duration::from_millis(1));
        }
        let missed = (0..24)
            .filter(|x| cache.get(&key(10, *x, 0)).is_none())
            .count() as u64;
        assert!(missed > 0, "nothing evicted");
        let churn = cache.metrics().churn;
        let ghost_hits = churn.ghost_hits.expect("a ghost ring");
        assert_eq!(ghost_hits[2], missed, "{ghost_hits:?}");
        assert_eq!(churn.fills, 24);
    }

    #[test]
    fn hit_then_miss_counters() {
        let cache = VectorTileCache::new(1);
        let k = key(0, 0, 0);
        assert!(cache.get(&k).is_none());
        cache.insert(k.clone(), CachedTile::new(Bytes::from_static(b"abc")));
        let got = cache.get(&k).unwrap();
        assert_eq!(&got.bytes[..], b"abc");
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 1);
    }

    /// A tile filtered by one time is never served for another, nor for a
    /// request without a time; an equal selection hits (#946).
    #[test]
    fn keys_differ_by_time_selection() {
        let at = |s: &str| Some(s.parse().unwrap());
        let time = |start, end| VectorTileKey {
            selection: TileSelection::Time(DatetimeInterval { start, end }),
            ..key(2, 1, 1)
        };
        let cache = VectorTileCache::new(1);
        let noon = time(at("2026-10-01T12:00:00Z"), at("2026-10-01T12:00:00Z"));
        cache.insert(noon.clone(), CachedTile::new(Bytes::from_static(b"noon")));
        let equal = time(at("2026-10-01T12:00:00Z"), at("2026-10-01T12:00:00Z"));
        assert_eq!(&cache.get(&equal).unwrap().bytes[..], b"noon");
        for other in [
            key(2, 1, 1),
            time(at("2026-10-01T13:00:00Z"), at("2026-10-01T13:00:00Z")),
            time(at("2026-10-01T12:00:00Z"), None),
            time(None, None),
        ] {
            assert!(cache.get(&other).is_none(), "{other:?}");
        }
    }

    /// #1611: times selecting the same features name one held tile, other
    /// features are another tile, and a name whose tile is gone is a miss.
    #[test]
    fn times_selecting_the_same_features_share_one_tile() {
        let time = |s: &str| VectorTileKey {
            selection: TileSelection::Time(DatetimeInterval {
                start: Some(s.parse().unwrap()),
                end: None,
            }),
            ..key(2, 1, 1)
        };
        let cache = VectorTileCache::new(1);
        let (noon, later) = (time("2026-10-01T12:00:00Z"), time("2026-10-01T12:00:01Z"));
        assert!(cache.get_holding(&noon, 7).is_none());
        let tile = CachedTile::new(Bytes::from(vec![1u8; 100_000]));
        cache.insert_holding(noon.clone(), 7, tile.clone());
        let one = cache.metrics().bytes;
        assert!(cache.get(&later).is_none(), "not named yet");
        assert_eq!(cache.get_holding(&later, 7).unwrap().bytes, tile.bytes);
        assert!(cache.metrics().bytes < one + 1000, "one tile, two names");
        for named in [&noon, &later] {
            assert_eq!(cache.get(named).unwrap().bytes, tile.bytes);
        }
        assert!(cache.get_holding(&noon, 8).is_none());

        cache.cache.remove(&noon.holding(7));
        assert!(cache.get(&noon).is_none(), "a name without its tile");
    }

    #[test]
    fn zero_capacity_disables_cache() {
        let cache = VectorTileCache::new(0);
        let k = key(1, 1, 1);
        cache.insert(k.clone(), CachedTile::new(Bytes::from_static(b"xyz")));
        assert!(cache.get(&k).is_none());
        assert_eq!(cache.hits(), 0);
        // The insert is silently dropped, and the single `get` is counted as a miss.
        assert_eq!(cache.misses(), 1);
    }

    #[test]
    fn etag_is_stable_for_same_bytes() {
        let a = CachedTile::new(Bytes::from_static(b"hello"));
        let b = CachedTile::new(Bytes::from_static(b"hello"));
        assert_eq!(a.etag, b.etag);
    }

    #[test]
    fn etag_differs_for_distinct_bytes() {
        let a = CachedTile::new(Bytes::from_static(b"hello"));
        let b = CachedTile::new(Bytes::from_static(b"world"));
        assert_ne!(a.etag, b.etag);
    }

    #[test]
    fn evict_collection_removes_only_that_collection() {
        let cache = VectorTileCache::new(1);
        let mine = key(0, 0, 0); // collection "demo"
        let other = VectorTileKey {
            collection: "demo-2".into(),
            ..key(0, 0, 0)
        };
        cache.insert(mine.clone(), CachedTile::new(Bytes::from_static(b"a")));
        cache.insert(other.clone(), CachedTile::new(Bytes::from_static(b"b")));
        cache.evict_collection("demo");
        // Exact id match: "demo-2" is a different collection and stays warm.
        assert!(cache.get(&mine).is_none());
        assert!(cache.get(&other).is_some());
    }

    #[test]
    fn etag_uses_stable_fnv1a_not_default_hasher() {
        // Golden value pinned to the FNV-1a algorithm. If this changes you've
        // either rotated the hashing algorithm (every outstanding client ETag
        // is invalidated — coordinate with operators) or accidentally
        // regressed to `DefaultHasher`, which mutates silently across rustc
        // versions and would re-key every browser cache on a binary upgrade.
        // Weak (#1500): the compression layer encodes the tile after the
        // handler tagged it.
        let t = CachedTile::new(Bytes::from_static(b"hello"));
        assert_eq!(t.etag, "W/\"a430d84680aabd0b\"");
    }

    #[test]
    fn etag_rotates_after_data_refresh() {
        // Production failure mode the old key-derived ETag was vulnerable to:
        // a data refresh re-encodes the same tile coordinates with new content,
        // but the key didn't change → ETag didn't change → browsers with the
        // previous ETag kept getting 304 Not Modified and rendered stale tiles
        // until their entries aged out. With content-derived ETags the property
        // holds by construction (different bytes ⇒ different hash), but pin it
        // as a guard against any future refactor that resurrects key-derived
        // semantics.
        let before = CachedTile::new(Bytes::from_static(b"\x1a\x05before"));
        let after = CachedTile::new(Bytes::from_static(b"\x1a\x04after"));
        assert_ne!(
            before.etag, after.etag,
            "post-refresh ETag must differ from pre-refresh — otherwise If-None-Match \
             returns 304 and the client never sees the refreshed tile"
        );
    }

    #[test]
    fn distinct_property_hashes_dont_collide() {
        let cache = VectorTileCache::new(1);
        let mut k1 = key(2, 1, 1);
        let mut k2 = k1.clone();
        k1.properties_hash = 1;
        k2.properties_hash = 2;
        cache.insert(k1.clone(), CachedTile::new(Bytes::from_static(b"one")));
        cache.insert(k2.clone(), CachedTile::new(Bytes::from_static(b"two")));
        assert_eq!(&cache.get(&k1).unwrap().bytes[..], b"one");
        assert_eq!(&cache.get(&k2).unwrap().bytes[..], b"two");
    }

    /// #1311: a resize changes the reported capacity in place.
    #[test]
    fn resizes_in_place() {
        let cache = VectorTileCache::new(16);
        cache.resize(32);
        assert_eq!(cache.capacity_bytes(), 32 * ds_cache::MIB);
        assert_eq!(cache.metrics().capacity_bytes, 32 * ds_cache::MIB);
        cache.resize(0);
        assert_eq!(cache.capacity_bytes(), 0);
        assert!(!cache.resizes_in_place_to(16));
    }
}
