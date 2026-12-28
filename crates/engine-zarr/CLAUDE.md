# engine-zarr crate — Claude Instructions

Zarr V2/V3 multidimensional-array engine (cloud-native, CF conventions),
tracked in #125. Phases 1–3 ship today: local + remote (S3/HTTP) stores,
WGS84 lat-lon grids, multi-variable EDR position queries (bilinear), EDR
area/radius (a CRS84 `Grid` over the polygon bbox at native resolution
while it fits the 1M-value budget, evenly coarser past it, #1436 — in
practice native, since the native read below has the same budget — ONE
`read_window_span` subset retrieval
per variable for the whole timestep span — two across the antimeridian —
cells outside the polygon masked to null — `QueryPolygon::fit_grid`,
#671; the NATIVE read is budgeted too via `Catalog::window_dims`, and at
most 8 variables per request since each is a sequential blocking read — up to 16 subsets across the antimeridian, each potentially many network reads; across the seam the answer's axis runs on past 180° (#1679), each window read at `crs84_lon` of it, and the two windows do not
bracket each other, so cells within half a native cell of ±180° on a
periodic store are nearest-only or null, and a native 0..360 longitude
axis is not normalised — position and area alike only answer requests in
the store's own frame — #667), WMS/Maps/Tiles rendering, CF time decoding, CF
packing, chunk LRU cache.
NOT yet: per-item-CRS STAC mode (Phase 4), kerchunk (Phase 5).

## The one load-bearing rule

**Serial codec options are correctness, not tuning.** `zarrs` parallelises
multi-chunk retrieval with rayon by default. Those workers lose the calling
thread's request deadline and explicit runtime context; plain `ds-storage`
can fall back to constructing a runtime per call.
`catalog::single_threaded_opts()` pins retrieval to the calling thread via
`concurrent_target(1)` AND `chunk_concurrent_minimum(1)`. The default minimum
of four otherwise overrides the target on multi-chunk reads. **Every `retrieve_*` call MUST go
through it.** Icechunk's explicit inner-chunk fan-out in `decoded.rs` uses a
separate, shared four-thread pool, propagates the absolute deadline to every
job, and admits all active decode workspaces before launch. Each individual
zarrs retrieval still uses target 1. Do not send plain `DsStore` reads to this
pool: they do not use the Icechunk runtime bridge.

## Architecture

- The Zarr format + codec pipeline is handled by the `zarrs` crate
  (blosc/gzip/crc32c/sharding/transpose + filesystem + ndarray; zstd is
  ours, below). This
  engine adds CF semantics, the OGC domain mapping, the storage bridge,
  and the poll-and-swap lifecycle. `codec_limits` bounds gzip/zstd/Blosc decoding
  for numeric variable arrays: cap output by the codec representation, retain
  upstream metadata/encoding and actual sharding codecs for partial reads.
  Recurse through inner/index chains; preserve V2 chunk keys and transposes.
  blosc/zstd build from C via `cmake`+`cc`.
- **zstd is ours.** zarrs' `zstd` feature stays OFF: it would
  register a second, unbounded `zstd` codec, on a second zstd line (0.13).
  `codec_limits/zstd_codec.rs` registers engine-zarr's own
  V2/V3 `zstd` plugin through `inventory`; its metadata, encoder and
  capabilities match zarrs 0.23's, and its `decode` is the same bounded
  `decode_zstd` path `BoundedCodec` (`Kind::Zstd`) runs.
  `exactly_one_zstd_plugin_is_registered_for_each_zarr_version` guards it.
- **Shard indexes are checked by zarrs**, from 0.23.15 on, which is why the
  manifest asks for it: an entry whose `offset + size` overflows or passes the
  shard's end is an error. `shard_index_entries_outside_their_shard_are_errors`
  pins it. One case is no error: a partial read of an uncompressed inner chunk
  whose own bytes lie in the shard while the entry's length does not.
- **Plain storage = ds-storage:** `src/store.rs` `DsStore`
  implements zarrs' `ReadableStorageTraits` + `ListableStorageTraits` over
  `ds_storage::DataStore`, with a `ds-cache` byte-bounded LRU of full object
  bytes (byte ranges served by slicing the cached buffer; one that reaches
  past the object is an error, `store::range_within`, never cut short). Group/child
  discovery uses one-level delimiter listing (`DataStore::list_dir`), not a
  recursive chunk-key walk.
  Payload fills use `ByteBoundedCache::get_or_insert_with_timeout`, scoped by
  generation and key. Bound waits by the caller's deadline (30s without one)
  and check the deadline again after waiting. Release Tokio workers with
  `block_in_place` around the synchronous wait/fill so the owner's I/O can
  progress. On `RenderJob`'s `spawn_blocking` workers this is a direct call,
  using the worker's existing runtime handle; it does not panic or create a
  per-read runtime. The adapter deliberately supports both execution contexts,
  covered by HTTP coalescing and actual map reads through the render executor.
  Failed owners release the guard for retry; recheck the new owner's
  deadline and retirement before fetching. Existing waiters share even
  non-retained results (zero cache or oversized objects).
- **Plain refresh:** `Source::snapshot` creates a fresh `DsStore` generation
  for every candidate catalog. Clients and one object-cache byte budget are shared;
  cache keys include generation and path, including cached missing keys.
  `cache_mb = 0` disables retention. On refresh, call `Source::publish` only
  after swapping in the successfully built catalog, so new requests cannot
  load a retired generation; failed builds never retire the published one.
  Retirement forbids uncached reads and discards downloads crossing retirement.
  Old cached bytes and sampled windows remain usable; eviction cannot refill
  an old catalog from new data.
  Preserve retirement as typed `ResourceExhausted` through zarrs storage/codec
  wrappers so interrupted requests return HTTP 503 (render APIs add `Retry-After`).
  Every successful plain poll gets a nonzero render content version, even if
  metadata is unchanged, because payload corrections need not change metadata.
  These are cache generations, not transactional object versions: external
  in-place writes before publication can still affect active uncached reads.
  Do not claim snapshot isolation for plain Zarr. Keep `revision = None` so
  plain generations never enable Icechunk decoded caching or worker fan-out.
- **Catalog** (`catalog::build`): opens the root group, lists child arrays,
  treats 1-D arrays named after their dim as CF coordinate variables,
  classifies dims via the shared `ds_core::cf::classify_axis` (coord-var
  `standard_name`/`units` first, name heuristic second), validates lat/lon
  monotonic, exposes remaining geographic data variables as parameters.
  Only `Lat`/`Lon` are geolocated: `ProjectionX`/`ProjectionY` (and metre
  axes, which are `Other`) never become degrees, so a projected store has
  no lat/lon pair and `build` rejects it (pinned by
  `catalog::tests::a_projected_store_is_rejected`); an `Ensemble` dim is
  pinned to index 0 like any other. CF time units and `decode_times` are
  `ds_core::cf`'s too. **A time axis
  is required** (PointSeries needs `t`). Unsupported-dtype variables are
  skipped at build with a WARN. Bounded-codec setup failures likewise warn and
  skip only the affected variable; never expose it with unbounded decoders as
  a fallback. A catalog with no usable geographic variables still fails.
  Coordinate variables (`read_coordinate`) are bounded by caps, never the
  read budget: a fail-fast refusal there would fail a load or a poll. Sizes
  are checked from metadata against `MAX_COORDINATE_VALUES` (4 Mi values,
  the array and each stored chunk); each stored chunk against
  `MAX_COORDINATE_CHUNK_BYTES` (36 MiB) as its store states it before the
  read (`encoded::cap_objects`: the plain GET's advertised size, the
  Icechunk manifest length); chunks decode through the same
  `configure_codecs` (a coordinate whose setup fails fails the build).
- **Rendering (Phase 3):** `get_raster_tile` reads a 2-D spatial window
  covering the bbox (`Catalog::read_window`, +1 cell margin), then samples
  per output pixel — per-pixel only for cheap `Wgs84`/`WebMercator`
  `project_node`; via `ProjectionGrid` for `Projected` output (#203).
  `raster_info()` is a cached `ArcSwap<RasterInfo>` rebuilt on catalog swap
  (#211). Window sampling uses `cf::locate` (ascending/descending/irregular
  axes); the window read inherits the same serial codec options.
- **Reads:** retrieve native `ArrayBytes`, then convert using the exact dtype.
  The read path branches on `data_type()` and widens every supported
  int/float to `f64`. Fill sentinels are compared against the RAW
  (pre-scale) value; NaN/±inf map to nodata.
- **Display units (#1213):** `Variable::display` is the
  `ds_core::units::cf_display_conversion` of the array's CF `units` and
  `standard_name`, built once per catalog (K → °C, Pa → hPa, kg m-2 → mm,
  kg m-2 s-1 → mm/h, any spelling; geopotential's m2 s-2 as stored, its
  height a derived parameter, #948; `1` → % only when the
  standard name is `relative_humidity` or ends in `_area_fraction` or `_area_fraction_in_atmosphere_layer`; no name tables). `Variable::units` is the SERVED
  unit,
  so `RasterInfo`, EDR descriptions/coverages and `WindFacts` all report it;
  a unit without a rule stays as the store spells it. The conversion runs in
  `Variable::convert` (`convert_sample`), after CF unpacking, in `f64`, for
  every stored cell a window or position corner reads: map, multi-band, EDR
  position/area/radius/trajectory/instances, GetFeatureInfo and derived wind
  all sample converted cells, on plain Zarr and Icechunk alike. Bilinear
  weights sum to one, so this equals converting after sampling. Never convert
  a second time on a read path, and keep caches holding native values.
- **Source memory admission:** `read_budget::BUDGET` is process-wide and
  survives reload/snapshot changes (`[memory.caches] zarr_read`, default 1024 MiB).
  `read_budget` keeps the planning and deadline checks; the accounting is
  `ds_executor::budget::ByteBudget`, shared with engine-geotiff.
  Reserve before variable payload reads: native subset + typed conversion +
  raw/physical f64 buffers + axes/window overhead. Cold reads also reserve a
  four-buffer decode/index allowance and `DECODER_STATE` (256 KiB): what the
  decoders allocate for themselves whatever the chunk's size (a zstd context,
  gzip's or zlib's window). `workspace_bytes` holds both, for every path;
  it is never prepaid credit, or a frame larger than its metadata states
  would spend it. `decoded/peak_tests.rs` compares whole reads with what they
  allocate over 13 codec chains, sharded, nested and outer-compressed, on
  both paths: extend it with any new chain or path. Use full stored chunk shapes, not clipped overlaps. Sharded reads
  account for full-shard fast paths when decoded-cache splitting is absent.
  `Window` owns an `Arc<Permit>` until the last window of its span is dropped;
  position reads hold it through interpolation. Admission fails immediately
  with `ResourceExhausted`, avoiding waits while holding executor slots or
  earlier windows. Never move the permit onto the HTTP waiter. The native estimate
  excludes codec-private scratch, catalog metadata, caches, and API outputs.
  `encoded::enter` adds two-copy encoded-buffer allowances from the same budget
  before collection. Plain storage admits GET response sizes and cache hits;
  Icechunk admits immutable full/range lengths before launching reads. Keep
  scopes through native retrieval, because zarrs copies Bytes into codec Vecs.
  Plain/outer-transform reads use `retrieval::serial`: one scope per stored
  chunk, released after its synchronous decode-into call. Keep all inner/index
  allowances through that call, including nested shards and outer compression.
  Never clear a live context between codec calls. The single output view borrows
  its destination exclusively until the call returns; keep the serial options
  and upstream partial/full-shard paths, without extra chunk buffers or fetches.
  Gzip/zstd/Blosc fixed outputs use the native workspace; bounded intermediate
  outputs add two-copy capacity admission through the same scope before growth.
  Do not trust frame headers to increase codec output limits. Preserve typed
  allocation/admission failures and deadline errors through `chunk_read_error`.
  Blosc validates the encoded frame and block size before both full decoding
  and getitem partial decoding, including that a block of more than one
  element is a whole number of typesize elements: c-blosc's encoder never
  writes another, and its split decoder would leave the remainder unwritten
  while counting it as decoded. A block is also at most `blosc::MAX_BLOCK`
  (64 MiB), whatever the frame's length: c-blosc writes through its scratch
  allocation unchecked (#1615). The output must be as long as the frame states
  under every representation (`Frame::exactly`); gzip and zstd state no
  trusted length, so only `FixedSize` checks theirs. Keep getitem for partial reads: replacing it
  with full decompression amplifies small reads.
  Admit the serial/getitem scratch allowance from the same budget
  (2/3 times block size plus 4 times typesize in the pinned c-blosc). Keep its
  `encoded::Scratch` guard through the native call, then release extra capacity
  and refund only its borrowed prepaid credit. Never refund encoded/intermediate
  copy allowances at that boundary. Each partial call decodes and admits its
  own frame; preserve async context ownership and cleanup on cancellation.
  Validate byte ranges before getitem: its out-of-bounds branches leak the
  allocated scratch buffer. `blosc::PartialDecoder` stands in for zarrs'
  decoder, which truncates byte ranges to whole typesize elements (#780): it
  expands unaligned ranges to covering elements and trims them. Only ranges
  reaching a final partial element (frame length not a multiple of typesize)
  slice one full decode. Do not
  claim this covers compressor-private contexts or every native allocation.
  Other codecs are not wrapped; coordinate reads use the bounded codecs
  with no scope, as above.
  Each chunk worker installs a fresh scope with the caller's budget. Never
  attach these permits to resident cache entries or HTTP waiters. Transport and
  Icechunk internal buffers beyond requested ranges remain outside the estimate.
  It is not an allocator-enforced memory ceiling. Icechunk reserves source
  buffers first; `decoded.rs` admits up to four chunks after cache lookup.
  Hits reserve pinned Vec capacity, misses/bypasses the full decode/index
  workspace. Keep the exact admitted hit Arc through copying, including if
  evicted; never relookup and fall back to an unadmitted decode. Release chunk
  permits after copying, before sampling. Drop unadmitted candidates before
  batch I/O and reduce fan-out when another slot cannot fit; only rejecting
  the first slot counts as a failed request. A slot beside the first is
  admitted with `try_reserve_spare`, so only while half the budget stays
  free: fan-out must never take what another request's first chunk needs
  (#777, `five_concurrent_cold_tiles_fit_the_default_budgets_proportion`). Claim cache fills before cold
  admission. Coalesced readers wait with source buffers only, then admit and
  pin the returned Vec capacity. Replacement owners must pass cold admission;
  on failure/unwind drop encoded scopes and native permits before the fill
  guard wakes a successor. Only wait on the caller with an empty batch; flush
  queued claims before a busy lookup, and never wait on shared decode workers.
  `codec_limits::headroom` parses common bytes/transpose
  and gzip/zstd/Blosc/CRC32C layouts once with the decoded reader, including
  ordinary shard inner/index chains. Reserve its encoded/intermediate/scratch
  estimate together with each cold workspace. `encoded::enter_prepaid` keeps
  that reservation alive and consumes its credit before admitting actual-size
  growth; never give multiple scopes the same credit or attach it to caches.
  Within a recognized bytes-codec chain, prepay the maximum Blosc scratch
  allowance, not the sum: serial full calls return before the next call, and
  partial calls finish decoding their input before acquiring their own scratch.
  Encoded/intermediate copies remain additive. This relies on the per-call
  scratch guards and both serial options; every concurrent chunk still owns
  its own allowance. Keep actual-size growth checks and the unknown fallback.
  Two facts tighten that estimate for a large chunk (#777). Blosc scratch
  assumes the metadata's `blocksize`, or 1 MiB, the most c-blosc chooses by
  itself since 1.11. That is a guess at the writer, never a limit: the
  frame's header sets what `blosc::validate_and_admit` reserves before the
  native call, taking any excess from the budget or refusing. The encoded copies take the
  chunk's stored length where its shard's index is resident
  (`DecodedArray::stored_length`), else the encoder's bound. The native four
  copies stay: a cold inner chunk of a shard holds all four at once.
  `decoded/estimate_tests.rs` compares every layout's reservation with the
  heap its decode takes (`alloc_meter`, the test binary's allocator); extend
  it before lowering any part of an estimate.
  Unknown layouts (including nested shards), or one estimate that cannot fit,
  use a serial cold batch with actual-size admission. Preserve this fallback:
  encoder bounds are conservative hints, not new frame/output validity limits.
- **Forecast axes / instances (#337):** with a CF `forecast_reference_time`
  axis AND a `forecast_period`/lead axis (e.g. dynamical.org AIFS/GFS/
  ICON-EU), every run on the reference axis is an EDR instance / WMS
  `DIM_REFERENCE_TIME` value (`Catalog::runs`, `RasterInfo.reference_times`);
  the latest run is the default and provides `Catalog::times`. Reads take the
  run (`Catalog::resolve_run(reference_time)` → reference-axis index) and
  each run's valid times are run + leads (`Catalog::valid_times`). The
  render path and both cache-key resolvers (`resolve_time`,
  `resolve_reference_time`) share that selection (#507/#521).
- **Bad-chunking WARN:** `time=1, lat=full, lon=full` chunking is
  pathological for point queries; use effective inner shapes for sharded
  arrays. Startup also logs outer/inner shapes, native bytes, and time steps
  per chunk to expose temporal decode amplification in map reads.

## Keep floor (#1314)

- `publish_demand` also publishes a keep floor on the cache of the
  store's stored chunks (`Source::chunk_cache_id`: the plain object
  cache, or the Icechunk payload cache): `Catalog::chunk_keep`, the first
  variable's chunks over the grid at the time a map without one draws
  (`nearest_time_idx(.., None)`) of the newest run, each at its decoded
  size and its chunk key, weighed as the object cache weighs an object
  (`store::object_weight`); for Icechunk the chunk key stands in for the
  payload's path. An upper bound, deliberately: the stored chunk sizes
  are not known before a read, and the decoded size is at least the
  compressed one. None after a quiet day; the decoded cache keeps none.
  Pinned by `keep_tests::a_plain_store_keeps_its_default_chunks` and the
  Icechunk demand test.

## Wind components (#897)

`catalog::wind_facts` reports each variable's CF `standard_name`, the frame
it states (`eastward_wind` earth-, `x_wind` grid-relative) and its served
unit (#1213), built with the catalog (`Catalog::wind`, swapped with it). The grid is
`GridAxes::NorthAligned`: the catalog reads only 1-D lat/lon axes.
`ds_core::wind` pairs CF components and names the derived parameters in
the store's own vocabulary: a known one (ECMWF `u10`/`v10` → `si10`/
`wdir10`), else the u name with its component replaced (`wind_u_10m` →
`wind_speed_10m`/`wind_direction_10m`, `10m_u_component_of_wind` →
`10m_wind_speed`, `x_wind_10m` → `wind_speed_10m`). Without a
`standard_name` a store's own names pair nothing. `Catalog::raster_info`
is an `Arc`, so `raster_info_shared` is O(1) and the wrapper's extended
snapshot stays cached.

## Trajectory queries (#926)

`src/trajectory.rs`: the run, steps and variables are selected like a
position query (`select_time_idx`, `select_vars`), and the path, time rules
and layout come from `ds_core::trajectory::TrajectoryPlan`, densified at
`Catalog::native_spacing`. Reads are per **path segment**, never per sample:
consecutive samples share one `read_window_span` per variable while the
window stays ≤ 256 × 256 native cells per step and ≤ 1M values across its
step span; an antimeridian jump starts a new segment. At most
`MAX_TRAJECTORY_READS` (64) segment × variable reads → 400, since each is a
sequential blocking subset retrieval. Sampling is `Window::sample`, the
same bilinear + nearest fallback as `sample_series`. No vertical axis: a Z
coordinate is ignored.

## APIs

The `engine_type → supported_apis` allowlist in `server/src/admin.rs` lists
`"zarr" => &["edr", "wms", "maps", "tiles"]`. WMS/Maps/Tiles need a `[wms]`
colormap (or a `style_bundle`) like the other raster engines; each variable
becomes its own layer via `register_parameter_layer_styles`.
A store whose time axis is still empty (a fresh store waiting for its first
append) answers every EDR query and map render
`DataServerError::no_data_yet()`, a 404 a `datetime` list skips, never an
`Engine` 500 (#1499; `src/empty_tests.rs`).

## Config

`data_path` (local dir or `s3://`/`http(s)://` URL) XOR
`endpoint`+`bucket`+`path`; optional `path` sub-path, `zarr_version`
(advisory — zarrs auto-detects), `parameters` filter, `poll_interval_secs`
(default 300), `cache_mb` (default 256).

## Icechunk (feature `icechunk`, #335)

A `[collections.zarr.icechunk]` table makes the source a transactional
Icechunk repo (e.g. dynamical.org datasets). Off by default; the engine
errors clearly if the table is set without the feature.

- Repo location reuses `data_path`/`endpoint`+`bucket`+`path`; the table
  picks the version (`branch` HEAD, default `main`, or `tag`/`snapshot`).
- `src/store.rs` `EngineStore` is the backend-agnostic wrapper (catalog
  stays non-generic). `src/source.rs` separates the source from the session:
  the Icechunk source retains the repository/client and opens a pinned
  read-only session for each published catalog. `AsyncIcechunkStore` is
  bridged by the sync Store adapter through `runtime::run`, including full
  consumption of range streams within the same absolute request deadline.
  Background I/O has a 30-second per-operation timeout. The persistent
  runtime supports CLI, current-thread, and blocking-worker callers.
  Keep both serial codec options within each explicitly admitted chunk job.
- **S3 backend = icechunk's `object_store` backend, NOT `aws-sdk-s3`** (deps
  use `default-features = false, features = ["object-store-s3",
  "object-store-fs"]`; saves ~20 MB binary).
- **Anonymous access is `S3Options::with_anonymous(true)`** — the
  object_store backend keys skip-signing off `S3Options.anonymous`, NOT the
  `S3Credentials` arg. Without it, it falls through to the AWS credential
  chain → EC2 IMDS and hangs off-EC2. Public datasets only.
- Icechunk owns its own object storage (does not go through ds-storage).
  `cache_mb` configures its compressed payload cache (0 disables retention).
  Repository clients and immutable payload caches survive snapshot changes.
- `src/decoded.rs` caches native inner chunks with `ds-cache`, keyed by
  snapshot ID, array path, and chunk coordinates. The engine owns one budget
  shared across all catalogs; old readers keep their snapshot identity.
  `icechunk.decoded_cache_mb` defaults to 256 MiB, separate from `cache_mb`;
  zero disables retention but keeps bounded inner-chunk retrieval. Plain
  mutable stores and shards with outer transforms bypass this reader. Cache
  fills expand to at most 64 MiB native chunks, and only if
  they fit the configured budget. This limits cache-fill expansion, not all
  codec/source memory. Reads process batches no larger than the admitted
  fan-out, bounding both queued work and completed chunks awaiting copying.
  Single-chunk and entirely cached batches stay on the caller; others use the shared
  four-worker pool. Each worker installs/restores the request deadline and
  drives async storage through the persistent Icechunk runtime; decode runs
  off the I/O reactor. All jobs join on errors and unwinding before the
  caller can release its memory permit. Failed fills release single-flight
  guards; waits observe the
  request deadline (30 seconds without one). CF conversion stays in catalog.
  Expose hit/fill counters and resident/capacity bytes through
  `decoded_cache_metrics()` and per-collection `zarr_decoded_cache_*` metrics.
- **Fetching ahead (#1353).** EDR position, MULTIPOINT (`query_positions`),
  area and trajectory call `Catalog::prefetch` with the subsets their reads
  take: `position_read`/`window_read`, which `sample_series`/
  `read_window_span` use too. Never compute a prefetch subset separately.
  The plan is `DecodedArray::cold_ranges`: chunks the decoded cache neither
  holds nor is filling (a zero-wait claim probe, released at once), in
  shards whose index is resident, at the range that index gives (each
  shard keeps a copy decoded from what building its decoder read,
  `shards::IndexTap`).
  Only arrays whose inner chain's outermost codec is Blosc, gzip or zstd
  qualify: their decode reads the whole frame as exactly that range, full
  or partial (pinned by
  `a_cold_blosc_decode_reads_each_inner_chunk_as_one_range_of_its_index`).
  Uncompressed or CRC32C-outermost inner chunks are read in parts, at other
  payload keys. `icechunk::Store::prefetch` fetches on the I/O runtime under
  the request deadline, at most 8 at once. Each range first reserves its
  staging room (`Meter::plan_ahead`, `staging::weight`, the weight staging
  then charges) against what every query has staged and reserved: never
  drop another query's staged range to make room. Its read-budget permits,
  one per copy, are `Budget::try_reserve_spare` (half the budget stays free
  for requests), never waited for. The body's goes into staging with it and
  is released when a decode takes the range or it is dropped (#777), so an
  unread range holds budget until the next staging call or scrape past 30 s. A refusal or failed fetch leaves the range to the
  decode's serial read, as before. Dropping a planned range's
  `metered::Ahead` counts it exactly once (used, unused, skipped, serial,
  failed, expired) and gives back the room it did not stage into: keep
  that in `Drop`, so a panic out of the fetches cannot leak room. A position query past `ds_core::feature::MAX_POSITION_VALUES`
  is refused before it plans or reads anything
  (`ds_core::feature::check_position_budget`, which counts a derived
  parameter as the one range the `Derived` wrapper answers, #1500). Reads inside `metered::PREFETCH` go to
  `metered::staging`, never the payload cache: the decode's read misses
  the cache, takes the staged range, and inserts it exactly as a storage
  read would, so payload hits, admissions and churn match serial reads
  (pinned by `ranges_fetched_ahead_fill_the_payload_cache_as_serial_reads_do`).
  Ranges already cached are `peek`-ed, never `get`. Staging is not a
  ds-cache cache because unread entries must age out: 30 s, checked at each
  staging call and at each scrape (`Meter::staged_bytes`, the
  `zarr_icechunk_staged_bytes` gauge). A single cold range is left to its
  read. Never decode in the prefetch or wait on a decoded fill guard.
- **Bounds in `MeteredStorage`.** A chunk payload range longer than
  `MAX_CHUNK_RANGE_BYTES` (4 GiB) is refused before its buffer or request:
  Icechunk takes the length from the manifest and preallocates it. Every
  other object is metadata, read whole by `get_metadata` (and the repository
  info by `get_object_conditional`) at most `MAX_METADATA_BYTES` (256 MiB),
  and refused when its zstd frame may decode past
  `MAX_METADATA_DECODED_BYTES` (1 GiB): the declared size, else the block
  count bound (`Decompressor::upper_bound`), or no bound at all. Icechunk
  decodes metadata itself, so this is checked before it has the bytes.
  Real repositories' metadata is under 1 MB.
- **Persisted config sets no limit (#1615).** `icechunk::limits` overrides
  every concurrency, retry, cache-count and manifest-preload field a
  repository persists with Icechunk's own defaults (the backend's, for
  storage); compression, splitting, virtual chunk containers and storage
  timeouts stay the repository's. An Icechunk update that adds such a field
  adds it there and to `a_persisted_config_sets_none_of_the_engines_limits`.
- **Decoded metadata is bounded in bytes.** Icechunk weighs its snapshot and
  manifest caches by nodes and chunk references, so inline chunk payloads
  weigh nothing. `metered/held.rs` adds up what each object read decodes to
  and removes the oldest from Icechunk's caches past
  `MAX_HELD_METADATA_BYTES` (1 GiB per repository, the most one object may
  decode to). Objects in use or being decoded are beside that.
- **Preload bound.** The engine runs `Catalog::preload` after
  `catalog::build` and before publishing, under a 30 s deadline
  (`catalog::PRELOAD_BOUND`) that its storage requests observe. Each load
  runs in an encoded scope over the catalog's read budget, so a shard index
  read reserves its length first, as a request's would; a refusal is a
  preload failure, logged and skipped, and the index loads on its first
  read. At the bound
  the catalog publishes with what has loaded and the engine counts
  `zarr_icechunk_preloads_stopped_total`; the previous catalog serves until
  then.
- Poll resolves the selected version and rebuilds only when its snapshot ID
  changes. Publish session + catalog atomically; failed builds leave the
  previous revision active and retry the next poll. Explicit snapshots stay
  pinned; tags resolve their tag target. In-flight readers retain their old
  snapshot. The snapshot ID also determines the nonzero render content version,
  so corrections at existing timestamps invalidate images and no-op polls do not.
- Windows hold compact f64 samples with NaN nodata. Conversion/reordering
  does not allocate an intermediate Option<f64> buffer.
- Tests: network-free e2e `cargo test -p engine-zarr --features icechunk`;
  live probe `… --test icechunk -- --ignored --nocapture probe_models`.
  `src/icechunk/tests.rs` uses non-inline compressed shards to test payload
  retention, deadlines, refresh failure/retry, pinned reads, and map sampling.
  Live cache timing: `cargo test -p engine-zarr --features icechunk map_cache_latency_probe -- --ignored --nocapture`.

## Fixture

`testdata/zarr-era5-t2m` (committed), regenerated by
`cargo run -p engine-zarr --example gen_fixture` (keeps the directory's
`test-config.toml`). Four variables, sorted `msl` (Pa), `mtpr`
(`kg m**-2 s**-1`), `t2m` (K) and `t2m_packed` (K, int16 packed), served in
hPa, mm/h and °C; `msl` is therefore the default (first) variable. Every
field is linear in lat/lon, so bilinear is exact and assertions are tight;
the generator's module docs give each field in stored and served units.
